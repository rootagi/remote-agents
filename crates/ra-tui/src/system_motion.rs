//! Reads the TUI host's accessibility preference once at launch.
//!
//! Detection never changes persisted configuration or consults the app server. An unavailable
//! preference preserves configured behavior; an explicit request for less motion suppresses all
//! effects governed by `tui.animations`. Restart the TUI after changing the OS preference.

use std::sync::OnceLock;

use crate::motion::MotionMode;

static SYSTEM_MOTION: OnceLock<MotionMode> = OnceLock::new();

pub(crate) async fn initialize() {
    let mode = detect().await.unwrap_or(MotionMode::Animated);
    let _ = SYSTEM_MOTION.set(mode);
}

pub(crate) fn mode() -> MotionMode {
    SYSTEM_MOTION.get().copied().unwrap_or(MotionMode::Animated)
}

#[cfg(target_os = "macos")]
async fn detect() -> Option<MotionMode> {
    let workspace = objc2_app_kit::NSWorkspace::sharedWorkspace();
    Some(if workspace.accessibilityDisplayShouldReduceMotion() {
        MotionMode::Reduced
    } else {
        MotionMode::Animated
    })
}

#[cfg(windows)]
async fn detect() -> Option<MotionMode> {
    use windows_sys::Win32::UI::WindowsAndMessaging::SPI_GETCLIENTAREAANIMATION;
    use windows_sys::Win32::UI::WindowsAndMessaging::SystemParametersInfoW;

    let mut enabled: windows_sys::core::BOOL = 0;
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL to this valid, aligned pointer.
    let success = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            /*uiparam*/ 0,
            (&mut enabled as *mut windows_sys::core::BOOL).cast(),
            /*fwinini*/ 0,
        )
    };
    (success != 0).then(|| MotionMode::from_animations_enabled(enabled != 0))
}

#[cfg(target_os = "linux")]
async fn detect() -> Option<MotionMode> {
    if std::env::var_os("REDUCED_MOTION").is_some_and(|v| v == "1" || v == "true") {
        Some(MotionMode::Reduced)
    } else {
        None
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
async fn detect() -> Option<MotionMode> {
    None
}
