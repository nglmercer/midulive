#![allow(unsafe_op_in_unsafe_fn)]
#![allow(non_upper_case_globals)]

//! Captura de pantalla/ventana por xdg-desktop-portal + PipeWire.
//!
//! El portal pide al usuario la fuente (Wayland/X11 no permiten enumerarla sin
//! consentimiento) y entrega un node id + fd de PipeWire. Esta primera versión
//! usa FFI directo de PipeWire/SPA (los bindings seguros publicados requieren
//! cabeceras PipeWire más nuevas que las de Ubuntu 22.04), copia buffers MemPtr o
//! MemFd y los convierte a NV12 antes de devolverlos a PipeWire.

use crate::cv::{BufferPool, ColorMatrix, PIXEL_FORMAT_NV12_VIDEO_RANGE, PixelBuffer};
use ashpd::{Error, PortalError, zbus::Connection};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, ResponseError};
use libspa_sys::*;
use pipewire_sys::*;
use std::ffi::c_void;
use std::os::fd::{IntoRawFd, OwnedFd};
use std::sync::{Arc, Once};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub enum PortalSource {
    Monitor(Option<u32>),
    Window(u32),
}

impl PortalSource {
    fn source_type(self) -> SourceType {
        match self {
            Self::Monitor(_) => SourceType::MONITOR,
            Self::Window(_) => SourceType::WINDOW,
        }
    }

    fn token_path(self) -> Option<std::path::PathBuf> {
        let file = match self {
            Self::Monitor(Some(id)) => format!("monitor-{id}"),
            Self::Monitor(None) => return None,
            Self::Window(id) => format!("window-{id}"),
        };
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config")))?;
        Some(base.join("midulive").join("portal-restore-tokens").join(file))
    }
}

pub struct PortalCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PortalCapture {
    /// Abre el diálogo del portal y empieza la captura en segundo plano.
    pub fn start(
        source: PortalSource,
        cursor: bool,
        fps: u32,
        consuming: Option<Arc<AtomicBool>>,
        on_frame: impl Fn(PixelBuffer) + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let thread = std::thread::Builder::new()
            .name("midulive-portal-capture".into())
            .spawn(move || {
                if let Err(error) = run_capture(stop_thread, source, cursor, fps, consuming, on_frame) {
                    log::warn!("Captura PipeWire/portal: {error}");
                }
            })
            .map_err(|error| log::warn!("No se pudo iniciar el hilo de captura PipeWire: {error}"))
            .ok();
        Self { stop, thread }
    }
}

impl Drop for PortalCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn load_portal_token(path: &std::path::Path) -> Option<String> {
    let token = std::fs::read_to_string(path).ok()?;
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_string())
}

fn save_portal_token(path: &std::path::Path, token: &str) {
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true).mode(0o600);
    if let Ok(mut file) = options.open(path) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let _ = file.write_all(token.as_bytes());
        let _ = file.write_all(b"\n");
        drop(file);
        // OpenOptions::mode sólo aplica al crearlo; el token debe quedar privado
        // también si ya existía con una umask o permisos más abiertos.
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

async fn open_portal_attempt(
    proxy: &Screencast,
    sources: SourceType,
    cursor_mode: CursorMode,
    restore_token: Option<&str>,
    persist_mode: PersistMode,
) -> Result<(u32, OwnedFd, Option<String>), Error> {
    let session = proxy.create_session(Default::default()).await?;
    let result = async {
        let options = SelectSourcesOptions::default().set_sources(sources).set_multiple(false);
        let options = if proxy.version() >= 2 { options.set_cursor_mode(cursor_mode) } else { options };
        let options = if proxy.version() >= 4 {
            options.set_restore_token(restore_token).set_persist_mode(persist_mode)
        } else {
            options
        };
        proxy.select_sources(&session, options).await?.response()?;
        let response = proxy.start(&session, None, Default::default()).await?.response()?;
        let node_id = response.streams().first().ok_or(Error::NoResponse)?.pipe_wire_node_id();
        let fd = proxy.open_pipe_wire_remote(&session, Default::default()).await?;
        Ok((node_id, fd, response.restore_token().map(ToOwned::to_owned)))
    }.await;
    if result.is_err() {
        let _ = session.close().await;
    }
    result
}

fn portal_cancelled(error: &Error) -> bool {
    matches!(error, Error::Response(ResponseError::Cancelled) | Error::Portal(PortalError::Cancelled(_)))
}

