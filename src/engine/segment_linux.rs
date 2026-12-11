//! Segmentación de persona en Linux con MediaPipe Selfie Segmenter + tract.
//!
//! El modelo ONNX (256×256, Apache-2.0) va embebido en el binario y se ejecuta
//! en CPU con tract. La inferencia es necesariamente una ruta CPU: las máscaras se
//! suavizan temporalmente igual que en macOS y se publican como `OneComponent8`.

use super::capture::{FrameSlot, MaskedSlot};
use super::sys::{
    BufferPool, ColorMatrix, PIXEL_FORMAT_32BGRA, PIXEL_FORMAT_NV12_FULL_RANGE,
    PIXEL_FORMAT_NV12_VIDEO_RANGE, PIXEL_FORMAT_R8, PixelBuffer,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tract_onnx::prelude::*;

const MODEL_SIZE: usize = 256;
const MODEL_BYTES: &[u8] = include_bytes!("../../assets/selfie_segmenter.onnx");

pub struct Segmenter {
    pub output: Arc<MaskedSlot>,
    pub fast: bool,
    stop: Arc<AtomicBool>,
}

impl Segmenter {
    pub fn start(input: Arc<FrameSlot>, fast: bool, active: Arc<AtomicBool>) -> Self {
        let output = Arc::new(MaskedSlot::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (out, flag) = (output.clone(), stop.clone());
        if let Err(error) = std::thread::Builder::new()
            .name("midulive-segment".into())
            .spawn(move || run(input, out, flag, fast, active))
        {
            log::warn!("No se pudo iniciar la segmentación Linux: {error}");
        }
        Self { output, fast, stop }
    }
}

impl Drop for Segmenter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

type Model = Arc<TypedRunnableModel>;

fn load_model() -> Result<Model, String> {
    let mut bytes = std::io::Cursor::new(MODEL_BYTES);
    let model = tract_onnx::onnx()
        .model_for_read(&mut bytes)
        .map_err(|error| format!("no se pudo leer selfie_segmenter.onnx: {error:?}"))?
        // El modelo embebido ya trae batch estático 1; fijarlo además aquí
        // evita que un reemplazo del modelo vuelva a propagar `batch_size` a Resize.
        .with_input_fact(0, f32::fact([1usize, 3, MODEL_SIZE, MODEL_SIZE]).into())
        .map_err(|error| {
            format!("entrada ONNX 1×3×{MODEL_SIZE}×{MODEL_SIZE} incompatible: {error:?}")
        })?
        .into_optimized()
        .map_err(|error| format!("no se pudo optimizar selfie_segmenter.onnx: {error:?}"))?
        .into_runnable()
        .map_err(|error| format!("tract no pudo preparar selfie_segmenter.onnx: {error:?}"))?;
    Ok(model)
}

fn run(
    input: Arc<FrameSlot>,
    output: Arc<MaskedSlot>,
    stop: Arc<AtomicBool>,
    fast: bool,
    active: Arc<AtomicBool>,
) {
    let model = match load_model() {
        Ok(model) => model,
        Err(error) => {
            log::warn!("Quitar el fondo no está disponible en Linux: {error}");
            return;
        }
    };
    let mut matte = Matte::default();
    let mut generation = 0u64;
    let mut warned = false;
    while !stop.load(Ordering::Relaxed) {
        let Some((frame, next)) = input.wait_newer(generation, Duration::from_millis(200)) else {
            continue;
        };
        generation = next;
        if !active.load(Ordering::Relaxed) {
            continue;
        }
        // En modo rápido la máscara se actualiza como mucho en frames alternos;
        // el último par frame/máscara sigue disponible entre medias.
        if fast && next % 2 == 0 {
            continue;
        }
        let mask = match segment_mask(&model, &frame) {
            Ok(mask) => mask,
            Err(error) => {
                if !warned {
                    warned = true;
                    log::warn!("tract no pudo segmentar el frame: {error}");
                }
                continue;
            }
        };
        if let Some(mask) = matte.update(&mask, MODEL_SIZE, MODEL_SIZE, &frame) {
            output.publish(frame, mask);
        }
    }
}

fn segment_mask(model: &Model, frame: &PixelBuffer) -> Result<Vec<u8>, String> {
    let input =
        model_input(frame, MODEL_SIZE).ok_or_else(|| "formato de frame no admitido".to_string())?;
    let input = Tensor::from_shape(&[1, 3, MODEL_SIZE, MODEL_SIZE], &input)
        .map_err(|error| format!("tensor de entrada no válido: {error}"))?;
    let output = model
        .run(tvec!(input.into()))
        .map_err(|error| format!("inferencia ONNX falló: {error:?}"))?;
    let view = output[0].view();
    let values = view
        .as_slice::<f32>()
        .map_err(|error| format!("salida del segmentador no es f32: {error}"))?;
    if values.len() != MODEL_SIZE * MODEL_SIZE {
        return Err(format!(
            "salida del segmentador con {} valores",
            values.len()
        ));
    }
    // Devolver directamente la máscara evita materializar un PixelBuffer R8
    // intermedio y copiarlo otra vez antes del suavizado temporal.
    Ok(values
        .iter()
        .map(|value| (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8)
        .collect())
}

/// Entrada RGB 0..1 NCHW redimensionada por muestreo cercano. El modelo de
/// selfie es pequeño y su entrada es cuadrada; el reescalado de mayor calidad no
/// cambia apreciablemente la máscara y costaría más CPU que la propia inferencia.
fn model_input(frame: &PixelBuffer, size: usize) -> Option<Vec<f32>> {
    let (fw, fh) = (frame.width(), frame.height());
    if fw < 2 || fh < 2 {
        return None;
    }
    let mut out = vec![0.0; size * size * 3];
    let lock = frame.lock_read()?;
    if frame.is_planar() {
        let y_plane = lock.plane(0)?;
        let uv_plane = lock.plane(1)?;
        let video_range = frame.pixel_format() == PIXEL_FORMAT_NV12_VIDEO_RANGE;
        let full_range = frame.pixel_format() == PIXEL_FORMAT_NV12_FULL_RANGE;
        if !video_range && !full_range {
            return None;
        }
        let bt601 = frame.is_bt601();
        for y in 0..size {
            let sy = ((2 * y + 1) * fh / (2 * size)).min(fh - 1);
            let y_row = y_plane.row(sy, fw);
            let uv_width = fw.div_ceil(2) * 2;
            let uv_row = uv_plane.row(sy / 2, uv_width);
            if y_row.len() < fw || uv_row.len() < uv_width {
                return None;
            }
            for x in 0..size {
                let sx = ((2 * x + 1) * fw / (2 * size)).min(fw - 1);
                let uvx = sx / 2 * 2;
                let rgb = yuv_rgb(y_row[sx], uv_row[uvx], uv_row[uvx + 1], video_range, bt601);
                let at = y * size + x;
                out[at] = rgb[0];
                out[size * size + at] = rgb[1];
                out[2 * size * size + at] = rgb[2];
            }
        }
    } else if frame.pixel_format() == PIXEL_FORMAT_32BGRA {
        let plane = lock.plane(0)?;
        for y in 0..size {
            let sy = ((2 * y + 1) * fh / (2 * size)).min(fh - 1);
            let row = plane.row(sy, fw * 4);
            if row.len() < fw * 4 {
                return None;
            }
            for x in 0..size {
                let sx = ((2 * x + 1) * fw / (2 * size)).min(fw - 1);
                let px = &row[sx * 4..sx * 4 + 3];
                let at = y * size + x;
                out[at] = px[2] as f32 / 255.0;
                out[size * size + at] = px[1] as f32 / 255.0;
                out[2 * size * size + at] = px[0] as f32 / 255.0;
            }
        }
    } else {
        return None;
    }
    Some(out)
}

fn yuv_rgb(y: u8, u: u8, v: u8, video_range: bool, bt601: bool) -> [f32; 3] {
    let (y_scale, uv_scale, y_offset) = if video_range {
        (255.0 / 219.0, 255.0 / 224.0, 16.0)
    } else {
        (1.0, 1.0, 0.0)
    };
    let yy = (y as f32 - y_offset).max(0.0) * y_scale / 255.0;
    let uu = (u as f32 - 128.0) * uv_scale / 255.0;
    let vv = (v as f32 - 128.0) * uv_scale / 255.0;
    let (rv, gu, gv, bu) = if bt601 {
        (1.402, 0.344136, 0.714136, 1.772)
    } else {
        (1.5748, 0.187324, 0.468124, 1.8556)
    };
    [
        (yy + rv * vv).clamp(0.0, 1.0),
        (yy - gu * uu - gv * vv).clamp(0.0, 1.0),
        (yy + bu * uu).clamp(0.0, 1.0),
    ]
}

/// Peso de la máscara nueva donde la imagen está quieta: el modelo duda frame a
/// frame en lo ambiguo y eso se vería como parpadeo.
const STILL_WEIGHT: f32 = 0.2;
const LUMA_NOISE: f32 = 6.0;
const LUMA_MOTION: f32 = 30.0;

/// Suavizado temporal de la máscara, a su resolución.
#[derive(Default)]
struct Matte {
    width: usize,
    height: usize,
    value: Vec<f32>,
    luma: Vec<u8>,
    luma_now: Vec<u8>,
    columns: LumaColumns,
    pool: Option<BufferPool>,
}

impl Matte {
    fn update(
        &mut self,
        mask: &[u8],
        w: usize,
        h: usize,
        frame: &PixelBuffer,
    ) -> Option<PixelBuffer> {
        if w == 0 || h == 0 || mask.len() != w * h {
            return None;
        }
        if (w, h) != (self.width, self.height) {
            *self = Self {
                width: w,
                height: h,
                ..Self::default()
            };
        }
        let luma = sample_luma(frame, w, h, &mut self.luma_now, &mut self.columns)
            .then_some(self.luma_now.as_slice());
        if self.value.len() != w * h {
            self.value = mask.iter().map(|&m| m as f32 / 255.0).collect();
            self.luma = luma.map_or_else(|| vec![0; w * h], <[u8]>::to_vec);
        } else {
            smooth(&mut self.value, &mut self.luma, mask, luma);
        }

        if self.pool.is_none() {
            self.pool = BufferPool::new(w as u32, h as u32, PIXEL_FORMAT_R8, ColorMatrix::Bt709);
        }
        let mut target = self.pool.as_ref()?.next_mut()?;
        if let Some(mut lock) = target.lock()
            && let Some(plane) = lock.plane_mut(0)
        {
            let stride = plane.stride;
            for (row, values) in self.value.chunks_exact(w).enumerate() {
                let start = (row * stride).min(plane.data.len());
                let end = (start + w.min(stride)).min(plane.data.len());
                for (o, v) in plane.data[start..end].iter_mut().zip(values) {
                    *o = (v * 255.0 + 0.5) as u8;
                }
            }
        }
        Some(target.into_shared())
    }
}

fn smooth(value: &mut [f32], prev_luma: &mut [u8], mask: &[u8], luma: Option<&[u8]>) {
    for i in 0..value.len() {
        let weight = match luma {
            Some(luma) => {
                let delta = luma[i].abs_diff(prev_luma[i]) as f32;
                prev_luma[i] = luma[i];
                let motion = ((delta - LUMA_NOISE) / (LUMA_MOTION - LUMA_NOISE)).clamp(0.0, 1.0);
                STILL_WEIGHT + (1.0 - STILL_WEIGHT) * motion
            }
            None => 0.5,
        };
        value[i] += (mask[i] as f32 / 255.0 - value[i]) * weight;
    }
}

#[derive(Default)]
struct LumaColumns {
    frame_width: usize,
    offsets: Vec<usize>,
}

impl LumaColumns {
    fn for_grid(&mut self, frame_width: usize, grid_width: usize) -> &[usize] {
        if self.frame_width != frame_width || self.offsets.len() != grid_width {
            self.frame_width = frame_width;
            self.offsets.clear();
            self.offsets.extend(
                (0..grid_width)
                    .map(|x| ((2 * x + 1) * frame_width / (2 * grid_width)).min(frame_width - 2)),
            );
        }
        &self.offsets
    }
}

/// Luma del frame en una rejilla de `w`×`h` (media de 2×2 píxeles).
fn sample_luma(
    frame: &PixelBuffer,
    w: usize,
    h: usize,
    out: &mut Vec<u8>,
    columns: &mut LumaColumns,
) -> bool {
    let (fw, fh) = (frame.width(), frame.height());
    if fw < 2 || fh < 2 {
        return false;
    }
    out.resize(w * h, 0);
    let planar = frame.is_planar();
    let bgra = frame.pixel_format() == PIXEL_FORMAT_32BGRA;
    let Some(lock) = frame.lock_read() else {
        return false;
    };
    let Some(plane) = lock.plane(0) else {
        return false;
    };
    let stride = plane.stride;
    let bytes_per_pixel = if planar { 1 } else { 4 };
    if !(planar || bgra)
        || stride < fw * bytes_per_pixel
        || plane.data.len() < (fh - 1) * stride + fw * bytes_per_pixel
    {
        return false;
    }
    let cols = columns.for_grid(fw, w);
    let row = |fy: usize| plane.row(fy, fw * bytes_per_pixel);
    for (y, out) in out.chunks_exact_mut(w).enumerate() {
        let fy = ((2 * y + 1) * fh / (2 * h)).min(fh - 2);
        let (top, bottom) = (row(fy), row(fy + 1));
        if planar {
            for (o, &fx) in out.iter_mut().zip(cols) {
                let sum =
                    top[fx] as u32 + top[fx + 1] as u32 + bottom[fx] as u32 + bottom[fx + 1] as u32;
                *o = (sum / 4) as u8;
            }
        } else {
            let luma =
                |px: &[u8]| (px[0] as u32 * 29 + px[1] as u32 * 150 + px[2] as u32 * 77) >> 8;
            for (o, &fx) in out.iter_mut().zip(cols) {
                let (a, b) = (&top[fx * 4..fx * 4 + 8], &bottom[fx * 4..fx * 4 + 8]);
                let sum = luma(a) + luma(&a[4..]) + luma(b) + luma(&b[4..]);
                *o = (sum / 4) as u8;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tract_loads_the_model_and_produces_a_256_mask() {
        let model = match load_model() {
            Ok(model) => model,
            Err(error) => panic!("el modelo embebido no carga en tract: {error}"),
        };
        let mut frame = BufferPool::new(320, 180, PIXEL_FORMAT_32BGRA, ColorMatrix::Bt709)
            .and_then(|pool| pool.next_mut())
            .expect("frame BGRA");
        if let Some(mut lock) = frame.lock()
            && let Some(plane) = lock.plane_mut(0)
        {
            for px in plane.data.chunks_exact_mut(4) {
                px.copy_from_slice(&[64, 128, 220, 255]);
            }
        }
        let mask = segment_mask(&model, &frame.into_shared()).expect("inferencia");
        assert_eq!(mask.len(), MODEL_SIZE * MODEL_SIZE);
    }

    #[test]
    fn still_flicker_settles_instead_of_blinking() {
        let (mut value, mut luma) = (vec![1.0], vec![100]);
        let mut seen = Vec::new();
        for i in 0..40 {
            let mask = if i % 2 == 0 { 0 } else { 255 };
            smooth(&mut value, &mut luma, &[mask], Some(&[102]));
            seen.push(value[0]);
        }
        let tail = &seen[20..];
        let (lo, hi) = tail
            .iter()
            .fold((1.0f32, 0.0f32), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        assert!(hi - lo < 0.25, "oscila entre {lo} y {hi}");
    }

    #[test]
    fn motion_follows_the_new_mask_at_once() {
        let (mut value, mut luma) = (vec![1.0], vec![40]);
        smooth(&mut value, &mut luma, &[0], Some(&[160]));
        assert!(value[0] < 0.01, "estela: {}", value[0]);
        assert_eq!(luma[0], 160);
    }

    #[test]
    fn segmenter_thread_publishes_frame_and_mask() {
        let input = Arc::new(FrameSlot::default());
        let active = Arc::new(AtomicBool::new(true));
        let segmenter = Segmenter::start(input.clone(), false, active);
        let mut frame = BufferPool::new(320, 180, PIXEL_FORMAT_32BGRA, ColorMatrix::Bt709)
            .and_then(|pool| pool.next_mut())
            .expect("frame BGRA");
        if let Some(mut lock) = frame.lock()
            && let Some(plane) = lock.plane_mut(0)
        {
            for px in plane.data.chunks_exact_mut(4) {
                px.copy_from_slice(&[64, 128, 220, 255]);
            }
        }
        input.publish(frame.into_shared());
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while segmenter.output.generation() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let Some((frame, mask)) = segmenter.output.get() else {
            panic!("el hilo de segmentación no publicó la máscara");
        };
        assert_eq!((mask.width(), mask.height()), (MODEL_SIZE, MODEL_SIZE));
        assert_eq!(frame.width(), 320);
    }

    #[test]
    fn nv12_input_is_converted_for_the_model() {
        let model = load_model().expect("modelo ONNX");
        let mut frame = BufferPool::new(321, 181, PIXEL_FORMAT_NV12_FULL_RANGE, ColorMatrix::Bt709)
            .and_then(|pool| pool.next_mut())
            .expect("frame NV12");
        if let Some(mut lock) = frame.lock() {
            if let Some(y) = lock.plane_mut(0) {
                y.data.fill(180);
            }
            if let Some(uv) = lock.plane_mut(1) {
                uv.data.fill(128);
            }
        }
        let mask = segment_mask(&model, &frame.into_shared()).expect("inferencia NV12");
        assert_eq!(mask.len(), MODEL_SIZE * MODEL_SIZE);
    }
}
