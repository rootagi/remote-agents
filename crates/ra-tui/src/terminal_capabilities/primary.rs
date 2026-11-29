//! Detect local Linux PRIMARY without blocking input or consuming an inherited Wayland socket.

use super::PasteOwner;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(crate) fn detect_primary_selection() -> Arc<AtomicBool> {
    if super::is_ssh_session()
        || super::is_tmux_session()
        || super::is_wsl_session()
        || matches!(super::paste_owner(), PasteOwner::Terminal(_))
        || std::env::var_os("WAYLAND_SOCKET").is_some()
    {
        return Default::default();
    }
    let display = std::env::var_os("DISPLAY");
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return Arc::new(AtomicBool::new(false));
    }
    Arc::new(AtomicBool::new(display.is_some()))
}
