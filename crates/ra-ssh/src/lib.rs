pub mod bootstrap;
pub mod config;
#[cfg(feature = "russh-transport")]
pub mod russh_backend;
pub mod transport;

pub use bootstrap::{BootstrapOutcome, DaemonBootstrapper, find_local_daemon_binary};
pub use config::{
    DiscoveredHost, HostSource, ResolvedSshTarget, discover_hosts, parse_ssh_g_output,
    resolve_ssh_target,
};
#[cfg(feature = "russh-transport")]
pub use russh_backend::RusshTransport;
pub use transport::{
    OpenSshTransport, SshBridgeProcess, SshCaptureOutput, SshEndpoint, SshError, SshFailureKind,
    SshTransport, shell_join_posix,
};
