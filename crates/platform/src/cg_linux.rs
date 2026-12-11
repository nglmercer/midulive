//! Información mínima de pantallas en Linux hasta implementar PipeWire/portal.

pub fn active_displays() -> Vec<u32> {
    Vec::new()
}

pub fn display_uuid(id: u32) -> String {
    format!("linux-display-{id}")
}
