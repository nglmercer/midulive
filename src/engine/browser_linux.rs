//! Fuente de navegador Linux mediante WebKitGTK offscreen.
//!
//! Es una ruta de instantáneas CPU: WebKit dibuja la página y cada captura se
//! copia a un `PixelBuffer` BGRA. Mantiene el contrato del engine (publicación en
//! `FrameSlot`, captura sólo con consumidores y recuperación de páginas colgadas)
//! sin exponer GTK/WebKit fuera de `crates/platform`.

use super::capture::FrameSlot;
use super::sys::{BufferPool, ColorMatrix, PIXEL_FORMAT_32BGRA, PixelBuffer};
use crate::config::BrowserSource;
use parking_lot::Mutex;
use platform::web::WebPage;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const RETRY_OPEN: Duration = Duration::from_secs(5);
const RECREATE_AFTER_FAILURES: Duration = Duration::from_secs(3);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(900);

type SharedPage = Arc<Mutex<Option<Arc<WebPage>>>>;

pub struct BrowserCapture {
    stop: Arc<AtomicBool>,
    page: SharedPage,
    ticker: Option<JoinHandle<()>>,
}

impl BrowserCapture {
    pub fn start(source: &BrowserSource, slot: Arc<FrameSlot>, active: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let page: SharedPage = Arc::new(Mutex::new(None));
        let ticker = {
            let (source, slot, active, stop, page) =
                (source.clone(), slot, active, stop.clone(), page.clone());
            std::thread::Builder::new()
                .name("midulive-browser-linux".into())
                .spawn(move || browser_loop(source, slot, active, stop, page))
                .map_err(|error| log::warn!("No se pudo crear el hilo del navegador Linux: {error}"))
                .ok()
        };
        Self { stop, page, ticker }
    }
}

impl Drop for BrowserCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.join();
        }
        // Cerrar la página después de parar el reloj evita que una instantánea en
        // curso encuentre una entrada a medio cerrar en el hilo GTK.
        self.page.lock().take();
    }
}

fn browser_loop(
    source: BrowserSource,
    slot: Arc<FrameSlot>,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    shared_page: SharedPage,
) {
    let fps = source.fps.clamp(1, 60) as u64;
    let interval = Duration::from_nanos(1_000_000_000 / fps);
    let mut next = Instant::now();
    let mut retry_at = Instant::now() - RETRY_OPEN;
    let mut failures_since = None::<Instant>;
    let mut last = None::<PixelBuffer>;
    let size = (source.width.clamp(16, 4096) as usize, source.height.clamp(16, 4096) as usize);
    let Some(pool) = BufferPool::new(
        size.0 as u32,
        size.1 as u32,
        PIXEL_FORMAT_32BGRA,
        ColorMatrix::Bt709,
    ) else {
        log::warn!("Tamaño de fuente de navegador no válido: {}x{}", size.0, size.1);
        return;
    };

    while !stop.load(Ordering::Relaxed) {
        next += interval;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
        if stop.load(Ordering::Relaxed) || !active.load(Ordering::Relaxed) {
            failures_since = None;
            continue;
        }

        if shared_page.lock().is_none() && now >= retry_at {
            match open_page(&source) {
                Ok(page) => {
                    log::info!("Fuente de navegador Linux abierta con WebKitGTK: {}", host_of(&source.url));
                    *shared_page.lock() = Some(Arc::new(page));
                    retry_at = now + RETRY_OPEN;
                }
                Err(error) => {
                    log::warn!("No se pudo abrir la fuente de navegador Linux: {error}");
                    retry_at = now + RETRY_OPEN;
                    continue;
                }
            }
        }

        let Some(page) = shared_page.lock().clone() else {
            continue;
        };
        match page.snapshot(SNAPSHOT_TIMEOUT) {
            Ok(Some(snapshot)) => {
                failures_since = None;
                // Comparar antes de copiar evita una copia completa por tick en
                // páginas estáticas; sólo los frames realmente nuevos entran al pool.
                if !last
                    .as_ref()
                    .is_some_and(|previous| same_snapshot_pixels(previous, &snapshot, size))
                    && let Some(frame) = write_snapshot(&pool, &snapshot)
                {
                    last = Some(frame.clone());
                    slot.publish(frame);
                }
            }
            Ok(None) => {
                // La página desapareció del registro GTK: se abrirá de nuevo.
                shared_page.lock().take();
                retry_at = Instant::now() + RETRY_OPEN;
            }
            Err(error) => {
                let began = failures_since.get_or_insert_with(Instant::now);
                if began.elapsed() >= RECREATE_AFTER_FAILURES {
                    log::warn!(
                        "La fuente de navegador Linux no responde ({error}); se vuelve a abrir: {}",
                        host_of(&source.url)
                    );
                    shared_page.lock().take();
                    failures_since = None;
                    retry_at = Instant::now();
                }
            }
        }
    }
}

