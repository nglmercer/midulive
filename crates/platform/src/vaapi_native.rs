use super::{Params, Path};
use std::ffi::{CStr, CString, c_char, c_void};
use std::os::unix::ffi::OsStrExt as _;
use std::ptr::{self, NonNull};

#[repr(C)]
struct Packet {
    data: *const u8,
    len: usize,
    pts: i64,
    keyframe: i32,
}

unsafe extern "C" {
    fn midulive_va_open(path: *const c_char, params: *const Params, out: *mut *mut c_void) -> i32;
    fn midulive_va_close(encoder: *mut c_void);
    fn midulive_va_send(
        encoder: *mut c_void,
        y: *const u8,
        y_stride: usize,
        uv: *const u8,
        uv_stride: usize,
        pts: i64,
        keyframe: i32,
    ) -> i32;
    fn midulive_va_flush(encoder: *mut c_void) -> i32;
    fn midulive_va_receive(encoder: *mut c_void, out: *mut Packet) -> i32;
    fn midulive_va_error(error: i32, message: *mut c_char, size: usize);
}

pub(super) struct Encoder(NonNull<c_void>);

// SAFETY: el handle tiene un solo dueño y todos sus métodos requieren &mut.
// FFmpeg no exige que una sesión VA-API siga en el hilo donde se creó.
unsafe impl Send for Encoder {}

impl Encoder {
    pub(super) fn new(path: &Path, params: &Params) -> Result<Self, String> {
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|error| error.to_string())?;
        let mut handle = ptr::null_mut();
        // SAFETY: los tres punteros viven hasta que retorna la llamada. C
        // libera la sesión parcial en error y transmite el ownership en éxito.
        check(unsafe { midulive_va_open(path.as_ptr(), params, &mut handle) })?;
        NonNull::new(handle)
            .map(Self)
            .ok_or_else(|| "VA-API no devolvió una sesión".into())
    }

    pub(super) fn send(
        &mut self,
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
        pts: i64,
        keyframe: bool,
    ) -> Result<(), String> {
        // SAFETY: VaapiEncoder verifica tamaño y stride antes de llegar aquí.
        // El adaptador copia los planos antes de devolver el control a Rust.
        check(unsafe {
            midulive_va_send(
                self.0.as_ptr(),
                y.as_ptr(),
                y_stride,
                uv.as_ptr(),
                uv_stride,
                pts,
                i32::from(keyframe),
            )
        })
    }

    pub(super) fn flush(&mut self) -> Result<(), String> {
        // SAFETY: el handle es válido y está bajo un préstamo exclusivo.
        check(unsafe { midulive_va_flush(self.0.as_ptr()) })
    }

    pub(super) fn receive(&mut self) -> Result<Option<(&[u8], i64, bool)>, String> {
        let mut packet = Packet {
            data: ptr::null(),
            len: 0,
            pts: 0,
            keyframe: 0,
        };
        // SAFETY: el adaptador escribe en un Packet válido y retiene el buffer
        // hasta la próxima llamada mutante o hasta destruir la sesión.
        let status = unsafe { midulive_va_receive(self.0.as_ptr(), &mut packet) };
        check(status)?;
        if status == 0 {
            return Ok(None);
        }
        if packet.data.is_null() || packet.len == 0 || packet.len > isize::MAX as usize {
            return Err("VA-API devolvió un paquete inválido".into());
        }
        // SAFETY: el slice no sobrevive al préstamo exclusivo de la sesión.
        let data = unsafe { std::slice::from_raw_parts(packet.data, packet.len) };
        Ok(Some((data, packet.pts, packet.keyframe != 0)))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: el handle tiene un solo dueño y no se usará de nuevo.
        unsafe { midulive_va_close(self.0.as_ptr()) };
    }
}

fn check(status: i32) -> Result<(), String> {
    if status >= 0 {
        return Ok(());
    }
    let mut message = [0u8; 128];
    // SAFETY: el buffer es escribible y su tamaño se pasa explícitamente.
    unsafe { midulive_va_error(status, message.as_mut_ptr().cast(), message.len()) };
    let message = CStr::from_bytes_until_nul(&message).ok();
    Err(message.map_or_else(
        || format!("error FFmpeg {status}"),
        |s| s.to_string_lossy().into_owned(),
    ))
}
