//! Master command-socket subsystem.
//!
//! Owns the unix command socket (`UnixListener`), the supervisor-side
//! state machine that forks workers and dispatches verbs to them, and the
//! audit-log envelope guarding control-plane mutations. Submodules:
//! `server` (event loop + worker bookkeeping), `tasks` (the orders the
//! workers have not answered yet), `sessions` (per-client request state),
//! `requests` (verb dispatch + audit), `rehearsal` (a start without a proxy,
//! for `sozu config check`), `upgrade` (binary reload). Long-form lifecycle: `crates/bin/src/command/LIFECYCLE.md`.

#[cfg(test)]
mod audit_trail_tests;
mod capabilities;
mod paths;
mod protected;
mod refusals;
mod rehearsal;
mod requests;
mod rollback;
mod saved_state;
pub mod server;
pub mod sessions;
mod state_save;
pub mod system;
mod tasks;
pub mod upgrade;

use std::{
    fs,
    io::Error as IoError,
    num::ParseIntError,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use mio::net::UnixListener;
use socket2::{Domain, SockAddr, Socket, Type};
use sozu_command_lib::{
    config::{Config, ConfigError},
    logging::{LogError, setup_logging_with_config},
    sd_notify,
};

use self::server::{HubError, ServerError};
pub(crate) use self::{
    rehearsal::{LeftOut, Rehearsal, http_frontend},
    requests::{answer_pages, rfc3339_utc, without_header_files},
};
use crate::{
    cli::Args,
    command::server::CommandHub,
    util::{
        UtilError, get_config_file_path, get_executable_path, setup_metrics,
        warn_on_slow_clocksource, write_pid_file,
    },
};

#[derive(thiserror::Error, Debug)]
pub enum StartError {
    #[error("failed to load config: {0}")]
    LoadConfig(ConfigError),
    #[error("could not get path of config file: {0}")]
    GetConfigPath(UtilError),
    #[error("could not delete previous socket at {0}: {1}")]
    RemoveSocket(PathBuf, IoError),
    #[error("could not bind to listener: {0}")]
    BindToListener(IoError),
    #[error("could not write PID file of main process: {0}")]
    WritePidFile(UtilError),
    #[error("failed to set metrics on the main process: {0}")]
    SetupMetrics(UtilError),
    #[error("failed to get executable path: {0}")]
    GetExecutablePath(UtilError),
    #[error("could not get path to the command socket: {0}")]
    GetSocketPath(ConfigError),
    #[error("could not create command hub: {0}")]
    CreateCommandHub(HubError),
    #[error("could not load file: {0}")]
    LoadProcFile(ConfigError),
    #[error("could parse system max file descriptors: {0}")]
    ParseSystemMaxFd(ParseIntError),
    #[error("Too many allowed connection for a worker")]
    TooManyAllowedConnections,
    #[error("could not set the unix socket permissions: {0}")]
    SetPermissions(IoError),
    #[error("could not get path to the events socket: {0}")]
    GetEventsSocketPath(ConfigError),
    #[error("could not delete previous events socket at {0}: {1}")]
    RemoveEventsSocket(PathBuf, IoError),
    #[error("could not bind to the events listener: {0}")]
    BindToEventsListener(IoError),
    #[error("could not set the events socket permissions: {0}")]
    SetEventsPermissions(IoError),
    #[error("could not launch new worker: {0}")]
    LaunchWorker(ServerError),
    #[error("could not handle SIGTERM: {0}")]
    HandleSigterm(ServerError),
    #[error("could not setup the logger: {0}")]
    SetupLogging(LogError),
}

pub fn begin_main_process(args: &Args) -> Result<(), StartError> {
    let config_file_path = get_config_file_path(args).map_err(StartError::GetConfigPath)?;

    // The file says where to log, so what the loader finds to say about it
    // waits for the logger.
    let (config, warnings) = Config::load_from_path_with_warnings(config_file_path);
    let config = config.map_err(StartError::LoadConfig)?;

    setup_logging_with_config(&config, "MAIN").map_err(StartError::SetupLogging)?;
    info!("Starting up");
    for warning in &warnings {
        warn!("{}", warning);
    }
    warn_on_slow_clocksource();
    setup_metrics(&config).map_err(StartError::SetupMetrics)?;
    write_pid_file(&config).map_err(StartError::WritePidFile)?;

    update_process_limits(&config)?;

    // SAFETY: `get_executable_path` is marked unsafe to keep its FFI
    // signature consistent across platforms (see `crates/bin/src/util.rs`).
    // On Linux it just reads `/proc/self/exe`; on FreeBSD it issues a
    // `sysctl` call with stack-allocated MIB. We are still in the
    // supervisor's single-threaded startup phase before workers are
    // forked, so no concurrent-access invariant applies.
    let executable_path = unsafe { get_executable_path().map_err(StartError::GetExecutablePath)? };

    let command_socket_path = config
        .command_socket_path()
        .map_err(StartError::GetSocketPath)?;

    let path = PathBuf::from(&command_socket_path);

    if fs::metadata(&path).is_ok() {
        info!("A socket is already present. Deleting...");
        fs::remove_file(&path).map_err(|io_err| StartError::RemoveSocket(path.clone(), io_err))?;
    }

    // `command_socket_mode`, `0o600` unless configured. Applied once, here:
    // a main upgrade inherits the bound descriptor and a reload never
    // touches the socket file, so both keep the mode set at `start`.
    let unix_listener =
        listen_with_mode(&path, config.command_socket_mode).map_err(|error| match error {
            ListenError::Bind(error) => StartError::BindToListener(error),
            ListenError::SetMode(error) => StartError::SetPermissions(error),
        })?;

    // The dedicated read-only events socket, when configured. Bound exactly
    // like the command socket above — unlink stale, bind, set the mode once,
    // listen — so an operator reasons about one sequence, not two.
    let events_listener = match config
        .events_socket_path()
        .map_err(StartError::GetEventsSocketPath)?
    {
        None => None,
        Some(events_socket_path) => {
            let events_path = PathBuf::from(&events_socket_path);

            if fs::metadata(&events_path).is_ok() {
                info!("An events socket is already present. Deleting...");
                fs::remove_file(&events_path).map_err(|io_err| {
                    StartError::RemoveEventsSocket(events_path.clone(), io_err)
                })?;
            }

            // `events_socket_mode`, `0o600` unless configured, and stricter
            // than the command socket's: this socket publishes cluster tags.
            let listener =
                listen_with_mode(&events_path, config.events_socket_mode).map_err(|error| {
                    match error {
                        ListenError::Bind(error) => StartError::BindToEventsListener(error),
                        ListenError::SetMode(error) => StartError::SetEventsPermissions(error),
                    }
                })?;

            info!("Events socket listening on {}", events_socket_path);
            Some(listener)
        }
    };

    info!("Creating command hub");
    let mut command_hub = CommandHub::new(unix_listener, events_listener, config, executable_path)
        .map_err(StartError::CreateCommandHub)?;

    // before any worker exists, so SIGTERM stops them from the first one on
    command_hub
        .handle_sigterm()
        .map_err(StartError::HandleSigterm)?;

    command_hub.boot().map_err(StartError::LaunchWorker)?;

    let upgrading = command_hub.run();

    // #228: STOPPING=1 only on a real graceful shutdown. The
    // upgrade-handoff path skips it because the old master already
    // sent `RELOADING=1` (around the dispatched `upgrade_main`) and
    // the forked new master will own its own `READY=1` / `STOPPING=1`
    // lifecycle. An old-master `STOPPING=1` here would race the new
    // master's `MAINPID=` and flip the unit to inactive prematurely.
    if !upgrading && let Err(e) = sd_notify::notify(sd_notify::STATE_STOPPING) {
        warn!("could not notify systemd STOPPING=1: {}", e);
    }

    info!("main process stopped");
    Ok(())
}

/// The step of [`listen_with_mode`] that failed: its callers have an error for each.
#[derive(Debug)]
pub(crate) enum ListenError {
    Bind(IoError),
    SetMode(IoError),
}

/// Listen on the Unix socket `path`, whose file has `mode` before anybody can connect.
///
/// `UnixListener::bind` creates the file with the rights that the umask of the process
/// leaves, and listens at once. Until a `chmod` that comes after it, an account that `mode`
/// keeps out can connect if the umask lets it write, and its connection stays. A socket
/// that does not listen yet refuses everybody, so the mode is set in between.
pub(crate) fn listen_with_mode(path: &Path, mode: u32) -> Result<UnixListener, ListenError> {
    let socket = bind_with_mode(path, mode)?;
    // As many connections to accept as the system allows, like `UnixListener::bind`.
    socket.listen(i32::MAX).map_err(ListenError::Bind)?;

    Ok(UnixListener::from_std(socket.into()))
}

/// The first half of [`listen_with_mode`]: a socket whose file has `mode`, and that does
/// not listen yet.
fn bind_with_mode(path: &Path, mode: u32) -> Result<Socket, ListenError> {
    let bind = || {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.set_nonblocking(true)?;
        socket.bind(&SockAddr::unix(path)?)?;
        Ok(socket)
    };
    let socket = bind().map_err(ListenError::Bind)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(ListenError::SetMode)?;

    Ok(socket)
}

#[cfg(target_os = "linux")]
/// We check the hard_limit. The soft_limit can be changed at runtime
/// by the process or any user. hard_limit can only be changed by root
fn update_process_limits(config: &Config) -> Result<(), StartError> {
    info!("Updating process limits");
    let wanted_opened_files = (config.max_connections as u64) * 2;

    let system_max_fd = get_system_max_fd("/proc/sys/fs/file-max")?;

    if config.max_connections > system_max_fd {
        error!(
            "Proxies total max_connections can't be higher than system's file-max limit. \
            Current limit: {}, current value: {}",
            system_max_fd, config.max_connections
        );
        return Err(StartError::TooManyAllowedConnections);
    }

    // Get the soft and hard limits for the current process
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limits` is fully initialised above; `getrlimit` writes its
    // result through the pointer and returns an error code on failure
    // (we do not check it — the worst case is reading the zero-initialised
    // limits below, which fails the `rlim_max` check explicitly).
    unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) };

    // Ensure we don't exceed the hard limit
    if limits.rlim_max < wanted_opened_files {
        error!(
            "at least one worker can't have that many connections. \
              current max file descriptor hard limit is: {}, \
              configured max_connections is {} (the worker needs two file descriptors \
              per client connection)",
            limits.rlim_max, config.max_connections
        );
        return Err(StartError::TooManyAllowedConnections);
    }

    if limits.rlim_cur < wanted_opened_files && limits.rlim_cur != limits.rlim_max {
        // Try to get twice what we need to be safe, or rlim_max if we exceed that
        limits.rlim_cur = limits.rlim_max.min(wanted_opened_files * 2);
        // SAFETY: `limits` is fully initialised above; both libc calls read
        // exactly the declared `rlimit` layout and return an error code on
        // validation failure. We do not surface those errors here — the
        // process continues with its current rlimit if the syscall fails.
        unsafe {
            libc::setrlimit(libc::RLIMIT_NOFILE, &limits);

            // Refresh the data we have
            libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits);
        }
    }

    // Ensure we don't exceed the new soft limit
    if limits.rlim_cur < wanted_opened_files {
        error!(
            "at least one worker can't have that many connections. \
              current max file descriptor soft limit is: {}, \
              configured max_connections is {} (the worker needs two file descriptors \
              per client connection)",
            limits.rlim_cur, config.max_connections
        );
        return Err(StartError::TooManyAllowedConnections);
    }

    Ok(())
}

/// To ensure we don't exceed the system maximum capacity
fn get_system_max_fd(max_file_path: &str) -> Result<usize, StartError> {
    let max_file = Config::load_file(max_file_path).map_err(StartError::LoadProcFile)?;

    trace!("{}: '{}'", max_file_path, max_file);

    max_file
        .trim()
        .parse::<usize>()
        .map_err(StartError::ParseSystemMaxFd)
}

#[cfg(not(target_os = "linux"))]
fn update_process_limits(_: &Config) -> Result<(), StartError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{io::ErrorKind, os::unix::net::UnixStream};

    use super::*;

    fn mode_of(path: &Path) -> u32 {
        let file = fs::metadata(path).expect("the file of the socket");
        file.permissions().mode() & 0o777
    }

    /// `UnixListener::bind` listens at once, and the mode came next: in between, the file
    /// had the rights that the umask leaves, and an account that the mode keeps out could
    /// connect.
    ///
    /// TO SEE THIS RED: in `bind_with_mode`, listen before setting the mode.
    #[test]
    fn a_socket_has_its_mode_before_anybody_can_connect() {
        let dir = tempfile::tempdir().expect("a directory for the sockets");

        for mode in [0o600, 0o660, 0o666] {
            let path = dir.path().join(format!("{mode:o}.sock"));
            let _socket = bind_with_mode(&path, mode).expect("a socket");
            assert_eq!(mode_of(&path), mode);
            let refused = UnixStream::connect(&path).expect_err("nobody listens yet");
            assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);

            fs::remove_file(&path).expect("the file of the socket");
            let listener = listen_with_mode(&path, mode).expect("a socket that listens");
            assert_eq!(mode_of(&path), mode);
            let _client = UnixStream::connect(&path).expect("a connection");
            listener.accept().expect("the connection of the client");
            let nobody_else = listener.accept().expect_err("only one client came");
            assert_eq!(
                nobody_else.kind(),
                ErrorKind::WouldBlock,
                "the main process never waits for a client"
            );
        }
    }

    /// Each step has its own error, which `sozu start` prints.
    #[test]
    fn a_socket_that_cannot_be_created_is_reported_as_such() {
        let dir = tempfile::tempdir().expect("a directory for the sockets");
        let nowhere = dir.path().join("missing").join("sozu.sock");
        assert!(matches!(
            listen_with_mode(&nowhere, 0o600),
            Err(ListenError::Bind(error)) if error.kind() == ErrorKind::NotFound
        ));

        let taken = dir.path().join("sozu.sock");
        let _listener = listen_with_mode(&taken, 0o600).expect("a socket that listens");
        assert!(matches!(
            listen_with_mode(&taken, 0o666),
            Err(ListenError::Bind(error)) if error.kind() == ErrorKind::AddrInUse
        ));
        assert_eq!(
            mode_of(&taken),
            0o600,
            "the socket of another program keeps its mode"
        );
    }
}