async fn open_portal(connection: Connection, source: PortalSource, cursor: bool) -> Result<Option<(u32, OwnedFd)>, String> {
    let proxy = Screencast::with_connection(connection).await.map_err(|error| error.to_string())?;
    let sources = source.source_type();
    if !proxy.available_source_types().await.map_err(|error| error.to_string())?.contains(sources) {
        return Err(format!("el portal no admite la captura de {sources:?}"));
    }
    let cursor_mode = if cursor && proxy.version() >= 2
        && proxy.available_cursor_modes().await.map_err(|error| error.to_string())?.contains(CursorMode::EMBEDDED)
    {
        CursorMode::EMBEDDED
    } else {
        CursorMode::HIDDEN
    };
    let persistence = std::env::var("MIDULIVE_PORTAL_PERSIST")
        .map(|value| !matches!(value.as_str(), "0" | "false" | "no"))
        .unwrap_or(true);
    let path = if persistence && proxy.version() >= 4 { source.token_path() } else { None };
    let mode = if path.is_some() { PersistMode::ExplicitlyRevoked } else { PersistMode::DoNot };
    let saved = path.as_deref().and_then(load_portal_token);
    let result = open_portal_attempt(&proxy, sources, cursor_mode, saved.as_deref(), mode).await;
    let result = match result {
        Err(error) if saved.is_some() && !portal_cancelled(&error) => {
            log::info!("No se pudo restaurar la fuente del portal: {error}");
            open_portal_attempt(&proxy, sources, cursor_mode, None, mode).await
        }
        result => result,
    };
    match result {
        Ok((node_id, fd, token)) => {
            if let (Some(path), Some(token)) = (path, token) {
                save_portal_token(&path, &token);
            }
            Ok(Some((node_id, fd)))
        }
        Err(error) if portal_cancelled(&error) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

struct CaptureData {
    stream: *mut pw_stream,
    format: spa_video_info_raw,
    pool: Option<BufferPool>,
    failed: bool,
    consuming: Option<Arc<AtomicBool>>,
    next_frame: Instant,
    interval: Duration,
    on_frame: Box<dyn Fn(PixelBuffer) + Send>,
}

unsafe fn cstr(text: *const std::ffi::c_char) -> String {
    if text.is_null() {
        String::new()
    } else {
        std::ffi::CStr::from_ptr(text).to_string_lossy().into_owned()
    }
}

unsafe extern "C" fn state_changed(data: *mut c_void, _old: pw_stream_state, state: pw_stream_state, error: *const std::ffi::c_char) {
    let data = &mut *(data as *mut CaptureData);
    if state == pw_stream_state_PW_STREAM_STATE_ERROR {
        data.failed = true;
        log::warn!("PipeWire stream: {}", cstr(error));
    }
}

unsafe extern "C" fn param_changed(data: *mut c_void, id: u32, param: *const spa_pod) {
    if id != SPA_PARAM_Format {
        return;
    }
    let data = &mut *(data as *mut CaptureData);
    data.pool = None;
    data.format = std::mem::zeroed();
    if param.is_null() || spa_format_video_raw_parse(param, &mut data.format) < 0 {
        return;
    }
    let info = data.format;
    let stream = data.stream;
    log::info!("PipeWire: formato {} {}x{}", info.format, info.size.width, info.size.height);
    let buffers = shared_memory_buffers_pod();
    let mut params = [buffers.as_ptr().cast::<spa_pod>()];
    let rc = pw_stream_update_params(stream, params.as_mut_ptr(), params.len() as u32);
    if rc < 0 {
        log::warn!("PipeWire: no se pudo negociar buffers de memoria compartida ({rc})");
    }
}

unsafe extern "C" fn process(data: *mut c_void) {
    let data = &mut *(data as *mut CaptureData);
    let stream = data.stream;
    let buffer = pw_stream_dequeue_buffer(stream);
    if buffer.is_null() {
        return;
    }
    let now = Instant::now();
    if now >= data.next_frame
        && data.consuming.as_ref().is_none_or(|active| active.load(Ordering::Relaxed))
        && let Some(frame) = convert_buffer(data, buffer)
    {
        data.next_frame = (data.next_frame + data.interval).max(now);
        (data.on_frame)(frame);
    }
    // El frame publicado ya es nuestro. Ningún puntero de PipeWire sobrevive
    // a este callback, ni siquiera si se renegocia el formato o se cierra el nodo.
    pw_stream_queue_buffer(stream, buffer);
}

unsafe fn loop_iterate(loop_: *mut pw_loop, timeout: i32) {
    if loop_.is_null() || (*loop_).control.is_null() {
        return;
    }
    let iface = &(*(*loop_).control).iface;
    let methods = iface.cb.funcs as *const spa_loop_control_methods;
    if methods.is_null() {
        return;
    }
    let object = iface.cb.data;
    if let Some(enter) = (*methods).enter {
        enter(object);
    }
    if let Some(iterate) = (*methods).iterate {
        iterate(object, timeout);
    }
    if let Some(leave) = (*methods).leave {
        leave(object);
    }
}

fn make_properties() -> *mut pw_properties {
    // SAFETY: todos los pares son cadenas NUL estáticas y la lista termina en un
    // puntero nulo, como exige la constructora variádica de PipeWire.
    unsafe {
        pw_properties_new(
            b"media.type\0".as_ptr().cast::<std::ffi::c_char>(),
            b"Video\0".as_ptr().cast::<std::ffi::c_char>(),
            b"media.category\0".as_ptr().cast::<std::ffi::c_char>(),
            b"Capture\0".as_ptr().cast::<std::ffi::c_char>(),
            b"media.role\0".as_ptr().cast::<std::ffi::c_char>(),
            b"Screen\0".as_ptr().cast::<std::ffi::c_char>(),
            std::ptr::null::<std::ffi::c_char>(),
        )
    }
}


// Serializador POD mínimo para anunciar formatos con Choice/Range. No usamos
// `spa_format_video_raw_build` porque las cabeceras de PipeWire 0.3 pasan varias
// fracciones por valor a varargs que las leen como punteros (segfault).
fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_ne_bytes());
}

