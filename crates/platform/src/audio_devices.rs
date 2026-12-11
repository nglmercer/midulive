//! Dispositivos de reproducción del sistema, sin abrir flujos de audio.

use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, Host};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PlaybackDevices {
    pub connected: Vec<DeviceInfo>,
    pub default: Option<DeviceInfo>,
}

pub(crate) fn device_info(device: Device) -> Option<DeviceInfo> {
    let id = device.id().ok()?.to_string();
    let name = device.description().map(|d| d.name().to_string()).unwrap_or_else(|_| id.clone());
    Some(DeviceInfo { id, name })
}

pub fn playback_devices() -> PlaybackDevices {
    #[cfg(target_os = "linux")]
    let devices = crate::mic::query_host(read_playback_devices);
    #[cfg(target_os = "macos")]
    let devices = read_playback_devices(&cpal::default_host());
    devices.unwrap_or_default()
}

fn read_playback_devices(host: &Host) -> Result<PlaybackDevices, cpal::Error> {
    let connected = host.output_devices()?.filter_map(device_info).collect();
    let default = host.default_output_device().and_then(device_info);
    Ok(PlaybackDevices { connected, default })
}
