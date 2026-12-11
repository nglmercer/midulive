//! Captura de cámaras V4L2 en Linux.
//!
//! Usa buffers mmap del driver y convierte los formatos habituales a NV12 para
//! el compositor/codificador. MJPEG se decodifica en CPU; NV12 y YUYV se copian
//! sin pasar por RGB. El camino futuro Vulkan/DMA-BUF podrá eliminar esas copias
//! cuando el driver exporte DMA-BUF.

use crate::cv::{BufferPool, ColorMatrix, PIXEL_FORMAT_NV12_VIDEO_RANGE, PixelBuffer};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use v4l::buffer::Type;
use v4l::capability::Flags;
use v4l::format::FourCC;
use v4l::io::traits::CaptureStream;
use v4l::prelude::MmapStream;
use v4l::video::Capture;
use v4l::{Device, Format};

const CAPTURE_FORMATS: [FourCC; 3] = [FourCC { repr: *b"NV12" }, FourCC { repr: *b"YUYV" }, FourCC { repr: *b"MJPG" }];

pub struct VideoDevice {
    pub path: PathBuf,
    pub name: String,
}

pub fn list_devices() -> Vec<VideoDevice> {
    let mut devices: Vec<_> = std::fs::read_dir("/dev")
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let index = entry.file_name().to_str()?.strip_prefix("video")?.parse::<u32>().ok()?;
            let path = entry.path();
            let device = Device::with_path(&path).ok()?;
            let caps = device.query_caps().ok()?;
            // La capacidad del nodo descarta los nodos de metadatos UVC, aunque
            // compartan nombre y capacidades globales con el de imagen.
            if !caps.capabilities.contains(Flags::VIDEO_CAPTURE | Flags::STREAMING)
                || !device.enum_formats().ok()?.iter().any(|format| CAPTURE_FORMATS.contains(&format.fourcc))
            {
                return None;
            }
            Some((index, VideoDevice { name: caps.card, path }))
        })
        .collect();
    devices.sort_unstable_by_key(|(index, _)| *index);
    devices.into_iter().map(|(_, device)| device).collect()
}