fn pad_pod(out: &mut Vec<u8>) {
    while out.len() % 8 != 0 {
        out.push(0);
    }
}

fn pod_header(out: &mut Vec<u8>, size: u32, type_: u32) {
    push_u32(out, size);
    push_u32(out, type_);
}

fn id_value(value: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    pod_header(&mut out, 4, SPA_TYPE_Id);
    push_u32(&mut out, value);
    push_u32(&mut out, 0);
    out
}

fn choice_header(out: &mut Vec<u8>, choice: u32, child_size: u32, child_type: u32, values: usize) {
    let size = 16 + child_size as usize * values;
    pod_header(out, size as u32, SPA_TYPE_Choice);
    push_u32(out, choice);
    push_u32(out, 0);
    pod_header(out, child_size, child_type);
}

fn property_choice_ids(out: &mut Vec<u8>, key: u32, values: &[u32]) {
    push_u32(out, key);
    push_u32(out, 0);
    choice_header(out, SPA_CHOICE_Enum, 4, SPA_TYPE_Id, values.len());
    for value in values {
        push_u32(out, *value);
    }
    pad_pod(out);
}

fn property_choice_rectangles(out: &mut Vec<u8>, key: u32, default: (u32, u32), min: (u32, u32), max: (u32, u32)) {
    push_u32(out, key);
    push_u32(out, 0);
    choice_header(out, SPA_CHOICE_Range, 8, SPA_TYPE_Rectangle, 3);
    for (width, height) in [default, min, max] {
        push_u32(out, width);
        push_u32(out, height);
    }
    pad_pod(out);
}

fn property_choice_fractions(out: &mut Vec<u8>, key: u32, default: (u32, u32), min: (u32, u32), max: (u32, u32)) {
    push_u32(out, key);
    push_u32(out, 0);
    choice_header(out, SPA_CHOICE_Range, 8, SPA_TYPE_Fraction, 3);
    for (num, denom) in [default, min, max] {
        push_u32(out, num);
        push_u32(out, denom);
    }
    pad_pod(out);
}

fn property_id(out: &mut Vec<u8>, key: u32, value: u32) {
    push_u32(out, key);
    push_u32(out, 0);
    out.extend_from_slice(&id_value(value));
}

fn shared_memory_buffers_pod() -> Vec<u8> {
    let mut out = Vec::with_capacity(56);
    pod_header(&mut out, 48, SPA_TYPE_Object);
    push_u32(&mut out, SPA_TYPE_OBJECT_ParamBuffers);
    push_u32(&mut out, SPA_PARAM_Buffers);
    push_u32(&mut out, SPA_PARAM_BUFFERS_dataType);
    push_u32(&mut out, 0);
    choice_header(&mut out, SPA_CHOICE_Flags, 4, SPA_TYPE_Int, 1);
    push_u32(&mut out, (1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr));
    pad_pod(&mut out);
    out
}