fn open_page(source: &BrowserSource) -> Result<WebPage, String> {
    let url = source
        .resolved_url()
        .ok_or_else(|| "URL de navegador vacía o no válida".to_string())?;
    WebPage::open(
        source.width.clamp(16, 4096),
        source.height.clamp(16, 4096),
        &url,
        Some(&source.css),
    )
}

fn write_snapshot(pool: &BufferPool, snapshot: &platform::web::WebSnapshot) -> Option<PixelBuffer> {
    if snapshot.width != pool.width || snapshot.height != pool.height {
        log::debug!(
            "Instantánea WebKit de {}x{} para una fuente {}x{}; se descarta",
            snapshot.width,
            snapshot.height,
            pool.width,
            pool.height
        );
        return None;
    }
    let mut buffer = pool.next_mut()?;
    {
        let mut lock = buffer.lock()?;
        let plane = lock.plane_mut(0)?;
        let row = snapshot.width as usize * 4;
        if plane.stride < row {
            return None;
        }
        for y in 0..snapshot.height as usize {
            let dst_start = y * plane.stride;
            let dst_end = dst_start + row;
            plane.data[dst_start..dst_end].copy_from_slice(&snapshot.data[y * row..(y + 1) * row]);
        }
    }
    Some(buffer.into_shared())
}

fn same_snapshot_pixels(frame: &PixelBuffer, snapshot: &platform::web::WebSnapshot, (w, h): (usize, usize)) -> bool {
    let Some(lock) = frame.lock_read() else { return false };
    let Some(plane) = lock.plane(0) else { return false };
    let row = w * 4;
    plane.stride >= row
        && snapshot.data.len() >= row * h
        && (0..h).all(|y| plane.row(y, row) == &snapshot.data[y * row..(y + 1) * row])
}

fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or_default()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_source_publishes_webkit_frames() {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            eprintln!("sin servidor gráfico: se omite WebKitGTK");
            return;
        }
        let path = std::env::temp_dir().join(format!("midulive-browser-test-{}.html", std::process::id()));
        std::fs::write(
            &path,
            "<!doctype html><body style='margin:0;background:rgba(0,0,0,0)'>\
             <div style='width:160px;height:90px;background:#ff0000'></div></body>",
        )
        .unwrap();
        let source = BrowserSource {
            url: path.to_string_lossy().to_string(),
            width: 160,
            height: 90,
            fps: 10,
            css: String::new(),
        };
        let slot = Arc::new(FrameSlot::default());
        let active = Arc::new(AtomicBool::new(true));
        let capture = BrowserCapture::start(&source, slot.clone(), active);
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut generation = 0;
        loop {
            let Some((frame, next_generation)) = slot.wait_newer(generation, Duration::from_millis(500)) else {
                assert!(Instant::now() < deadline, "la fuente de navegador no publicó frames");
                continue;
            };
            generation = next_generation;
            assert_eq!((frame.width(), frame.height()), (160, 90));
            let red = if let Some(lock) = frame.lock_read()
                && let Some(plane) = lock.plane(0)
            {
                let row = 160 * 4;
                (0..90)
                    .flat_map(|y| plane.row(y, row).chunks_exact(4))
                    .filter(|px| px[2] > 180 && px[1] < 80 && px[0] < 80 && px[3] > 200)
                    .count()
            } else {
                0
            };
            if red > 160 * 90 / 2 {
                break;
            }
            assert!(Instant::now() < deadline, "la página WebKit no llegó a dibujarse");
        }
        drop(capture);
    }
}
