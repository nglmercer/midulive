//! Fuente de navegador: una página web (WKWebView) en una ventana fuera de
//! pantalla de la que se toman instantáneas a los fps de la fuente.
//!
//! Sólo existe mientras alguna escena que se ve la usa (la sesión de captura se
//! crea y se suelta como las demás) y sólo se capturan instantáneas mientras
//! algo consume frames: el preview está visible o hay emisión o grabación.
//! WebKit sólo se puede usar en el hilo principal: todo lo que toca la página
//! pasa por la cola principal de GCD.

use super::capture::FrameSlot;
use super::sys::{BufferPool, ColorMatrix, PixelBuffer};
use crate::config::BrowserSource;
use dispatch2::{DispatchQoS, DispatchQueue, GlobalQueueIdentifier};
use objc2::MainThreadMarker;
use objc2_core_graphics::CGImage;
use objc2_core_video::kCVPixelFormatType_32BGRA;
use platform::web::WebPage;
use std::cell::RefCell;
use std::collections::HashMap;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Una instantánea que no termina en este tiempo: la página está colgada.
const SNAPSHOT_STUCK: Duration = Duration::from_secs(5);
/// Segundos seguidos de instantáneas fallidas (el proceso de la página murió:
/// WebKit no lo relanza solo) tras los que se rehace la página.
const FAILING_SECS: u64 = 3;
/// Entre dos reaperturas de la misma página; si tras rehacerla sigue sin
/// dibujarse, cada vez se espera el doble (hasta `RECREATE_MAX`).
const RECREATE_EVERY: Duration = Duration::from_secs(10);
const RECREATE_MAX: Duration = Duration::from_secs(300);

/// Lo que comparten la página vigente (en el hilo principal) y su reloj.
/// Cada apertura crea su propio `PageHealth` y marca `alive = false` al cerrarla:
/// así un callback rezagado de una página colgada nunca pisa la nueva.
#[derive(Clone)]
struct PageHealth {
    alive: Arc<AtomicBool>,
    /// Hay una instantánea en curso en esta instancia.
    busy: Arc<AtomicBool>,
    /// Instantáneas fallidas seguidas.
    failures: Arc<AtomicU32>,
    /// Instantáneas que salieron bien.
    drawn: Arc<AtomicU64>,
    /// El proceso `WebContent` murió (lo avisa `WKNavigationDelegate`).
    crashed: Arc<AtomicBool>,
}

