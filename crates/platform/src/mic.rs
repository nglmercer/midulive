//! Entrada de micrófono en Linux.
//!
//! Usa CPAL con PulseAudio cuando está disponible y ALSA como respaldo.
//! (PipeWire expone normalmente sus fuentes a través del plugin PulseAudio.)
//! CPAL oculta los detalles de cada backend; el resto de la aplicación recibe
//! muestras f32 intercaladas junto con canales y frecuencia para remuestrear si
//! el dispositivo no trabaja a 48 kHz.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, Device, FromSample, Host, HostId, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use crate::audio_devices::device_info;
pub use crate::audio_devices::DeviceInfo as InputDeviceInfo;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub enum CaptureSource<'a> {
    Microphone(Option<&'a str>),
    SystemMonitor(&'a str),
}

struct PulseHost {
    host: Option<Host>,
    retry_at: Option<Instant>,
}

static PULSE_HOST: Mutex<PulseHost> = Mutex::new(PulseHost { host: None, retry_at: None });

pub(crate) fn query_host<T>(query: impl Fn(&Host) -> Result<T, cpal::Error>) -> Result<T, cpal::Error> {
    // Comparte la conexión entre sondeos de dispositivos y nuevas capturas.
    let mut pulse = PULSE_HOST.lock().unwrap();
    if pulse.host.is_none() && pulse.retry_at.is_none_or(|at| Instant::now() >= at) {
        pulse.host = cpal::host_from_id(HostId::PulseAudio).ok();
        pulse.retry_at = Some(Instant::now() + Duration::from_secs(5));
    }
    if let Some(host) = &pulse.host {
        match query(host) {
            Ok(value) => return Ok(value),
            Err(error) => {
                log::debug!("PulseAudio no disponible: {error}");
                pulse.host = None;
                pulse.retry_at = Some(Instant::now() + Duration::from_secs(5));
            }
        }
    }
    drop(pulse);
    query(&cpal::host_from_id(HostId::Alsa)?)
}

pub fn input_devices() -> Vec<InputDeviceInfo> {
    query_host(|host| Ok(host.input_devices()?.filter(is_microphone).filter_map(device_info).collect())).unwrap_or_default()
}

pub fn default_input_device() -> Option<InputDeviceInfo> {
    query_host(default_microphone).ok().flatten().and_then(device_info)
}

fn is_monitor(id: &cpal::DeviceId) -> bool {
    id.host() == HostId::PulseAudio && id.id().ends_with(".monitor")
}

fn is_microphone(device: &Device) -> bool {
    device.id().is_ok_and(|id| !is_monitor(&id))
}

fn default_microphone(host: &Host) -> Result<Option<Device>, cpal::Error> {
    if let Some(device) = host.default_input_device().filter(is_microphone) {
        return Ok(Some(device));
    }
    Ok(host.input_devices()?.find(is_microphone))
}

/// Origen monitor de la salida predeterminada de PulseAudio/PipeWire.
pub fn default_monitor_id() -> Option<String> {
    query_host(|host| {
        if host.id() != HostId::PulseAudio {
            return Ok(None);
        }
        let Some(sink) = host.default_output_device().and_then(|device| device.id().ok()) else {
            return Ok(None);
        };
        let monitor = cpal::DeviceId::new(HostId::PulseAudio, format!("{}.monitor", sink.id()));
        Ok(host.input_devices()?.any(|device| device.id().is_ok_and(|id| id == monitor))
            .then(|| monitor.to_string()))
    }).ok().flatten()
}

fn find_device(source: CaptureSource<'_>) -> Result<Device, String> {
    let (wanted, monitor) = match source {
        CaptureSource::Microphone(wanted) => (wanted, false),
        CaptureSource::SystemMonitor(wanted) => (Some(wanted), true),
    };
    if let Some(wanted) = wanted.filter(|id| !id.is_empty()) {
        let id: cpal::DeviceId = wanted.parse().map_err(|error: cpal::Error| error.to_string())?;
        if is_monitor(&id) != monitor {
            return Err(format!("el dispositivo de audio no corresponde al canal: {wanted}"));
        }
        let find = |host: &Host| Ok(host.input_devices()?.find(|device| device.id().is_ok_and(|candidate| candidate == id)));
        let device = if id.host() == HostId::Alsa {
            cpal::host_from_id(HostId::Alsa).and_then(|host| find(&host))
        } else {
            query_host(find)
        };
        return device.map_err(|error| error.to_string())?.ok_or_else(|| format!("entrada de audio no encontrada: {wanted}"));
    }
    if monitor {
        return Err("no hay monitor de la salida del sistema".into());
    }
    query_host(default_microphone).map_err(|error| error.to_string())?
        .ok_or_else(|| "no hay micrófono predeterminado".to_string())
}

fn build_typed<T>(
    device: &Device,
    config: StreamConfig,
    failed: Arc<AtomicBool>,
    mut on_samples: impl FnMut(&[f32], usize, u32) + Send + 'static,
) -> Result<Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let rate = config.sample_rate;
    let err = move |error: cpal::Error| {
        if matches!(error.kind(), cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::HostUnavailable | cpal::ErrorKind::StreamInvalidated) {
            failed.store(true, Ordering::Release);
        }
        log::warn!("Captura de audio: {error}");
    };
    let mut scratch = Vec::new();
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _| {
                scratch.clear();
                scratch.extend(data.iter().map(|sample| f32::from_sample(*sample)));
                on_samples(&scratch, channels, rate);
            },
            err,
            Some(Duration::from_secs(2)),
        )
        .map_err(|error| error.to_string())
}

