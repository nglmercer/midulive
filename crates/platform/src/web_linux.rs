//! Navegador offscreen WebKitGTK para fuentes Browser en Linux.
//!
//! La implementación usa una `GtkOffscreenWindow` y `webkit_web_view_get_snapshot`.
//! Es una ruta CPU (una instantánea copiada por frame), equivalente funcional al
//! backend WKWebView inicial y separada del compositor Vulkan.

use gtk::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, mpsc};
use std::time::Duration;
use webkit2gtk::WebViewExt;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

struct Runtime {
    context: glib::MainContext,
}

struct PageObjects {
    _window: gtk::OffscreenWindow,
    view: webkit2gtk::WebView,
}

thread_local! {
    static PAGES: RefCell<HashMap<u64, PageObjects>> = RefCell::new(HashMap::new());
}

/// Imagen BGRA de alpha no premultiplicado, compacta (`stride = width * 4`).
pub struct WebSnapshot {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Página web offscreen. Al soltarla se cierra en el hilo GTK.
pub struct WebPage {
    id: u64,
}

fn runtime() -> Result<&'static Runtime, String> {
    let result = RUNTIME.get_or_init(|| {
        let (ready_tx, ready_rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("midulive-webkitgtk".into())
            .spawn(move || {
                let context = glib::MainContext::new();
                let _ = context.with_thread_default(|| {
                    if let Err(error) = gtk::init() {
                        let _ = ready_tx.send(Err(format!("no se pudo inicializar GTK: {error}")));
                        return;
                    }
                    let _ = ready_tx.send(Ok(context.clone()));
                    glib::MainLoop::new(Some(&context), false).run();
                });
            });
        if let Err(error) = spawned {
            return Err(format!("no se pudo crear el hilo GTK/WebKit: {error}"));
        }
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(context)) => Ok(Runtime { context }),
            Ok(Err(error)) => Err(error),
            Err(error) => Err(format!("GTK/WebKit no respondió al arrancar: {error}")),
        }
    });
    match result {
        Ok(runtime) => Ok(runtime),
        Err(error) => Err(error.clone()),
    }
}

fn css_script(css: &str) -> String {
    let literal = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(function(){{var s=document.createElement('style');s.textContent={literal};\
         (document.head||document.documentElement).appendChild(s);}})();"
    )
}

fn open_on_gtk(
    width: u32,
    height: u32,
    url: String,
    css: Option<String>,
) -> Result<(gtk::OffscreenWindow, webkit2gtk::WebView), String> {
    let window = gtk::OffscreenWindow::new();
    window.set_default_size(width as i32, height as i32);
    let view = webkit2gtk::WebView::new();
    view.set_size_request(width as i32, height as i32);
    if let Some(css) = css.filter(|css| !css.trim().is_empty()) {
        let script = css_script(&css);
        view.connect_load_changed(move |view, event| {
            if event == webkit2gtk::LoadEvent::Finished {
                view.evaluate_javascript(
                    &script,
                    None,
                    None,
                    None::<&webkit2gtk::gio::Cancellable>,
                    |_| {},
                );
            }
        });
    }
    window.add(&view);
    window.show_all();
    view.load_uri(&url);
    Ok((window, view))
}