impl PageHealth {
    fn new(drawn: Arc<AtomicU64>) -> Self {
        Self {
            alive: Arc::new(AtomicBool::new(true)),
            busy: Arc::new(AtomicBool::new(false)),
            failures: Arc::default(),
            drawn,
            crashed: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Página cargada y su bandera de vida. Vive en el hilo principal.
type Page = (WebPage, Arc<AtomicBool>);

thread_local! {
    /// Páginas abiertas, por id. Sólo se toca desde el hilo principal.
    static PAGES: RefCell<HashMap<u64, Page>> = RefCell::new(HashMap::new());
}

/// Sesión de captura de una página. Al soltarla se cierra la página.
pub struct BrowserCapture {
    id: u64,
    stop: Arc<AtomicBool>,
}

impl BrowserCapture {
    /// `active`: hay alguien consumiendo frames (preview visible o emisión).
    pub fn start(source: &BrowserSource, slot: Arc<FrameSlot>, active: Arc<AtomicBool>) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let drawn = Arc::new(AtomicU64::new(0));
        let mut health = PageHealth::new(drawn.clone());
        let (first_source, first_slot, first_health, first_stop) =
            (source.clone(), slot.clone(), health.clone(), stop.clone());
        DispatchQueue::main().exec_async(move || {
            if !first_stop.load(Ordering::Relaxed) {
                open_page(id, &first_source, first_slot, first_health);
            }
        });

        let fps = source.fps.clamp(1, 60) as u64;
        let interval = Duration::from_nanos(1_000_000_000 / fps);
        let stop_ticker = stop.clone();
        let page_source = source.clone();
        let spawned = std::thread::Builder::new().name("midulive-browser".into()).spawn(move || {
            let mut next = Instant::now();
            let mut awake = true;
            let mut requested_at = Instant::now();
            let mut recreated_at: Option<Instant> = None;
            let (mut recreate_wait, mut drawn_then) = (RECREATE_EVERY, 0);
            let profile = super::frame_timings_enabled();
            let (mut rate_since, mut rate_drawn, mut rate_shown) = (Instant::now(), 0, slot.generation());
            while !stop_ticker.load(Ordering::Relaxed) {
                next += interval;
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else {
                    next = now;
                }
                // Sin consumidores (ventana oculta y sin emisión) la página se duerme.
                let consuming = active.load(Ordering::Relaxed);
                if consuming != awake {
                    awake = consuming;
                    DispatchQueue::main().exec_async(move || set_page_awake(id, consuming));
                }
                let now = Instant::now();
                if !consuming {
                    // La espera de una instantánea sólo cuenta mientras se piden.
                    requested_at = now;
                    continue;
                }
                // Una página colgada no termina su instantánea; una cuyo proceso
                // `WebContent` murió lo avisa al momento o acumula fallos. Se rehace.
                let crashed = health.crashed.load(Ordering::Acquire);
                let stuck = health.busy.load(Ordering::Acquire)
                    && now.saturating_duration_since(requested_at) >= SNAPSHOT_STUCK;
                let failing = u64::from(health.failures.load(Ordering::Relaxed)) >= FAILING_SECS * fps;
                let cooldown = if crashed { Duration::from_secs(2) } else { recreate_wait };
                if (crashed || stuck || failing)
                    && recreated_at.is_none_or(|t| now.saturating_duration_since(t) >= cooldown)
                {
                    let drawn_now = drawn.load(Ordering::Relaxed);
                    recreate_wait = if recreated_at.is_some() && drawn_now == drawn_then {
                        (recreate_wait * 2).min(RECREATE_MAX)
                    } else {
                        RECREATE_EVERY
                    };
                    drawn_then = drawn_now;
                    recreated_at = Some(now);
                    requested_at = now;
                    let why = if crashed {
                        "cerró su proceso web"
                    } else if stuck {
                        "no responde"
                    } else {
                        "dejó de dibujarse"
                    };
                    log::warn!("La fuente de navegador de {} {why}: se vuelve a abrir", host_of(&page_source.url));
                    health.alive.store(false, Ordering::Release);
                    let fresh = PageHealth::new(drawn.clone());
                    health = fresh.clone();
                    let (source, slot, stop) = (page_source.clone(), slot.clone(), stop_ticker.clone());
                    DispatchQueue::main().exec_async(move || {
                        if stop.load(Ordering::Relaxed) {
                            close_page(id);
                            return;
                        }
                        close_page(id);
                        open_page(id, &source, slot, fresh);
                    });
                    continue;
                }
                if profile && now.saturating_duration_since(rate_since) >= Duration::from_secs(5) {
                    let (total, shown) = (drawn.load(Ordering::Relaxed), slot.generation());
                    let secs = now.saturating_duration_since(rate_since).as_secs_f64();
                    log::info!(
                        "navegador {}: {:.1} instantáneas/s, {:.1} distintas (pedidas a {fps})",
                        host_of(&page_source.url),
                        (total - rate_drawn) as f64 / secs,
                        (shown - rate_shown) as f64 / secs,
                    );
                    (rate_since, rate_drawn, rate_shown) = (now, total, shown);
                }
                // Una instantánea en curso como mucho; sin consumidores, ninguna.
                if health.busy.swap(true, Ordering::AcqRel) {
                    continue;
                }
                requested_at = now;
                let busy = health.busy.clone();
                DispatchQueue::main().exec_async(move || snapshot(id, busy));
            }
        });
        if let Err(e) = spawned {
            log::warn!("No se pudo crear el hilo de la fuente de navegador: {e}");
        }
        Self { id, stop }
    }
}

impl Drop for BrowserCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let id = self.id;
        DispatchQueue::main().exec_async(move || close_page(id));
    }
}

/// Sólo el servidor de una URL: las de los overlays llevan su clave en la ruta
/// o en los parámetros, y el registro no debe guardarla.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or_default()
}

/// JavaScript que añade `css` a la página como hoja de estilos.
fn css_script(css: &str) -> String {
    let literal = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(function(){{var s=document.createElement('style');s.textContent={literal};\
         (document.head||document.documentElement).appendChild(s);}})();"
    )
}