/// SPA_PARAM_EnumFormat con formato, tamaño y fps negociables. El primer valor
/// es el preferido; PipeWire/el productor fijan uno dentro de los rangos.
fn video_enum_format_pod(fps: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(256);
    push_u32(&mut body, SPA_TYPE_OBJECT_Format);
    push_u32(&mut body, SPA_PARAM_EnumFormat);
    property_id(&mut body, SPA_FORMAT_mediaType, SPA_MEDIA_TYPE_video);
    property_id(&mut body, SPA_FORMAT_mediaSubtype, SPA_MEDIA_SUBTYPE_raw);
    property_choice_ids(
        &mut body,
        SPA_FORMAT_VIDEO_format,
        &[
            // En Choice/Enum el primer valor es el default y las alternativas
            // empiezan en el segundo; repetirlo es necesario para intersectar
            // correctamente con productores que fijan ese mismo formato.
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_RGBx,
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBA,
            SPA_VIDEO_FORMAT_RGB,
            SPA_VIDEO_FORMAT_NV12,
            SPA_VIDEO_FORMAT_I420,
            SPA_VIDEO_FORMAT_YUY2,
        ],
    );
    property_choice_rectangles(&mut body, SPA_FORMAT_VIDEO_size, (1280, 720), (1, 1), (8192, 8192));
    property_choice_fractions(&mut body, SPA_FORMAT_VIDEO_framerate, (fps, 1), (0, 1), (1000, 1));
    // xdg-desktop-portal-wlr exige maxFramerate durante la intersección de
    // formatos. En salidas anidadas puede anunciar 0/1 (refresh desconocido),
    // así que el rango empieza explícitamente en cero.
    property_choice_fractions(&mut body, SPA_FORMAT_VIDEO_maxFramerate, (fps, 1), (0, 1), (1000, 1));

    let mut out = Vec::with_capacity(body.len() + 8);
    pod_header(&mut out, body.len() as u32, SPA_TYPE_Object);
    out.extend_from_slice(&body);
    pad_pod(&mut out);
    out
}

fn run_capture(
    stop: Arc<AtomicBool>,
    source: PortalSource,
    cursor: bool,
    fps: u32,
    consuming: Option<Arc<AtomicBool>>,
    on_frame: impl Fn(PixelBuffer) + Send + 'static,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    // La conexión es dueña de la sesión del portal y debe vivir mientras
    // PipeWire usa el nodo. Cerrarla también descarta un selector pendiente.
    let connection = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), Connection::session()).await
    }).map_err(|_| "tiempo de espera agotado al conectar con D-Bus")?.map_err(|error| error.to_string())?;
    let result = runtime.block_on(async {
        let request = open_portal(connection.clone(), source, cursor);
        tokio::pin!(request);
        while !stop.load(Ordering::Acquire) {
            if let Ok(result) = tokio::time::timeout(Duration::from_millis(100), &mut request).await {
                return result;
            }
        }
        Ok(None)
    });
    let result = match result {
        Ok(Some((node_id, fd))) => capture_frames(node_id, fd, stop, fps, consuming, on_frame),
        Ok(None) => Ok(()),
        Err(error) => Err(error),
    };
    let _ = runtime.block_on(connection.close());
    result
}

fn capture_frames(
    node_id: u32,
    fd: OwnedFd,
    stop: Arc<AtomicBool>,
    fps: u32,
    consuming: Option<Arc<AtomicBool>>,
    on_frame: impl Fn(PixelBuffer) + Send + 'static,
) -> Result<(), String> {
    static PIPEWIRE_INIT: Once = Once::new();
    // SAFETY: el proceso inicializa PipeWire una sola vez. No se pasan argumentos.
    PIPEWIRE_INIT.call_once(|| unsafe { pw_init(std::ptr::null_mut(), std::ptr::null_mut()) });
    log::info!("Portal PipeWire: fuente node {node_id}");

    // SAFETY: PipeWire ya está inicializado; se destruye el bucle antes de salir.
    unsafe {
        let mainloop = pw_main_loop_new(std::ptr::null());
        if mainloop.is_null() {
            return Err("no se pudo crear pw_main_loop".into());
        }
        let result = run_pipewire_loop(mainloop, node_id, fd, stop, fps.max(1), consuming, on_frame);
        pw_main_loop_destroy(mainloop);
        result
    }
}

