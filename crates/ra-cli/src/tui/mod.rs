pub mod app;
pub mod input;
pub mod local_agent_transport;
pub mod remote_transport;
pub mod render;

pub use app::{PermissionModalState, ToolCallDisplay, TranscriptKind, TranscriptLine, TuiApp};
pub use input::{TuiAction, handle_key_event};
pub use render::render;
