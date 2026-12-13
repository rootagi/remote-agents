//! Bridge between `ra-proto` / `ra-daemon` RPC streams and Codex's `ra-tui` rendering engine.

pub mod app_loop;
pub mod event_translator;
pub mod session_widget;

pub use app_loop::RemoteTuiConfig;
pub use app_loop::RemoteTuiTransport;
pub use app_loop::run_remote_tui;
pub use session_widget::BridgeIntent;
pub use session_widget::CopyPayloadFormat;
pub use session_widget::RemoteSessionWidget;