unsafe fn run_pipewire_loop(
    mainloop: *mut pw_main_loop,
    node_id: u32,
    fd: OwnedFd,
    stop: Arc<AtomicBool>,
    fps: u32,
    consuming: Option<Arc<AtomicBool>>,
    on_frame: impl Fn(PixelBuffer) + Send + 'static,
) -> Result<(), String> {
    let pw_loop = pw_main_loop_get_loop(mainloop);
    let context = pw_context_new(pw_loop, std::ptr::null_mut(), 0);
    if context.is_null() {
        return Err("no se pudo crear pw_context".into());
    }
    let core = pw_context_connect_fd(context, fd.into_raw_fd(), std::ptr::null_mut(), 0);
    if core.is_null() {
        pw_context_destroy(context);
        return Err("no se pudo conectar al remote PipeWire del portal".into());
    }
    let stream = pw_stream_new(core, b"midulive-screen\0".as_ptr().cast(), make_properties());
    if stream.is_null() {
        pw_core_disconnect(core);
        pw_context_destroy(context);
        return Err("no se pudo crear pw_stream".into());
    }

    let mut data = Box::new(CaptureData {
        stream,
        format: std::mem::zeroed(),
        pool: None,
        failed: false,
        consuming,
        next_frame: Instant::now(),
        interval: Duration::from_secs(1) / fps,
        on_frame: Box::new(on_frame),
    });
    let data_ptr = data.as_mut() as *mut CaptureData as *mut c_void;
    let mut hook: spa_hook = std::mem::zeroed();
    let mut events: pw_stream_events = std::mem::zeroed();
    events.version = PW_VERSION_STREAM_EVENTS;
    events.state_changed = Some(state_changed);
    events.param_changed = Some(param_changed);
    events.process = Some(process);
    pw_stream_add_listener(stream, &mut hook, &events, data_ptr);

    let format = video_enum_format_pod(fps);
    let mut params = [format.as_ptr().cast::<spa_pod>()];
    let rc = pw_stream_connect(
        stream,
        SPA_DIRECTION_INPUT,
        node_id,
        pw_stream_flags_PW_STREAM_FLAG_AUTOCONNECT | pw_stream_flags_PW_STREAM_FLAG_MAP_BUFFERS,
        params.as_mut_ptr(),
        params.len() as u32,
    );
    if rc < 0 {
        pw_stream_destroy(stream);
        pw_core_disconnect(core);
        pw_context_destroy(context);
        return Err(format!("pw_stream_connect falló ({rc})"));
    }

    while !stop.load(Ordering::Acquire) && !data.failed {
        loop_iterate(pw_loop, 100);
    }
    pw_stream_disconnect(stream);
    pw_stream_destroy(stream);
    pw_core_disconnect(core);
    pw_context_destroy(context);
    drop(data);
    Ok(())
}

struct DataMapping {
    ptr: *const u8,
    len: usize,
    mmap: Option<(*mut c_void, usize)>,
}