pub struct CameraCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl CameraCapture {
    /// Abre `path` (`/dev/videoN`; vacío elige la primera) y entrega frames NV12.
    pub fn start(path: &str, on_frame: impl Fn(PixelBuffer) + Send + 'static) -> Result<Self, String> {
        let path = if path.is_empty() {
            list_devices().into_iter().next().ok_or("no hay cámaras V4L2 compatibles")?.path
        } else {
            PathBuf::from(path)
        };
        // Abrir y negociar el formato antes de crear el hilo: los errores de
        // permiso/dispositivo llegan al arranque y no hace falta esperar para
        // distinguir una cámara sana de una que aún no ha entregado su primer frame.
        let dev = Device::with_path(&path).map_err(|e| format!("no se pudo abrir: {e}"))?;
        let format = choose_format(&dev)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let thread = std::thread::Builder::new()
            .name("midulive-v4l2".into())
            .spawn(move || {
                if let Err(error) = capture_loop(dev, format, stop_thread, on_frame) {
                    log::warn!("Cámara {}: {error}", path.display());
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for CameraCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn choose_format(dev: &Device) -> Result<Format, String> {
    let supported = dev.enum_formats().map_err(|e| e.to_string())?;
    let supported_codes: Vec<FourCC> = supported.iter().map(|f| f.fourcc).collect();
    let current = dev.format().map_err(|e| e.to_string())?;
    if CAPTURE_FORMATS.contains(&current.fourcc) {
        return Ok(current);
    }
    let Some(&fourcc) = CAPTURE_FORMATS.iter().find(|f| supported_codes.contains(f)) else {
        let names = supported.iter().map(|f| f.fourcc.to_string()).collect::<Vec<_>>().join(", ");
        return Err(format!("formato no admitido (soporta: {names}); se necesita NV12, YUYV o MJPEG"));
    };
    // 720p es una petición razonable; V4L2 devuelve la más cercana si no existe.
    dev.set_format(&Format::new(1280, 720, fourcc)).map_err(|e| e.to_string())
}

fn capture_loop(dev: Device, format: Format, stop: Arc<AtomicBool>, on_frame: impl Fn(PixelBuffer)) -> Result<(), String> {
    let (width, height, fourcc) = (format.width, format.height, format.fourcc);
    if width < 2 || height < 2 || width % 2 != 0 || height % 2 != 0 {
        return Err(format!("resolución no admitida {width}x{height}"));
    }
    log::info!("Cámara V4L2: {} {width}x{height}", fourcc);
    let mut stream = MmapStream::with_buffers(&dev, Type::VideoCapture, 4).map_err(|e| e.to_string())?;
    stream.set_timeout(Duration::from_millis(500));
    let pool = BufferPool::new(width, height, PIXEL_FORMAT_NV12_VIDEO_RANGE, ColorMatrix::Bt601).ok_or("sin pool NV12")?;
    while !stop.load(Ordering::Acquire) {
        let (buf, meta) = match stream.next() {
            Ok(frame) => frame,
            Err(error) if error.raw_os_error() == Some(libc::EAGAIN) => continue,
            Err(error) => return Err(error.to_string()),
        };
        let len = (meta.bytesused as usize).min(buf.len());
        let data = &buf[..len];
        let frame = match fourcc.str().unwrap_or_default() {
            "NV12" => copy_nv12(data, &format, &pool),
            "YUYV" => convert_yuyv(data, &format, &pool),
            "MJPG" => convert_mjpeg(data, width, height, &pool),
            _ => None,
        };
        if let Some(frame) = frame {
            on_frame(frame);
        }
    }
    Ok(())
}

fn write_plane_row(row: &mut [u8], data: &[u8]) {
    let len = row.len().min(data.len());
    row[..len].copy_from_slice(&data[..len]);
}

fn copy_nv12(data: &[u8], format: &Format, pool: &BufferPool) -> Option<PixelBuffer> {
    let (w, h) = (format.width as usize, format.height as usize);
    let stride = (format.stride as usize).max(w);
    if data.len() < stride * h {
        return None;
    }
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        {
            let plane = lock.plane_mut(0)?;
            for y in 0..h {
                let start = y * stride;
                write_plane_row(&mut plane.data[y * plane.stride..(y + 1) * plane.stride], &data[start..start + w]);
            }
        }
        {
            let plane = lock.plane_mut(1)?;
            let uv_stride = stride;
            let uv_h = h / 2;
            let uv_base = stride * h;
            if data.len() < uv_base + uv_stride * uv_h {
                return None;
            }
            for y in 0..uv_h {
                let start = uv_base + y * uv_stride;
                write_plane_row(&mut plane.data[y * plane.stride..(y + 1) * plane.stride], &data[start..start + w]);
            }
        }
    }
    Some(out.into_shared())
}

fn convert_yuyv(data: &[u8], format: &Format, pool: &BufferPool) -> Option<PixelBuffer> {
    let (w, h) = (format.width as usize, format.height as usize);
    let stride = (format.stride as usize).max(w * 2);
    if data.len() < stride * h {
        return None;
    }
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        for y in 0..h {
            let row = &data[y * stride..y * stride + w * 2];
            {
                let y_plane = lock.plane_mut(0)?;
                let dst = &mut y_plane.data[y * y_plane.stride..y * y_plane.stride + w];
                for x in 0..w {
                    dst[x] = row[x * 2];
                }
            }
            if y % 2 == 0 {
                let uv_plane = lock.plane_mut(1)?;
                let cy = y / 2;
                let dst = &mut uv_plane.data[cy * uv_plane.stride..cy * uv_plane.stride + w];
                for x in 0..w / 2 {
                    dst[x * 2] = row[x * 4 + 1];
                    dst[x * 2 + 1] = row[x * 4 + 3];
                }
            }
        }
    }
    Some(out.into_shared())
}

fn convert_mjpeg(data: &[u8], width: u32, height: u32, pool: &BufferPool) -> Option<PixelBuffer> {
    let image = image::load_from_memory_with_format(data, image::ImageFormat::Jpeg).ok()?.to_rgb8();
    let (w, h) = (width as usize, height as usize);
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        {
            let plane = lock.plane_mut(0)?;
            for y in 0..h {
                let dst = &mut plane.data[y * plane.stride..y * plane.stride + w];
                for (x, value) in dst.iter_mut().enumerate() {
                    let px = image.get_pixel(x as u32, y as u32).0;
                    let (r, g, b) = (px[0] as f32, px[1] as f32, px[2] as f32);
                    *value = (16.0 + (0.299 * r + 0.587 * g + 0.114 * b) * 219.0 / 255.0).round().clamp(16.0, 235.0) as u8;
                }
            }
        }
        {
            let plane = lock.plane_mut(1)?;
            for cy in 0..h / 2 {
                let dst = &mut plane.data[cy * plane.stride..cy * plane.stride + w];
                for cx in 0..w / 2 {
                    let (mut rs, mut gs, mut bs, mut n) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let px = image.get_pixel((cx * 2 + dx) as u32, (cy * 2 + dy) as u32).0;
                            rs += px[0] as f32;
                            gs += px[1] as f32;
                            bs += px[2] as f32;
                            n += 1.0;
                        }
                    }
                    let (r, g, b) = (rs / n, gs / n, bs / n);
                    let luma = 0.299 * r + 0.587 * g + 0.114 * b;
                    let cb = (b - luma) / 1.772 * 224.0 / 255.0;
                    let cr = (r - luma) / 1.402 * 224.0 / 255.0;
                    dst[cx * 2] = (128.0 + cb).round().clamp(16.0, 240.0) as u8;
                    dst[cx * 2 + 1] = (128.0 + cr).round().clamp(16.0, 240.0) as u8;
                }
            }
        }
    }
    Some(out.into_shared())
}
