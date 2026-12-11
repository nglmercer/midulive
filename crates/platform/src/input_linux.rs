//! Hooks globales de ratón en Linux: pendiente backend X11/Wayland.
use std::sync::{Arc, Mutex};

pub struct MouseButtonHook {
    buttons: Arc<Mutex<Vec<i64>>>,
    learning: Arc<std::sync::atomic::AtomicBool>,
}

impl MouseButtonHook {
    pub fn start(_on_press: impl Fn(i64) + Send + 'static) -> Self {
        Self { buttons: Arc::new(Mutex::new(Vec::new())), learning: Default::default() }
    }

    pub fn set_buttons(&self, buttons: impl IntoIterator<Item = i64>) {
        *self.buttons.lock().unwrap_or_else(|e| e.into_inner()) = buttons.into_iter().collect();
    }

    pub fn set_learning(&self, on: bool) {
        self.learning.store(on, std::sync::atomic::Ordering::Relaxed);
    }
}

pub fn has_permission() -> bool {
    true
}