impl DataMapping {
    fn as_slice(&self) -> &[u8] {
        // SAFETY: el constructor valida que `len` bytes son legibles. En MemPtr el
        // buffer PipeWire sigue desencolado durante la conversión; en MemFd
        // el mmap vive en el guardián hasta terminar la lectura.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for DataMapping {
    fn drop(&mut self) {
        if let Some((mapped, length)) = self.mmap.take() {
            // SAFETY: `mapped,length` proceden del mmap guardado y se liberan una vez.
            unsafe { libc::munmap(mapped, length) };
        }
    }
}

unsafe fn map_data(data: *mut spa_data) -> Option<(DataMapping, i32)> {
    if data.is_null() || (*data).chunk.is_null() {
        return None;
    }
    let chunk = &*(*data).chunk;
    let (offset, size, stride) = (chunk.offset as usize, chunk.size as usize, chunk.stride);
    if size == 0 || offset.checked_add(size)? > (*data).maxsize as usize {
        return None;
    }
    let kind = (*data).type_;
    let base = (*data).data.cast::<u8>();
    if matches!(kind, SPA_DATA_MemPtr | SPA_DATA_MemFd) && !base.is_null() {
        // PW_STREAM_FLAG_MAP_BUFFERS ya mapea los MemFd normales.
        return Some((DataMapping { ptr: base.add(offset), len: size, mmap: None }, stride));
    }
    match kind {
        SPA_DATA_MemFd => {
            let fd = (*data).fd as i32;
            if fd < 0 {
                return None;
            }
            let base_offset = (*data).mapoffset as usize + offset;
            let page = libc::sysconf(libc::_SC_PAGE_SIZE);
            if page <= 0 {
                return None;
            }
            let page = page as usize;
            let aligned = base_offset / page * page;
            let delta = base_offset - aligned;
            let length = delta.checked_add(size)?;
            let mut stat: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut stat) != 0 {
                return None;
            }
            let end = base_offset.checked_add(size)? as u64;
            if stat.st_size > 0 && end > stat.st_size as u64 {
                return None;
            }
            let mapped = libc::mmap(std::ptr::null_mut(), length, libc::PROT_READ, libc::MAP_SHARED, fd, aligned as i64);
            if mapped == libc::MAP_FAILED {
                return None;
            }
            Some((
                DataMapping {
                    ptr: (mapped as *const u8).add(delta),
                    len: size,
                    mmap: Some((mapped, length)),
                },
                stride,
            ))
        }
        other => {
            log::debug!("PipeWire: tipo de buffer no soportado para copia CPU: {other}");
            None
        }
    }
}

unsafe fn copy_data(data: *mut spa_data) -> Option<(Vec<u8>, i32)> {
    let (mapping, stride) = map_data(data)?;
    Some((mapping.as_slice().to_vec(), stride))
}


unsafe fn convert_buffer(user_data: &mut CaptureData, buffer: *mut pw_buffer) -> Option<PixelBuffer> {
    if buffer.is_null() || (*buffer).buffer.is_null() {
        return None;
    }
    let (width, height) = (user_data.format.size.width, user_data.format.size.height);
    if width == 0 || height == 0 {
        return None;
    }
    let format = user_data.format.format;
    let spa_buffer = &*(*buffer).buffer;
    if spa_buffer.n_datas == 0 || spa_buffer.datas.is_null() {
        return None;
    }
    // Las ventanas pueden tener dimensiones impares. BGRA no requiere el
    // alineamiento a bloques 2×2 de NV12.
    if width % 2 != 0 || height % 2 != 0 || format == SPA_VIDEO_FORMAT_RGB {
        let (mapping, stride) = map_data(spa_buffer.datas)?;
        return copy_packed_bgra(mapping.as_slice(), stride, width, height, format);
    }
    if user_data.pool.is_none() {
        user_data.pool = BufferPool::new(width, height, PIXEL_FORMAT_NV12_VIDEO_RANGE, ColorMatrix::Bt601);
    }
    let pool = user_data.pool.as_ref()?;
    if spa_buffer.n_datas == 1
        && matches!(
            format,
            SPA_VIDEO_FORMAT_BGRx | SPA_VIDEO_FORMAT_BGRA | SPA_VIDEO_FORMAT_RGBx | SPA_VIDEO_FORMAT_RGBA
        )
        && let Some((mapping, stride)) = map_data(spa_buffer.datas)
    {
        return convert_packed_rgba_slice(mapping.as_slice(), stride, width, height, pool, format);
    }
    let mut planes = Vec::new();
    for index in 0..spa_buffer.n_datas as isize {
        planes.push(copy_data(spa_buffer.datas.offset(index))?);
    }
    match format {
        SPA_VIDEO_FORMAT_NV12 => copy_nv12_planes(&planes, width, height, pool),
        SPA_VIDEO_FORMAT_I420 => convert_i420(&planes, width, height, pool),
        SPA_VIDEO_FORMAT_YUY2 => convert_yuy2(&planes, width, height, pool),
        SPA_VIDEO_FORMAT_RGBx | SPA_VIDEO_FORMAT_RGBA | SPA_VIDEO_FORMAT_BGRx | SPA_VIDEO_FORMAT_BGRA => {
            convert_packed_rgba(&planes, width, height, pool, format)
        }
        _ => None,
    }
}

