//! Telemetría de GPU. Sin una API Linux uniforme equivalente a IOAccelerator.

pub fn accelerator_utilization(_registry_id: Option<u64>) -> Option<f32> {
    None
}
