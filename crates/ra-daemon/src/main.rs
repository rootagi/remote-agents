use anyhow::Context;
use clap::{Parser, Subcommand};
use ra_daemon::server::{
    daemon_socket_path, run_daemon_server, run_stdio_bridge, send_single_control_request,
};
use ra_proto::{DaemonRequest, DaemonResponse};
use std::path::PathBuf;
use std::process::Stdio;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "remote-agentsd", version = env!("CARGO_PKG_VERSION"))]
#[command(about = "Remote user-space daemon for remote-agents")]
struct DaemonCli {
    /// Override daemon Unix domain socket path
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    /// Override SQLite state DB path
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: DaemonCommand,
}

#[derive(Subcommand)]
enum DaemonCommand {
    /// Run the daemon server
    Run {
        /// Fork into background and return once the socket is listening
        #[arg(long)]
        daemonize: bool,
    },
    /// Bridge stdin/stdout bytes to the running daemon Unix socket
    StdioBridge,
    /// Query status of the running daemon
    Status,
    /// Stop the running daemon gracefully
    Stop,
}

fn main() -> anyhow::Result<()> {
    let cli = DaemonCli::parse();
    let socket_path = cli.socket.unwrap_or_else(daemon_socket_path);
    let db_path = cli.db.unwrap_or_else(default_db_path);

    if let DaemonCommand::Run { daemonize: true } = cli.command {
        spawn_background_daemon(&socket_path, &db_path)?;
        return Ok(());
    }

    init_logging(&cli.command);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to build Tokio runtime")?;

    rt.block_on(async move {
        match cli.command {
            DaemonCommand::Run { .. } => run_daemon_server(socket_path, db_path).await,
            DaemonCommand::StdioBridge => run_stdio_bridge(&socket_path).await,
            DaemonCommand::Status => {
                let resp = send_single_control_request(&socket_path, DaemonRequest::Status).await?;
                match resp {
                    DaemonResponse::Status(info) => {
                        println!("{}", serde_json::to_string_pretty(&info)?);
                        Ok(())
                    }
                    other => anyhow::bail!("unexpected response: {other:?}"),
                }
            }
            DaemonCommand::Stop => {
                let _ = send_single_control_request(&socket_path, DaemonRequest::Shutdown).await?;
                Ok(())
            }
        }
    })
}

fn init_logging(cmd: &DaemonCommand) {
    // Never write logs to stdout/stderr during stdio-bridge unless RUST_LOG is explicitly set.
    let filter = match cmd {
        DaemonCommand::StdioBridge => EnvFilter::new("error"),
        _ => EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn default_db_path() -> PathBuf {
    let host_id = ra_daemon::server::compute_host_id();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/state"))
        .join("remote-agents")
        .join(host_id)
        .join("sessions.db")
}

fn spawn_background_daemon(socket_path: &PathBuf, db_path: &PathBuf) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("cannot determine remote-agentsd path")?;
    if let Some(parent) = db_path.parent() {
        ra_config::ensure_private_dir(parent)?;
    }
    let log_path = db_path.with_file_name("daemon.log");
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed opening {}", log_path.display()))?;
    let log_err = log_file.try_clone()?;

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--socket")
        .arg(socket_path)
        .arg("--db")
        .arg(db_path)
        .arg("run")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                rustix::process::setsid().map_err(std::io::Error::other)?;
                Ok(())
            });
        }
    }

    let mut child = cmd
        .spawn()
        .context("failed spawning background remote-agentsd")?;
    for _ in 0..100 {
        if let Ok(Some(status)) = child.try_wait() {
            anyhow::bail!(
                "remote-agentsd exited prematurely with status {status}; check {}",
                log_path.display()
            );
        }
        #[cfg(unix)]
        if std::os::unix::net::UnixStream::connect(socket_path).is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    anyhow::bail!(
        "timed out waiting for remote-agentsd socket {}",
        socket_path.display()
    );
}