fn copy_packed_bgra(src: &[u8], stride: i32, width: u32, height: u32, format: u32) -> Option<PixelBuffer> {
    let (channels, blue_first) = match format {
        SPA_VIDEO_FORMAT_BGRx | SPA_VIDEO_FORMAT_BGRA => (4, true),
        SPA_VIDEO_FORMAT_RGBx | SPA_VIDEO_FORMAT_RGBA => (4, false),
        SPA_VIDEO_FORMAT_RGB => (3, false),
        _ => return None,
    };
    let row_bytes = (width as usize).checked_mul(channels)?;
    let stride = if stride == 0 { row_bytes } else { usize::try_from(stride).ok()? };
    if stride < row_bytes || src.len() < stride.checked_mul(height as usize - 1)?.checked_add(row_bytes)? {
        return None;
    }
    let bgra_stride = (width as usize).checked_mul(4)?;
    let mut bgra = Vec::with_capacity(bgra_stride.checked_mul(height as usize)?);
    for row in src.chunks(stride).take(height as usize) {
        for pixel in row[..row_bytes].chunks_exact(channels) {
            let (blue, red) = if blue_first { (pixel[0], pixel[2]) } else { (pixel[2], pixel[0]) };
            bgra.extend_from_slice(&[blue, pixel[1], red, 255]);
        }
    }
    PixelBuffer::from_bgra_plane(width, height, ColorMatrix::Bt709, bgra, bgra_stride)
}

fn write_rows(dst: &mut [u8], dst_stride: usize, src: &[u8], src_stride: usize, bytes: usize, rows: usize) {
    if src_stride == 0 {
        return;
    }
    let src_stride = src_stride as usize;
    for y in 0..rows {
        let (src_start, dst_start) = (y * src_stride, y * dst_stride);
        if src_start + bytes <= src.len() && dst_start + bytes <= dst.len() {
            dst[dst_start..dst_start + bytes].copy_from_slice(&src[src_start..src_start + bytes]);
        }
    }
}

fn copy_nv12_planes(planes: &[(Vec<u8>, i32)], width: u32, height: u32, pool: &BufferPool) -> Option<PixelBuffer> {
    if planes.len() < 2 {
        return None;
    }
    let (w, h) = (width as usize, height as usize);
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        {
            let plane = lock.plane_mut(0)?;
            write_rows(plane.data, plane.stride, &planes[0].0, planes[0].1 as usize, w, h);
        }
        {
            let plane = lock.plane_mut(1)?;
            write_rows(plane.data, plane.stride, &planes[1].0, planes[1].1 as usize, w, h / 2);
        }
    }
    Some(out.into_shared())
}

fn convert_i420(planes: &[(Vec<u8>, i32)], width: u32, height: u32, pool: &BufferPool) -> Option<PixelBuffer> {
    if planes.len() < 3 {
        return None;
    }
    let (w, h) = (width as usize, height as usize);
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        {
            let plane = lock.plane_mut(0)?;
            write_rows(plane.data, plane.stride, &planes[0].0, planes[0].1 as usize, w, h);
        }
        let plane = lock.plane_mut(1)?;
        for cy in 0..h / 2 {
            let uvw = w / 2;
            let u_start = cy * planes[1].1.max(0) as usize;
            let v_start = cy * planes[2].1.max(0) as usize;
            let dst = &mut plane.data[cy * plane.stride..cy * plane.stride + w];
            for x in 0..uvw {
                if u_start + x < planes[1].0.len() && v_start + x < planes[2].0.len() {
                    dst[x * 2] = planes[1].0[u_start + x];
                    dst[x * 2 + 1] = planes[2].0[v_start + x];
                }
            }
        }
    }
    Some(out.into_shared())
}