pub struct MicCapture {
    stream: Stream,
    device_id: String,
    failed: Arc<AtomicBool>,
}

impl MicCapture {
    pub fn start(source: CaptureSource<'_>, on_samples: impl FnMut(&[f32], usize, u32) + Send + 'static) -> Result<Self, String> {
        let device = find_device(source)?;
        let device_id = device.id().map_err(|error| error.to_string())?;
        let config = device.default_input_config().map_err(|error| error.to_string())?;
        let format = config.sample_format();
        let mut config = config.config();
        if device_id.host() == HostId::PulseAudio {
            // El tamaño predeterminado de PulseAudio/PipeWire acumula bloques
            // demasiado grandes para el mezclador. Pide fragmentos de 20 ms.
            config.buffer_size = BufferSize::Fixed(config.sample_rate.div_ceil(50));
        }
        let failed = Arc::new(AtomicBool::new(false));
        let report_failure = failed.clone();
        let stream = match format {
            SampleFormat::I8 => build_typed::<i8>(&device, config, report_failure, on_samples),
            SampleFormat::I16 => build_typed::<i16>(&device, config, report_failure, on_samples),
            SampleFormat::I24 => build_typed::<cpal::I24>(&device, config, report_failure, on_samples),
            SampleFormat::I32 => build_typed::<i32>(&device, config, report_failure, on_samples),
            SampleFormat::U8 => build_typed::<u8>(&device, config, report_failure, on_samples),
            SampleFormat::U16 => build_typed::<u16>(&device, config, report_failure, on_samples),
            SampleFormat::U24 => build_typed::<cpal::U24>(&device, config, report_failure, on_samples),
            SampleFormat::U32 => build_typed::<u32>(&device, config, report_failure, on_samples),
            SampleFormat::F32 => build_typed::<f32>(&device, config, report_failure, on_samples),
            SampleFormat::F64 => build_typed::<f64>(&device, config, report_failure, on_samples),
            other => return Err(format!("formato de micrófono no admitido: {other}")),
        }?;
        stream.play().map_err(|error| error.to_string())?;
        Ok(Self { stream, device_id: device_id.to_string(), failed })
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        let _ = self.stream.pause();
    }
}

#[cfg(test)]
mod tests {
    use super::{HostId, is_monitor};
    use cpal::DeviceId;

    #[test]
    fn only_pulseaudio_output_monitors_are_excluded_from_microphones() {
        assert!(is_monitor(&DeviceId::new(HostId::PulseAudio, "alsa_output.usb.monitor")));
        assert!(!is_monitor(&DeviceId::new(HostId::PulseAudio, "alsa_input.usb.mic")));
        assert!(!is_monitor(&DeviceId::new(HostId::Alsa, "named.monitor")));
    }
}
