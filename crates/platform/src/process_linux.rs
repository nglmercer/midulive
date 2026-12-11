//! Información y ajustes del proceso en Linux.

use std::sync::atomic::{AtomicBool, Ordering};

/// Ejecuta `work` en un hilo propio llamado `name` con captura de pánicos.
pub fn spawn_detached(name: &str, work: impl FnOnce() + Send + 'static) {
    use std::sync::{Arc, Mutex};
    let clean: String = name.chars().filter(|&c| c != '\0').take(15).collect();
    let slot = Arc::new(Mutex::new(Some(work)));
    let inner = slot.clone();
    match std::thread::Builder::new().name(clean).spawn(move || {
        let work = inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            crate::from_system(work);
        }
    }) {
        Ok(_) => {}
        Err(e) => {
            log::error!("No se pudo crear el hilo {name}: {e}; se ejecuta en el hilo actual");
            // Mejor bloquear este cierre que perderlo: sólo ocurre si el sistema
            // no puede crear más hilos.
            let work = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(work) = work {
                crate::from_system(work);
            }
        }
    }
}

/// Segundos de CPU (usuario + sistema) que lleva consumidos el proceso.
pub fn cpu_time_secs() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` es una estructura rusage que getrusage rellena.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return 0.0;
    }
    // SAFETY: estructura de enteros inicializada a cero y rellenada por el sistema.
    let usage = unsafe { usage.assume_init() };
    let secs = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
    secs(usage.ru_utime) + secs(usage.ru_stime)
}

/// Clase de calidad de servicio (QoS) de un hilo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadQos {
    UserInteractive,
    UserInitiated,
    Utility,
}

/// Linux no expone la QoS de GCD. Los plazos ya los controla el reloj del engine;
/// se devuelve true para conservar la semántica de «mejor esfuerzo aplicado».
pub fn set_thread_qos(_qos: ThreadQos) -> bool {
    true
}

/// Memoria residente del proceso en bytes (`VmRSS`). En Linux no existe una
/// métrica exactamente equivalente al `phys_footprint` de macOS.
pub fn phys_footprint() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb = status.lines().find_map(|line| line.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse::<u64>().ok())?;
    Some(kb * 1024)
}


/// Suspende o reanuda un proceso hijo controlado por la aplicación. Se usa para
/// que fuentes ocultas no sigan decodificando en procesos auxiliares.
pub fn set_process_suspended(pid: u32, suspended: bool) -> bool {
    let signal = if suspended { libc::SIGSTOP } else { libc::SIGCONT };
    // SAFETY: kill no accede a memoria del proceso llamador; el pid procede de un
    // hijo creado por la aplicación y un proceso ya terminado sólo produce ESRCH.
    let rc = unsafe { libc::kill(pid as libc::pid_t, signal) };
    rc == 0
}

fn cpu_model() -> Option<String> {
    let info = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    info.lines().find_map(|line| line.split_once(':').filter(|(k, _)| k.trim() == "model name").map(|(_, v)| v.trim().to_string()))
}

fn os_pretty_name() -> Option<String> {
    let release = std::fs::read_to_string("/etc/os-release").ok()?;
    release.lines().find_map(|line| {
        let value = line.strip_prefix("PRETTY_NAME=")?;
        Some(value.trim_matches('"').to_string())
    })
}

/// Equivalente aproximado de los `sysctl` que usa la app:
/// - `machdep.cpu.brand_string` → modelo de `/proc/cpuinfo`
/// - `kern.osproductversion` → `PRETTY_NAME` de `/etc/os-release`
pub fn sysctl_string(name: &str) -> Option<String> {
    match name {
        "machdep.cpu.brand_string" => cpu_model(),
        "kern.osproductversion" => os_pretty_name(),
        _ => None,
    }
}

fn meminfo_kb(key: &str) -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    info.lines().find_map(|line| line.strip_prefix(key)?.trim().strip_suffix("kB")?.trim().parse().ok())
}

/// Equivalente aproximado de los contadores usados por la telemetría.
pub fn sysctl_u64(name: &str) -> Option<u64> {
    match name {
        "hw.memsize" => meminfo_kb("MemTotal:").map(|kb| kb * 1024),
        "hw.pagesize" => Some(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(0) as u64),
        "hw.logicalcpu" => Some(unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1) as u64),
        "hw.physicalcpu" => Some(unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1) as u64),
        "vm.page_free_count" => {
            let free = meminfo_kb("MemAvailable:").or_else(|| meminfo_kb("MemFree:"))? * 1024;
            Some(free / sysctl_u64("hw.pagesize")?.max(1))
        }
        _ => None,
    }
}

/// Token de actividad. En Linux no hay un equivalente directo a NSProcessInfo;
/// `systemd-inhibit` exigiría integración de sesión y no es imprescindible para emitir.
pub struct Activity {
    live: AtomicBool,
}

impl Activity {
    /// Marca una actividad de grabación/transmisión. El backend de energía de
    /// escritorio puede implementarse después sin cambiar el engine.
    pub fn begin_live(reason: &str, keep_display: bool) -> Self {
        log::debug!("Actividad de energía no implementada en Linux ({reason}; pantalla={keep_display})");
        Self { live: AtomicBool::new(true) }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Relaxed);
    }
}
