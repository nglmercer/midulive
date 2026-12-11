//! Captura de pantalla/ventana X11.
//!
//! X11 no necesita xdg-desktop-portal para leer el contenido de la sesión del
//! usuario. Este backend usa `x11rb` (sin exponer FFI al crate principal), copia
//! el resultado de `GetImage` a CPU y lo convierte a NV12. Es el equivalente
//! funcional del primer backend PipeWire: correcto para validación y como
//! fallback, pendiente de sustituir por DMA-BUF/Vulkan en el camino zero-copy.

use crate::cv::{BufferPool, ColorMatrix, PIXEL_FORMAT_NV12_VIDEO_RANGE, PixelBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as XfixesConnectionExt;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, ImageFormat, ImageOrder, MapState, Visualtype, Window};
use x11rb::protocol::{randr, xfixes, xproto};
use x11rb::rust_connection::RustConnection;

#[derive(Clone, Debug, PartialEq)]
pub struct X11Display {
    /// CRTC de RandR, o 0 para la raíz completa cuando RandR no está disponible.
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct X11Window {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug)]
pub enum X11Target {
    Display(u32),
    Window(u32),
}

pub struct X11Capture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl X11Capture {
    pub fn start(target: X11Target, cursor: bool, fps: u32, on_frame: impl Fn(PixelBuffer) + Send + 'static) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let thread = std::thread::Builder::new()
            .name("midulive-x11-capture".into())
            .spawn(move || {
                if let Err(error) = run_capture(stop_thread, target, cursor, fps, on_frame) {
                    log::warn!("Captura X11: {error}");
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for X11Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn connect() -> Result<(RustConnection, usize), String> {
    x11rb::connect(None).map_err(|e| format!("no se pudo conectar a X11 ({e})"))
}

pub fn displays() -> Result<Vec<X11Display>, String> {
    let (conn, screen_num) = connect()?;
    displays_on(&conn, screen_num)
}

pub fn windows() -> Result<Vec<X11Window>, String> {
    let (conn, screen_num) = connect()?;
    windows_on(&conn, screen_num)
}

fn screen<'a>(conn: &'a RustConnection, screen_num: usize) -> Result<&'a xproto::Screen, String> {
    conn.setup().roots.get(screen_num).ok_or_else(|| "X11 no devolvió la pantalla raíz".to_string())
}

fn displays_on(conn: &RustConnection, screen_num: usize) -> Result<Vec<X11Display>, String> {
    let screen = screen(conn, screen_num)?;
    let fallback = || X11Display {
        id: 0,
        name: "Pantalla X11".to_string(),
        x: 0,
        y: 0,
        width: u32::from(screen.width_in_pixels),
        height: u32::from(screen.height_in_pixels),
        primary: true,
    };
    if conn.extension_information(randr::X11_EXTENSION_NAME).ok().flatten().is_none() {
        return Ok(vec![fallback()]);
    }
    let resources = conn
        .randr_get_screen_resources_current(screen.root)
        .map_err(|e| format!("RandR no aceptó la consulta ({e})"))?
        .reply()
        .map_err(|e| format!("RandR no devolvió recursos ({e})"))?;
    let primary_output = conn.randr_get_output_primary(screen.root).ok().and_then(|cookie| cookie.reply().ok()).map(|reply| reply.output);
    let mut displays = Vec::new();
    let mut seen_crtcs = Vec::new();
    for output in resources.outputs {
        let Some(info) = conn.randr_get_output_info(output, resources.timestamp).ok().and_then(|cookie| cookie.reply().ok()) else { continue };
        if info.crtc == 0 || seen_crtcs.contains(&info.crtc) {
            continue;
        }
        let Some(crtc) = conn.randr_get_crtc_info(info.crtc, resources.timestamp).ok().and_then(|cookie| cookie.reply().ok()) else { continue };
        if crtc.width < 2 || crtc.height < 2 {
            continue;
        }
        seen_crtcs.push(info.crtc);
        let name = String::from_utf8_lossy(&info.name).trim().to_string();
        displays.push(X11Display {
            id: info.crtc,
            name: if name.is_empty() { format!("Salida {}", info.crtc) } else { name },
            x: i32::from(crtc.x),
            y: i32::from(crtc.y),
            width: u32::from(crtc.width),
            height: u32::from(crtc.height),
            primary: primary_output == Some(output),
        });
    }
    if displays.is_empty() {
        displays.push(fallback());
    } else if !displays.iter().any(|display| display.primary) {
        displays[0].primary = true;
    }
    Ok(displays)
}

fn intern(conn: &RustConnection, name: &[u8]) -> Result<u32, String> {
    conn.intern_atom(false, name)
        .map_err(|e| format!("no se pudo enviar InternAtom para {} ({e})", String::from_utf8_lossy(name)))?
        .reply()
        .map(|reply| reply.atom)
        .map_err(|e| format!("no se pudo internar {} ({e})", String::from_utf8_lossy(name)))
}

fn property_text(conn: &RustConnection, window: Window, property: u32, type_: u32) -> Option<String> {
    let reply = conn.get_property(false, window, property, type_, 0, 4096).ok()?.reply().ok()?;
    let end = reply.value.iter().position(|byte| *byte == 0).unwrap_or(reply.value.len());
    let text = String::from_utf8_lossy(&reply.value[..end]).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn wm_class(conn: &RustConnection, window: Window) -> Option<String> {
    let reply = conn.get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 4096).ok()?.reply().ok()?;
    let mut parts = reply.value.split(|byte| *byte == 0).filter(|part| !part.is_empty());
    let class = parts.next_back().or_else(|| parts.next())?;
    let text = String::from_utf8_lossy(class).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn windows_on(conn: &RustConnection, screen_num: usize) -> Result<Vec<X11Window>, String> {
    let screen = screen(conn, screen_num)?;
    let tree = conn.query_tree(screen.root).ok().and_then(|cookie| cookie.reply().ok()).ok_or_else(|| "no se pudo enumerar ventanas X11".to_string())?;
    let net_wm_name = intern(conn, b"_NET_WM_NAME")?;
    let utf8 = intern(conn, b"UTF8_STRING")?;
    let mut windows = Vec::new();
    for window in tree.children {
        let Some(attrs) = conn.get_window_attributes(window).ok().and_then(|cookie| cookie.reply().ok()) else { continue };
        if attrs.map_state != MapState::VIEWABLE || attrs.override_redirect {
            continue;
        }
        let Some(geometry) = conn.get_geometry(window).ok().and_then(|cookie| cookie.reply().ok()) else { continue };
        if geometry.width < 2 || geometry.height < 2 {
            continue;
        }
        let title = property_text(conn, window, net_wm_name, utf8)
            .or_else(|| property_text(conn, window, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into()))
            .unwrap_or_else(|| format!("Ventana {window}"));
        let app = wm_class(conn, window).unwrap_or_default();
        windows.push(X11Window {
            id: window,
            title,
            app,
            width: u32::from(geometry.width),
            height: u32::from(geometry.height),
        });
    }
    Ok(windows)
}

fn run_capture(stop: Arc<AtomicBool>, target: X11Target, cursor: bool, fps: u32, on_frame: impl Fn(PixelBuffer) + Send + 'static) -> Result<(), String> {
    let (conn, screen_num) = connect()?;
    let frame_time = Duration::from_secs_f64(1.0 / fps.clamp(1, 60) as f64);
    let mut pool: Option<BufferPool> = None;
    while !stop.load(Ordering::Acquire) {
        let start = Instant::now();
        match grab_frame(&conn, screen_num, target, cursor, &mut pool) {
            Ok(Some(frame)) => on_frame(frame),
            Ok(None) => {}
            Err(error) => return Err(error),
        }
        let elapsed = start.elapsed();
        if elapsed < frame_time {
            std::thread::sleep(frame_time - elapsed);
        }
    }
    Ok(())
}

fn grab_frame(conn: &RustConnection, screen_num: usize, target: X11Target, cursor: bool, pool: &mut Option<BufferPool>) -> Result<Option<PixelBuffer>, String> {
    let screen = screen(conn, screen_num)?;
    let (drawable, x, y, width, height, root_x, root_y) = match target {
        X11Target::Display(id) => {
            let display = displays_on(conn, screen_num)?.into_iter().find(|display| display.id == id);
            let Some(display) = display else { return Err(format!("la salida X11 {id} ya no existe")); };
            (screen.root, display.x, display.y, display.width, display.height, display.x, display.y)
        }
        X11Target::Window(window) => {
            let Some(geometry) = conn.get_geometry(window).ok().and_then(|cookie| cookie.reply().ok()) else {
                return Err(format!("la ventana X11 {window} no existe"));
            };
            let translated = conn
                .translate_coordinates(window, screen.root, 0, 0)
                .ok()
                .and_then(|cookie| cookie.reply().ok());
            let (root_x, root_y) = translated
                .map(|reply| (i32::from(reply.dst_x), i32::from(reply.dst_y)))
                .unwrap_or((0, 0));
            (window, 0, 0, u32::from(geometry.width), u32::from(geometry.height), root_x, root_y)
        }
    };
    if width < 2 || height < 2 {
        return Ok(None);
    }
    // NV12 4:2:0 necesita dimensiones pares; se recorta el último píxel impar.
    let width = width & !1;
    let height = height & !1;
    if width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
        return Err("la región X11 supera el máximo de GetImage".into());
    }
    let image = xproto::get_image(
        conn,
        ImageFormat::Z_PIXMAP,
        drawable,
        x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
        y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
        width as u16,
        height as u16,
        !0,
    )
    .map_err(|e| format!("no se pudo enviar GetImage ({e})"))?
    .reply()
    .map_err(|e| format!("GetImage falló ({e})"))?;
    if !matches!(image.depth, 24 | 32) {
        return Err(format!("profundidad X11 {} no soportada", image.depth));
    }
    let visual = visual(conn, screen_num, image.visual).ok_or_else(|| format!("visual X11 {} no encontrado", image.visual))?;
    if pool.as_ref().is_none_or(|pool| pool.width != width || pool.height != height) {
        *pool = BufferPool::new(width, height, PIXEL_FORMAT_NV12_VIDEO_RANGE, ColorMatrix::Bt601);
    }
    let Some(pool) = pool.as_ref() else { return Ok(None) };
    let mut pixels = image.data;
    let standard_bgr = conn.setup().image_byte_order == ImageOrder::LSB_FIRST
        && visual.red_mask == 0xff0000
        && visual.green_mask == 0xff00
        && visual.blue_mask == 0xff;
    if cursor && standard_bgr {
        let image_stride = pixels.len() / height as usize;
        overlay_cursor(conn, &mut pixels, width as usize, height as usize, image_stride, root_x, root_y);
    }
    convert_zpixmap(conn, &pixels, visual, width as usize, height as usize, pool)
}

fn visual(conn: &RustConnection, screen_num: usize, id: u32) -> Option<Visualtype> {
    let screen = conn.setup().roots.get(screen_num)?;
    screen.allowed_depths.iter().flat_map(|depth| depth.visuals.iter()).find(|visual| visual.visual_id == id).cloned()
}

fn pixel(data: &[u8], little_endian: bool) -> u32 {
    let bytes = [data[0], data[1], data[2], data[3]];
    if little_endian { u32::from_le_bytes(bytes) } else { u32::from_be_bytes(bytes) }
}

fn channel(pixel: u32, mask: u32) -> f32 {
    if mask == 0 {
        return 0.0;
    }
    let shift = mask.trailing_zeros();
    let bits = mask.count_ones();
    let max = (1u32 << bits.min(31)) - 1;
    let value = (pixel & mask) >> shift;
    value as f32 * 255.0 / max.max(1) as f32
}

fn overlay_cursor(
    conn: &RustConnection,
    pixels: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    root_x: i32,
    root_y: i32,
) {
    if conn.extension_information(xfixes::X11_EXTENSION_NAME).ok().flatten().is_none() {
        return;
    }
    let Some(cursor) = conn.xfixes_get_cursor_image().ok().and_then(|cookie| cookie.reply().ok()) else {
        return;
    };
    if cursor.width == 0 || cursor.height == 0 || cursor.cursor_image.len() < usize::from(cursor.width) * usize::from(cursor.height) {
        return;
    }
    if stride < width * 4 || pixels.len() < stride * height {
        return;
    }
    let left = i32::from(cursor.x) - i32::from(cursor.xhot) - root_x;
    let top = i32::from(cursor.y) - i32::from(cursor.yhot) - root_y;
    blend_cursor_image(
        &cursor.cursor_image,
        usize::from(cursor.width),
        usize::from(cursor.height),
        left,
        top,
        pixels,
        width,
        height,
        stride,
    );
}

fn blend_cursor_image(
    cursor_image: &[u32],
    cursor_width: usize,
    cursor_height: usize,
    left: i32,
    top: i32,
    pixels: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
) {
    if cursor_width == 0
        || cursor_height == 0
        || cursor_image.len() < cursor_width * cursor_height
        || stride < width * 4
        || pixels.len() < stride * height
    {
        return;
    }
    for cy in 0..cursor_height {
        let dst_y = top + cy as i32;
        if dst_y < 0 || dst_y >= height as i32 {
            continue;
        }
        for cx in 0..cursor_width {
            let dst_x = left + cx as i32;
            if dst_x < 0 || dst_x >= width as i32 {
                continue;
            }
            let argb = cursor_image[cy * cursor_width + cx];
            let alpha = ((argb >> 24) & 255) as u32;
            if alpha == 0 {
                continue;
            }
            let (sr, sg, sb) = (((argb >> 16) & 255) as u32, ((argb >> 8) & 255) as u32, (argb & 255) as u32);
            let offset = dst_y as usize * stride + dst_x as usize * 4;
            if alpha == 255 {
                pixels[offset] = sb as u8;
                pixels[offset + 1] = sg as u8;
                pixels[offset + 2] = sr as u8;
            } else {
                let inv = 255 - alpha;
                let blend = |src, dst: u8| ((src * alpha + u32::from(dst) * inv + 127) / 255) as u8;
                pixels[offset] = blend(sb, pixels[offset]);
                pixels[offset + 1] = blend(sg, pixels[offset + 1]);
                pixels[offset + 2] = blend(sr, pixels[offset + 2]);
            }
        }
    }
}

fn bt601_y(r: u8, g: u8, b: u8) -> u8 {
    // BT.601 vídeo-range, coeficientes enteros equivalentes a 219/255·RGB + 16.
    (((66 * r as u32 + 129 * g as u32 + 25 * b as u32 + 128) >> 8) + 16) as u8
}

fn bt601_cb(r: u8, g: u8, b: u8) -> u8 {
    let value = (-152 * r as i32 - 298 * g as i32 + 450 * b as i32 + 512) >> 10;
    (value + 128).clamp(16, 240) as u8
}

fn bt601_cr(r: u8, g: u8, b: u8) -> u8 {
    let value = (450 * r as i32 - 377 * g as i32 - 73 * b as i32 + 512) >> 10;
    (value + 128).clamp(16, 240) as u8
}

fn convert_zpixmap(
    conn: &RustConnection,
    src: &[u8],
    visual: Visualtype,
    width: usize,
    height: usize,
    pool: &BufferPool,
) -> Result<Option<PixelBuffer>, String> {
    if width < 2 || height < 2 {
        return Ok(None);
    }
    let stride = src.len() / height;
    if stride < width * 4 {
        return Err(format!("GetImage devolvió {} bytes por fila para {width} píxeles", stride));
    }
    let little = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
    // X11 true-color habitual: memoria B,G,R,X y máscaras 8+8+8. En ese caso
    // evitamos completamente la extracción genérica por máscaras en cada píxel.
    let direct_bgr = little
        && visual.red_mask == 0xff0000
        && visual.green_mask == 0xff00
        && visual.blue_mask == 0xff;
    let mut out = pool.next_mut().ok_or_else(|| "no se pudo asignar el frame NV12".to_string())?;
    {
        let mut lock = out.lock().ok_or_else(|| "no se pudo bloquear el frame NV12".to_string())?;
        let (y_plane, uv_plane) = lock
            .two_planes_mut()
            .ok_or_else(|| "frame NV12 sin planos Y/UV".to_string())?;
        for y in 0..height {
            let row = &src[y * stride..y * stride + width * 4];
            let dst_y = &mut y_plane.data[y * y_plane.stride..y * y_plane.stride + width];
            let write_uv = y % 2 == 0;
            let cy = y / 2;
            for x in 0..width {
                let px = &row[x * 4..x * 4 + 4];
                let (r, g, b) = if direct_bgr {
                    (px[2], px[1], px[0])
                } else {
                    let rgba = pixel(px, little);
                    (
                        channel(rgba, visual.red_mask) as u8,
                        channel(rgba, visual.green_mask) as u8,
                        channel(rgba, visual.blue_mask) as u8,
                    )
                };
                dst_y[x] = bt601_y(r, g, b);
                if write_uv && x % 2 == 0 {
                    let cx = x / 2;
                    let dst_uv = &mut uv_plane.data[cy * uv_plane.stride..cy * uv_plane.stride + width];
                    dst_uv[cx * 2] = bt601_cb(r, g, b);
                    dst_uv[cx * 2 + 1] = bt601_cr(r, g, b);
                }
            }
        }
    }
    Ok(Some(out.into_shared()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_scaling_uses_the_visual_mask() {
        assert_eq!(channel(0xff0000, 0xff0000), 255.0);
        assert_eq!(channel(0x00f800, 0x00f800), 255.0);
        assert_eq!(channel(0x000000, 0xff0000), 0.0);
    }

    #[test]
    fn cursor_image_blends_and_clips_bgr_pixels() {
        let mut pixels = vec![0u8; 4 * 4 * 4];
        let cursor = [0xffff0000, 0x8000ff00];
        blend_cursor_image(&cursor, 2, 1, 1, 1, &mut pixels, 4, 4, 16);
        let red = 16 + 4;
        assert_eq!(&pixels[red..red + 3], &[0, 0, 255]);
        let green = red + 4;
        assert_eq!(&pixels[green..green + 3], &[0, 128, 0]);
        assert_eq!(&pixels[..3], &[0, 0, 0]);

        blend_cursor_image(&cursor, 2, 1, -1, -1, &mut pixels, 4, 4, 16);
    }

    #[test]
    fn bt601_primary_colors_match_reference_values() {
        let cases = [
            ((255, 0, 0), (76..=86, 85..=95, 235..=240)),
            ((0, 255, 0), (140..=150, 49..=59, 29..=39)),
            ((0, 0, 255), (36..=46, 235..=240, 105..=115)),
        ];
        for ((r, g, b), (yr, ur, vr)) in cases {
            assert!(yr.contains(&bt601_y(r, g, b)), "Y rojo/verde/azul");
            assert!(ur.contains(&bt601_cb(r, g, b)), "Cb rojo/verde/azul");
            assert!(vr.contains(&bt601_cr(r, g, b)), "Cr rojo/verde/azul");
        }
    }
}
