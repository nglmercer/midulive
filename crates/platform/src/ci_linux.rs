//! Utilidades de imagen necesarias fuera del compositor.
//!
//! En Linux no existe CoreImage; `write_png` convierte el frame compartido a
//! RGBA y usa el crate `image` (Rust puro) para el PNG de diagnóstico/selftest.

use crate::cv::{PIXEL_FORMAT_32BGRA, PIXEL_FORMAT_NV12_FULL_RANGE, PixelBuffer};
use image::ImageEncoder as _;

pub fn write_png(frame: &PixelBuffer, path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("ruta vacía".into());
    }
    image::save_buffer(
        path, &rgba_pixels(frame)?, frame.width() as u32, frame.height() as u32, image::ColorType::Rgba8,
    ).map_err(|e| e.to_string())
}

pub fn png_bytes(frame: &PixelBuffer) -> Result<Vec<u8>, String> {
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&rgba_pixels(frame)?, frame.width() as u32, frame.height() as u32, image::ExtendedColorType::Rgba8)
        .map_err(|e| e.to_string())?;
    Ok(png)
}

fn rgba_pixels(frame: &PixelBuffer) -> Result<Vec<u8>, String> {
    let (width, height) = (frame.width(), frame.height());
    if width == 0 || height == 0 {
        return Err("frame vacío".into());
    }
    let mut rgba = vec![0u8; width * height * 4];
    let lock = frame.lock_read().ok_or("frame bloqueado")?;
    if frame.pixel_format() == PIXEL_FORMAT_32BGRA {
        let plane = lock.plane(0).ok_or("sin plano BGRA")?;
        for y in 0..height {
            let row = plane.row(y, width * 4);
            for x in 0..width {
                let src = x * 4;
                let dst = (y * width + x) * 4;
                if src + 3 >= row.len() { break }
                rgba[dst] = row[src + 2];
                rgba[dst + 1] = row[src + 1];
                rgba[dst + 2] = row[src];
                rgba[dst + 3] = row[src + 3];
            }
        }
    } else if frame.is_planar() {
        let y_plane = lock.plane(0).ok_or("sin plano Y")?;
        let uv_plane = lock.plane(1).ok_or("sin plano UV")?;
        let video_range = frame.pixel_format() != PIXEL_FORMAT_NV12_FULL_RANGE;
        for y in 0..height {
            let yrow = y_plane.row(y, width);
            let uvrow = uv_plane.row(y / 2, width.div_ceil(2) * 2);
            for x in 0..width {
                let yv = yrow.get(x).copied().unwrap_or(0) as f32;
                let uv = (x / 2) * 2;
                let cb = uvrow.get(uv).copied().unwrap_or(128) as f32 - 128.0;
                let cr = uvrow.get(uv + 1).copied().unwrap_or(128) as f32 - 128.0;
                let luma = if video_range { (yv - 16.0) * 255.0 / 219.0 } else { yv };
                let (cb, cr) = if video_range { (cb * 255.0 / 224.0, cr * 255.0 / 224.0) } else { (cb, cr) };
                let (r, g, b) = if frame.is_bt601() {
                    (luma + 1.402 * cr, luma - 0.3441 * cb - 0.7141 * cr, luma + 1.772 * cb)
                } else {
                    (luma + 1.5748 * cr, luma - 0.1873 * cb - 0.4681 * cr, luma + 1.8556 * cb)
                };
                let dst = (y * width + x) * 4;
                rgba[dst] = r.clamp(0.0, 255.0) as u8;
                rgba[dst + 1] = g.clamp(0.0, 255.0) as u8;
                rgba[dst + 2] = b.clamp(0.0, 255.0) as u8;
                rgba[dst + 3] = 255;
            }
        }
    } else {
        return Err("formato de frame no admitido".into());
    }
    Ok(rgba)
}