impl WebPage {
    pub fn open(width: u32, height: u32, url: &str, css: Option<&str>) -> Result<Self, String> {
        let runtime = runtime()?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        let url = url.to_string();
        let css = css.map(str::to_string);
        let width = width.clamp(16, 4096);
        let height = height.clamp(16, 4096);
        runtime.context.invoke(move || {
            let result = open_on_gtk(width, height, url, css).map(|(window, view)| {
                PAGES.with(|pages| {
                    pages.borrow_mut().insert(id, PageObjects { _window: window, view });
                });
            });
            let _ = tx.send(result);
        });
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|error| format!("GTK/WebKit no abrió la página: {error}"))??;
        Ok(Self { id })
    }

    /// Espera una instantánea como máximo `timeout`. Devuelve `Ok(None)` si la
    /// página ya no existe (se cerró o aún no terminó de crearse).
    pub fn snapshot(&self, timeout: Duration) -> Result<Option<WebSnapshot>, String> {
        let runtime = runtime()?;
        let id = self.id;
        let (tx, rx) = mpsc::channel();
        runtime.context.invoke(move || {
            let found = PAGES.with(|pages| pages.borrow().get(&id).map(|page| page.view.clone()));
            let Some(view) = found else {
                let _ = tx.send(Ok(None));
                return;
            };
            view.snapshot(
                webkit2gtk::SnapshotRegion::Visible,
                webkit2gtk::SnapshotOptions::TRANSPARENT_BACKGROUND,
                None::<&webkit2gtk::gio::Cancellable>,
                move |result| {
                    let mapped = result
                        .map_err(|error| format!("instantánea WebKit falló: {error}"))
                        .and_then(|surface| snapshot_to_bgra(&surface));
                    let _ = tx.send(mapped.map(Some));
                },
            );
        });
        rx.recv_timeout(timeout)
            .map_err(|error| format!("instantánea WebKit no terminó: {error}"))?
    }

    pub fn close(&self) {
        let Ok(runtime) = runtime() else { return };
        let id = self.id;
        runtime.context.invoke(move || {
            PAGES.with(|pages| {
                pages.borrow_mut().remove(&id);
            });
        });
    }
}

impl Drop for WebPage {
    fn drop(&mut self) {
        self.close();
    }
}

fn snapshot_to_bgra(surface: &cairo::Surface) -> Result<WebSnapshot, String> {
    let mapped = surface
        .map_to_image(None)
        .map_err(|error| format!("no se pudo mapear la instantánea cairo: {error}"))?;
    let (width, height, stride) = (mapped.width(), mapped.height(), mapped.stride());
    if width <= 0 || height <= 0 || stride < width * 4 {
        return Err(format!("instantánea cairo con geometría no válida {width}x{height}/{stride}"));
    }
    let format = mapped.format();
    if !matches!(format, cairo::Format::ARgb32 | cairo::Format::Rgb24) {
        return Err(format!("formato cairo no admitido: {format:?}"));
    }
    let (width, height, row) = (width as usize, height as usize, width as usize * 4);
    let stride = stride as usize;
    let mut out = vec![0; row * height];
    mapped
        .with_data(|data| {
            for y in 0..height {
                let src = &data[y * stride..y * stride + row];
                let dst = &mut out[y * row..(y + 1) * row];
                dst.copy_from_slice(src);
            }
        })
        .map_err(|error| format!("datos cairo no disponibles: {error}"))?;
    // cairo ARGB32/RGB24 es BGRA/BGRX premultiplicado en little-endian. El
    // compositor mezcla con alpha recto, así que despremultiplica sólo los
    // píxeles translúcidos.
    for px in out.chunks_exact_mut(4) {
        let alpha = px[3] as u32;
        if alpha > 0 && alpha < 255 {
            for channel in &mut px[..3] {
                *channel = ((*channel as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    Ok(WebSnapshot { width: width as u32, height: height as u32, data: out })
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webkitgtk_snapshot_local_page() {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            eprintln!("sin servidor gráfico: se omite WebKitGTK");
            return;
        }
        let path = std::env::temp_dir().join(format!("midulive-webkit-test-{}.html", std::process::id()));
        std::fs::write(
            &path,
            "<!doctype html><body style='margin:0;background:rgba(0,0,0,0)'>\
             <div style='width:160px;height:90px;background:#ff0000'></div></body>",
        )
        .unwrap();
        let url = format!("file://{}", path.display());
        let page = match WebPage::open(160, 90, &url, Some("body { margin: 0 }")) {
            Ok(page) => page,
            Err(error) => {
                eprintln!("WebKitGTK no disponible en este entorno: {error}");
                return;
            }
        };
        let mut last_error = String::new();
        for _ in 0..20 {
            match page.snapshot(Duration::from_secs(2)) {
                Ok(Some(snapshot)) if snapshot.width == 160 && snapshot.height == 90 => {
                    let red_pixels = snapshot
                        .data
                        .chunks_exact(4)
                        .filter(|px| px[2] > 180 && px[1] < 80 && px[0] < 80 && px[3] > 200)
                        .count();
                    if red_pixels > 160 * 90 / 2 {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
                Ok(_) => std::thread::sleep(Duration::from_millis(100)),
                Err(error) => {
                    last_error = error;
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        panic!("WebKitGTK no produjo la página de prueba; último error: {last_error}");
    }
}