fn open_page(id: u64, source: &BrowserSource, slot: Arc<FrameSlot>, health: PageHealth) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(url) = source.resolved_url() else { return };
    let (w, h) = (source.width.clamp(16, 4096) as f64, source.height.clamp(16, 4096) as f64);
    let size = (w as usize, h as usize);
    let pool = BufferPool::new(size.0 as u32, size.1 as u32, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709).map(Arc::new);
    let last = Arc::new(Mutex::new(None::<PixelBuffer>));
    let script = (!source.css.trim().is_empty()).then(|| css_script(&source.css));
    // WebKit conserva el bloque hasta terminar la instantánea, incluso si se cierra la página.
    let PageHealth { alive, busy, failures, drawn, crashed } = health;
    let alive_cb = alive.clone();
    let terminated_out = Arc::new(Mutex::new(None::<Arc<AtomicBool>>));
    let terminated_cb = terminated_out.clone();
    let page = WebPage::open(mtm, (w, h), script.as_deref(), move |cg| {
        if !alive_cb.load(Ordering::Acquire) {
            return;
        }
        if terminated_cb.lock().as_ref().is_some_and(|t| t.load(Ordering::Acquire)) {
            crashed.store(true, Ordering::Release);
            busy.store(false, Ordering::Release);
            return;
        }
        let Some(pool) = pool.clone() else {
            busy.store(false, Ordering::Release);
            return;
        };
        let Some(cg) = cg else {
            failures.fetch_add(1, Ordering::Relaxed);
            busy.store(false, Ordering::Release);
            return;
        };
        failures.store(0, Ordering::Relaxed);
        drawn.fetch_add(1, Ordering::Relaxed);
        // Volcar y comparar la imagen, fuera del hilo principal (el de la interfaz).
        let (slot, last, busy, alive) = (slot.clone(), last.clone(), busy.clone(), alive_cb.clone());
        DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(DispatchQoS::UserInitiated))
            .exec_async(move || {
                platform::autoreleasepool(|| {
                    if alive.load(Ordering::Acquire)
                        && let Some(frame) = draw(&cg, &pool)
                    {
                        // Una página quieta da la misma imagen: no se publica y el
                        // compositor no recompone ni repinta el preview por ella.
                        let mut last = last.lock();
                        if !last.as_ref().is_some_and(|previous| same_pixels(previous, &frame, size))
                            && alive.load(Ordering::Acquire)
                        {
                            *last = Some(frame.clone());
                            slot.publish(frame);
                        }
                    }
                    busy.store(false, Ordering::Release);
                });
            });
    });
    *terminated_out.lock() = Some(page.terminated_flag());
    if !page.load(&url) {
        log::warn!("URL no válida en una fuente de navegador: {url}");
    }
    PAGES.with(|pages| pages.borrow_mut().insert(id, (page, alive)));
}

fn set_page_awake(id: u64, awake: bool) {
    PAGES.with(|pages| {
        if let Some((page, _)) = pages.borrow().get(&id) {
            page.set_awake(awake);
        }
    });
}

fn close_page(id: u64) {
    let removed = PAGES.with(|pages| pages.borrow_mut().remove(&id));
    if let Some((page, alive)) = removed {
        alive.store(false, Ordering::Release);
        page.close();
    }
}

fn snapshot(id: u64, busy: Arc<AtomicBool>) {
    PAGES.with(|pages| {
        let pages = pages.borrow();
        let Some((page, _)) = pages.get(&id) else {
            busy.store(false, Ordering::Release);
            return;
        };
        if page.terminated_flag().load(Ordering::Acquire) {
            busy.store(false, Ordering::Release);
            return;
        }
        page.snapshot();
    });
}

/// Vuelca la instantánea en un buffer BGRA premultiplicado con IOSurface.
fn draw(cg: &CGImage, pool: &BufferPool) -> Option<PixelBuffer> {
    let mut buffer = pool.next_mut()?;
    // WebKit entrega sRGB: en un contexto sRGB se copia sin convertir el color
    // (con DeviceRGB, CoreGraphics convertía cada píxel para dar lo mismo).
    // Copia (sin mezclar): la instantánea cubre todo el buffer, así que no
    // hace falta borrar antes lo que quedara del frame anterior del pool.
    let color_space = platform::cg::srgb()?;
    buffer.draw_image(cg, &color_space).then(|| buffer.into_shared())
}

/// ¿Los dos buffers (BGRA del mismo pool) tienen los mismos píxeles?
fn same_pixels(a: &PixelBuffer, b: &PixelBuffer, (w, h): (usize, usize)) -> bool {
    if a == b {
        return true;
    }
    let (Some(lock_a), Some(lock_b)) = (a.lock_read(), b.lock_read()) else { return false };
    let (Some(pa), Some(pb)) = (lock_a.plane(0), lock_b.plane(0)) else { return false };
    let row = w * 4;
    pa.stride >= row
        && pb.stride >= row
        && (0..h).all(|y| {
            let (ra, rb) = (pa.row(y, row), pb.row(y, row));
            ra.len() == row && ra == rb
        })
}

#[cfg(test)]
mod tests {
    use super::{css_script, host_of};

    #[test]
    fn logs_never_keep_an_overlay_key() {
        assert_eq!(host_of("https://streamlabs.com/alert-box/v3/SECRET?x=1"), "streamlabs.com");
        assert_eq!(host_of("file:///Users/me/chat.html"), "");
        assert_eq!(host_of("localhost:3000/overlay#k"), "localhost:3000");
    }

    #[test]
    fn css_is_escaped_as_a_js_string() {
        let js = css_script("body { content: \"</style>\" }\n");
        assert!(js.contains(r#"s.textContent="body { content: \"</style>\" }\n""#), "{js}");
    }
}