fn convert_yuy2(planes: &[(Vec<u8>, i32)], width: u32, height: u32, pool: &BufferPool) -> Option<PixelBuffer> {
    let (src, stride) = planes.first()?;
    let (w, h) = (width as usize, height as usize);
    let stride = (*stride).max((w * 2) as i32) as usize;
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        for y in 0..h {
            let start = y * stride;
            if start + w * 2 > src.len() { break; }
            let row = &src[start..start + w * 2];
            {
                let y_plane = lock.plane_mut(0)?;
                let dst = &mut y_plane.data[y * y_plane.stride..y * y_plane.stride + w];
                for x in 0..w { dst[x] = row[x * 2]; }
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

fn bt601_y(r: u8, g: u8, b: u8) -> u8 {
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

fn convert_packed_rgba(planes: &[(Vec<u8>, i32)], width: u32, height: u32, pool: &BufferPool, format: spa_video_format) -> Option<PixelBuffer> {
    let (src, stride) = planes.first()?;
    convert_packed_rgba_slice(src, *stride, width, height, pool, format)
}

fn convert_packed_rgba_slice(src: &[u8], stride: i32, width: u32, height: u32, pool: &BufferPool, format: spa_video_format) -> Option<PixelBuffer> {
    let (w, h) = (width as usize, height as usize);
    let stride = stride.max((w * 4) as i32) as usize;
    // Nombres SPA en orden de bytes en memoria para los formatos little-endian habituales.
    let rgb_order = matches!(format, SPA_VIDEO_FORMAT_RGBx | SPA_VIDEO_FORMAT_RGBA);
    let mut out = pool.next_mut()?;
    {
        let mut lock = out.lock()?;
        let (y_plane, uv_plane) = lock.two_planes_mut()?;
        for y in 0..h {
            let start = y * stride;
            if start + w * 4 > src.len() { break; }
            let row = &src[start..start + w * 4];
            let dst_y = &mut y_plane.data[y * y_plane.stride..y * y_plane.stride + w];
            let write_uv = y % 2 == 0;
            let cy = y / 2;
            for x in 0..w {
                let px = &row[x * 4..x * 4 + 4];
                let (r, g, b) = if rgb_order {
                    (px[0], px[1], px[2])
                } else {
                    (px[2], px[1], px[0])
                };
                dst_y[x] = bt601_y(r, g, b);
                if write_uv && x % 2 == 0 {
                    let cx = x / 2;
                    let dst_uv = &mut uv_plane.data[cy * uv_plane.stride..cy * uv_plane.stride + w];
                    dst_uv[cx * 2] = bt601_cb(r, g, b);
                    dst_uv[cx * 2 + 1] = bt601_cr(r, g, b);
                }
            }
        }
    }
    Some(out.into_shared())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_format_pod_is_aligned_and_has_object_header() {
        let pod = video_enum_format_pod(30);
        assert_eq!(pod.len() % 8, 0);
        assert_eq!(u32::from_ne_bytes(pod[0..4].try_into().unwrap()) as usize + 8, pod.len());
        assert_eq!(u32::from_ne_bytes(pod[4..8].try_into().unwrap()), SPA_TYPE_Object);
        assert_eq!(u32::from_ne_bytes(pod[8..12].try_into().unwrap()), SPA_TYPE_OBJECT_Format);
        assert_eq!(u32::from_ne_bytes(pod[12..16].try_into().unwrap()), SPA_PARAM_EnumFormat);
    }

    #[test]
    fn negotiates_shared_memory_without_dma_buf() {
        let pod = shared_memory_buffers_pod();
        let read = |offset: usize| u32::from_ne_bytes(pod[offset..offset + 4].try_into().unwrap());
        assert_eq!(pod.len(), 56);
        assert_eq!(read(8), SPA_TYPE_OBJECT_ParamBuffers);
        assert_eq!(read(16), SPA_PARAM_BUFFERS_dataType);
        assert_eq!(read(32), SPA_CHOICE_Flags);
        assert_eq!(read(48), (1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr));
    }

    #[test]
    fn packed_bgra_conversion_writes_bt601_nv12() {
        let pool = BufferPool::new(2, 2, PIXEL_FORMAT_NV12_VIDEO_RANGE, ColorMatrix::Bt601).unwrap();
        // Un píxel rojo puro en memoria B,G,R,X.
        let src = vec![0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0];
        let frame = convert_packed_rgba_slice(&src, 8, 2, 2, &pool, SPA_VIDEO_FORMAT_BGRA).unwrap();
        let lock = frame.lock_read().unwrap();
        let y = lock.plane(0).unwrap();
        let uv = lock.plane(1).unwrap();
        assert!((81..=83).contains(&y.row(0, 2)[0]));
        assert!((89..=91).contains(&uv.row(0, 2)[0]));
        assert!((239..=241).contains(&uv.row(0, 2)[1]));
    }

    #[test]
    fn packed_rgb_capture_preserves_odd_window_dimensions_and_stride() {
        let src = [1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9];
        let frame = copy_packed_bgra(&src, 4, 1, 3, SPA_VIDEO_FORMAT_RGB).unwrap();
        assert_eq!((frame.width(), frame.height()), (1, 3));
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        assert_eq!(plane.row(0, 4), [3, 2, 1, 255]);
        assert_eq!(plane.row(2, 4), [9, 8, 7, 255]);
    }
}
