use std::{
    ffi::OsString,
    fs::{File, OpenOptions, read_link},
    io::{Error as IoError, Write},
    os::{fd::BorrowedFd, unix::io::RawFd},
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
use libc::{cpu_set_t, pid_t};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, FdFlag, fcntl},
    sys::{
        signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, kill, sigaction},
        wait::waitpid,
    },
    unistd::{AccessFlags, Pid, access},
};
use sozu_command_lib::config::Config;
use sozu_lib::metrics::{self, MetricError};

use crate::{cli, command};

/// Open a close-on-exec handle for a process whose identity the caller owns.
#[cfg(target_os = "linux")]
pub(crate) fn open_pidfd(pid: pid_t) -> Result<std::os::fd::OwnedFd, IoError> {
    use std::os::fd::{FromRawFd, OwnedFd};

    // SAFETY: pidfd_open takes an integer pid and zero flags and returns a
    // fresh descriptor on success.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(IoError::last_os_error());
    }
    // SAFETY: the successful syscall transferred ownership to the caller.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

#[derive(thiserror::Error, Debug)]
pub enum UtilError {
    #[error("could not get flags (F_GETFD) on file descriptor {0}: {1}")]
    GetFlags(RawFd, Errno),
    #[error("could not convert flags for file descriptor {0}")]
    ConvertFlags(RawFd),
    #[error("could not set flags for file descriptor {0}: {1}")]
    SetFlags(RawFd, Errno),
    #[error("could not create pid file {0}: {1}")]
    CreatePidFile(String, IoError),
    #[error("could not write pid file {0}: {1}")]
    WritePidFile(String, IoError),
    #[error("could not sync pid file {0}: {1}")]
    SyncPidFile(String, IoError),
    #[error("Failed to convert PathBuf {0} to String: {1:?}")]
    OsString(PathBuf, OsString),
    #[error("could not read file {0}: {1}")]
    Read(String, IoError),
    #[error("could not disable core dumps (RLIMIT_CORE): {0}")]
    DisableCoreDumps(IoError),
    #[error("could not make the process non-dumpable (PR_SET_DUMPABLE): {0}")]
    DisableDumpable(IoError),
    #[error("failed to retrieve current executable path: {0}")]
    CurrentExe(IoError),
    #[error("could not setup metrics: {0}")]
    SetupMetrics(MetricError),
    #[error(
        "Configuration file hasn't been specified. Either use -c with the start command,
    or use the SOZU_CONFIG environment variable when building sozu."
    )]
    GetConfigFilePath,
}

/// Establish the supervisor's child-waiting policy before spawning a child.
pub(crate) fn ensure_waitable_children() -> Result<(), Errno> {
    // Both explicit SIG_IGN and SA_NOCLDWAIT allow the kernel to auto-reap.
    let action = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
    // SAFETY: the action is initialized and Sōzu owns its supervisor's
    // SIGCHLD disposition. The event loop collects child status with waitpid.
    unsafe { sigaction(Signal::SIGCHLD, &action) }?;
    Ok(())
}

/// Kill and synchronously reap a child that cannot be handed to the event loop.
///
/// The supervisor must have made the child waitable before spawning it and
/// must own its wait status exclusively until this call. This keeps the PID
/// reserved even if the child exits before the signal is sent.
///
/// Once a forked replacement fails before registration, no `WorkerSession`
/// exists to own its PID. Closing its channels makes it exit, but only an
/// explicit `waitpid` prevents the exited process from remaining a zombie.
pub fn kill_and_reap_child(pid: i32, description: &str) {
    let pid = Pid::from_raw(pid);
    let _ = kill(pid, Signal::SIGKILL);
    loop {
        match waitpid(pid, None) {
            Ok(_) | Err(Errno::ECHILD) => return,
            Err(Errno::EINTR) => continue,
            Err(error) => {
                warn!("could not reap failed {} {}: {}", description, pid, error);
                return;
            }
        }
    }
}

/// FD_CLOEXEC is set by default on every fd in Rust standard lib,
/// so we need to remove the flag on the client, otherwise
/// it won't be accessible
pub fn enable_close_on_exec(raw_fd: RawFd) -> Result<i32, UtilError> {
    // SAFETY: `BorrowedFd::borrow_raw` requires `raw_fd` to remain open and
    // not be closed by anyone else for the borrow's lifetime. The caller
    // owns `raw_fd` (typically a freshly-created tempfile or unix socket
    // pair end), and we only use `fd` for `fcntl` calls before returning.
    let fd = unsafe { BorrowedFd::borrow_raw(raw_fd) };
    let old_flags =
        fcntl(fd, FcntlArg::F_GETFD).map_err(|err_no| UtilError::GetFlags(raw_fd, err_no))?;

    let mut new_flags = FdFlag::from_bits(old_flags).ok_or(UtilError::ConvertFlags(raw_fd))?;

    new_flags.insert(FdFlag::FD_CLOEXEC);

    fcntl(fd, FcntlArg::F_SETFD(new_flags)).map_err(|err_no| UtilError::SetFlags(raw_fd, err_no))
}

/// FD_CLOEXEC is set by default on every fd in Rust standard lib,
/// so we need to remove the flag on the client, otherwise
/// it won't be accessible
pub fn disable_close_on_exec(raw_fd: RawFd) -> Result<i32, UtilError> {
    // SAFETY: `BorrowedFd::borrow_raw` requires `raw_fd` to remain open and
    // not be closed by anyone else for the borrow's lifetime. The caller
    // owns `raw_fd` (typically a freshly-created tempfile or unix socket
    // pair end), and we only use `fd` for `fcntl` calls before returning.
    let fd = unsafe { BorrowedFd::borrow_raw(raw_fd) };
    let old_flags =
        fcntl(fd, FcntlArg::F_GETFD).map_err(|err_no| UtilError::GetFlags(raw_fd, err_no))?;

    let mut new_flags = FdFlag::from_bits(old_flags).ok_or(UtilError::ConvertFlags(raw_fd))?;

    new_flags.remove(FdFlag::FD_CLOEXEC);

    fcntl(fd, FcntlArg::F_SETFD(new_flags)).map_err(|err_no| UtilError::SetFlags(raw_fd, err_no))
}

/// Keep the memory of this process out of core dumps and away from same-user
/// inspection, before it reads or decodes any health check header value.
///
/// The core limit is dropped to zero, soft and hard, so a crash leaves no dump
/// and the process cannot raise it back. On Linux and Android the process also
/// becomes non-dumpable: a same-user `ptrace`, `/proc/<pid>/mem` or
/// `/proc/<pid>/exe` access is then refused without `CAP_SYS_PTRACE`. The
/// setting is per process and does not survive an `exec`, so every `sozu`
/// process applies it again as its first action.
pub fn harden_process() -> Result<(), UtilError> {
    let no_core = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `setrlimit` only reads the `rlimit` it is given, which lives for
    // the whole call.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &no_core) } != 0 {
        return Err(UtilError::DisableCoreDumps(IoError::last_os_error()));
    }
    disable_dumpable()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn disable_dumpable() -> Result<(), UtilError> {
    // SAFETY: `PR_SET_DUMPABLE` takes plain integers and no pointer.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(UtilError::DisableDumpable(IoError::last_os_error()));
    }
    Ok(())
}

/// Other platforms have no `PR_SET_DUMPABLE`; the zero core limit still holds.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn disable_dumpable() -> Result<(), UtilError> {
    Ok(())
}

pub fn setup_metrics(config: &Config) -> Result<(), UtilError> {
    if let Some(metrics) = config.metrics.as_ref() {
        return metrics::setup(
            &metrics.address,
            "MAIN",
            metrics.tagged_metrics,
            metrics.prefix.clone(),
            metrics.detail,
        )
        .map_err(UtilError::SetupMetrics);
    }
    Ok(())
}

/// Where the main process writes its pid, if anywhere: the `pid_file_path` of the
/// configuration, or the path the package was built with (`SOZU_PID_FILE_PATH`,
/// exported by `crates/bin/build.rs`).
fn pid_file_path(config: &Config) -> Option<&str> {
    choose_pid_file(
        config.pid_file_path.as_deref(),
        option_env!("SOZU_PID_FILE_PATH"),
    )
}

/// The path `configured` by the operator, or the one `built_in` the binary. A
/// variable that was empty at build time names no file.
fn choose_pid_file<'a>(configured: Option<&'a str>, built_in: Option<&'a str>) -> Option<&'a str> {
    configured.or(built_in.filter(|path| !path.is_empty()))
}

pub fn write_pid_file(config: &Config) -> Result<(), UtilError> {
    if let Some(path) = pid_file_path(config) {
        let mut file = File::create(path)
            .map_err(|io_err| UtilError::CreatePidFile(path.to_owned(), io_err))?;

        // SAFETY: `libc::getpid` takes no input pointers, never fails, and
        // returns a value type. No invariant beyond "FFI signature matches libc".
        let pid = unsafe { libc::getpid() };

        file.write_all(format!("{pid}").as_bytes())
            .map_err(|write_err| UtilError::WritePidFile(path.to_owned(), write_err))?;
        file.sync_all()
            .map_err(|sync_err| UtilError::SyncPidFile(path.to_owned(), sync_err))?;
    }
    Ok(())
}

/// Symbolic links followed while resolving a missing pid file, Linux's
/// `MAXSYMLINKS`; a longer chain already fails the first `open` with `ELOOP`.
const MAX_SYMLINKS: usize = 40;

/// Check that the configured pid file can be published later by
/// [`publish_pid_file`], without changing anything on disk.
///
/// A replacement main calls this before PREPARED, while a failure still rolls
/// back to the old main: an unwritable path (a directory, a missing parent, a
/// read-only file system, a denied permission) fails here instead of after
/// COMMIT. An existing file is opened for writing but never truncated, so the
/// old main's pid stays published if the upgrade rolls back. A missing file
/// is not created: only the directory that will hold it is checked for write
/// and search access, and [`publish_pid_file`] creates it after COMMIT. When
/// the path is a dangling symlink, that directory is the parent of the link's
/// final target, which `O_CREAT` follows and creates. Creating the file here
/// would leave an empty pid file behind every rolled-back upgrade, including
/// one where the old main SIGKILLs this process before it could clean up.
///
/// Some failures cannot be detected without creating a file: `ENOSPC`, an
/// exhausted inode or disk quota, or a security module denying the create.
/// They surface only in [`publish_pid_file`] after COMMIT, where the upgrade
/// can no longer roll back, so they are logged and the new main keeps running
/// (systemd still learns its pid through `MAINPID=`).
pub fn open_pid_file(config: &Config) -> Result<Option<(String, Option<File>)>, UtilError> {
    let Some(path) = pid_file_path(config) else {
        return Ok(None);
    };
    match OpenOptions::new().write(true).truncate(false).open(path) {
        Ok(file) => Ok(Some((path.to_owned(), Some(file)))),
        Err(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
            // `O_CREAT` follows a dangling symlink and creates its final
            // target, so that target's directory is the one to check.
            let mut target = PathBuf::from(path);
            for _ in 0..MAX_SYMLINKS {
                if !std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
                    break;
                }
                let link = read_link(&target)
                    .map_err(|io_err| UtilError::CreatePidFile(path.to_owned(), io_err))?;
                target = match target.parent() {
                    Some(parent) => parent.join(link),
                    None => link,
                };
            }
            if std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(UtilError::CreatePidFile(
                    path.to_owned(),
                    IoError::from(Errno::ELOOP),
                ));
            }
            let parent = match target.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            };
            access(parent, AccessFlags::W_OK | AccessFlags::X_OK)
                .map_err(|errno| UtilError::CreatePidFile(path.to_owned(), IoError::from(errno)))?;
            Ok(Some((path.to_owned(), None)))
        }
        Err(io_err) => Err(UtilError::CreatePidFile(path.to_owned(), io_err)),
    }
}

/// Replace the content of the pid file checked by [`open_pid_file`] with this
/// process's pid, creating it when it did not exist then.
pub fn publish_pid_file(path: &str, file: Option<File>) -> Result<(), UtilError> {
    let mut file = match file {
        Some(file) => file,
        None => OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|io_err| UtilError::CreatePidFile(path.to_owned(), io_err))?,
    };
    // SAFETY: `libc::getpid` takes no input pointers, never fails, and
    // returns a value type. No invariant beyond "FFI signature matches libc".
    let pid = unsafe { libc::getpid() };

    file.set_len(0)
        .map_err(|write_err| UtilError::WritePidFile(path.to_owned(), write_err))?;
    file.write_all(format!("{pid}").as_bytes())
        .map_err(|write_err| UtilError::WritePidFile(path.to_owned(), write_err))?;
    file.sync_all()
        .map_err(|sync_err| UtilError::SyncPidFile(path.to_owned(), sync_err))
}

pub fn get_config_file_path(args: &cli::Args) -> Result<&str, UtilError> {
    match args.config.as_ref() {
        Some(config_file) => Ok(config_file.as_str()),
        None => option_env!("SOZU_CONFIG").ok_or(UtilError::GetConfigFilePath),
    }
}

#[cfg(target_os = "freebsd")]
/// # Safety
///
/// Calls `sysctl` with raw pointers and reconstructs a `String` from the returned buffer.
pub unsafe fn get_executable_path() -> Result<String, UtilError> {
    use libc::{CTL_KERN, KERN_PROC, KERN_PROC_PATHNAME, PATH_MAX};
    use libc::{c_void, sysctl};
    use std::os::unix::ffi::OsStringExt;

    let mut capacity = PATH_MAX as usize;
    let mut path = vec![0; capacity];

    let mib: Vec<i32> = vec![CTL_KERN, KERN_PROC, KERN_PROC_PATHNAME, -1];
    let len = mib.len() * size_of::<i32>();
    let element_size = size_of::<i32>();

    let res = sysctl(
        mib.as_ptr(),
        (len / element_size) as u32,
        path.as_mut_ptr() as *mut c_void,
        &mut capacity,
        std::ptr::null() as *const c_void,
        0,
    );
    if res != 0 {
        panic!("Could not retrieve the path of the executable");
    }

    // `sysctl` counts the NUL that ends the path.
    path.truncate(capacity.saturating_sub(1));
    utf8_path(PathBuf::from(OsString::from_vec(path)))
}

#[cfg(target_os = "linux")]
/// # Safety
///
/// Reads the current executable path via `/proc/self/exe`, which is only valid for the current process.
pub unsafe fn get_executable_path() -> Result<String, UtilError> {
    let path = read_link("/proc/self/exe")
        .map_err(|io_err| UtilError::Read("/proc/self/exe".to_string(), io_err))?;

    let mut path_str = path
        .clone()
        .into_os_string()
        .into_string()
        .map_err(|string_err| UtilError::OsString(path, string_err))?;

    if path_str.ends_with(" (deleted)") {
        // The kernel appends " (deleted)" to the symlink when the original executable has been replaced
        let len = path_str.len();
        path_str.truncate(len - 10)
    }

    Ok(path_str)
}

/// Returns a path string suitable for `execve(2)` that is **race-free against
/// on-disk binary replacement**. Used by the **worker auto-restart** path
/// only. Closes [#515].
///
/// **Scope** — read this before adding a new call site.
///
/// Sōzu has two `Command::new(...).exec()` sites that re-launch the binary:
///
/// | Site | Intent | Should use this helper? |
/// |------|--------|-------------------------|
/// | [`crates/bin/src/worker.rs`] worker auto-restart | spawn a worker matching the **running master's** version | **YES** — race-free fd-based exec |
/// | [`crates/bin/src/upgrade.rs`] master hot-upgrade | switch to the **new** on-disk binary the operator just installed | **NO** — path-based exec is the operator's intent |
///
/// The motivating bug: a master at version A spawned a worker via
/// `Command::new(executable_path).exec()` where `executable_path` was a
/// string like `/usr/bin/sozu`. If a package upgrade had replaced the
/// on-disk binary with version B between master startup and a worker
/// auto-restart, `execve(2)` resolved `/usr/bin/sozu` as a normal path and
/// started version B, incompatible with the master at version A.
///
/// The fix on Linux: `/proc/self/exe` is a magic symlink that always
/// resolves to the **original** inode the process was started from,
/// regardless of whether the on-disk file was unlinked or replaced.
/// Opening it with `O_PATH` returns an fd that pins the inode for the
/// lifetime of the fd; passing `/proc/self/fd/<n>` to `execve(2)` causes
/// the kernel to resolve the magic symlink to the original inode, not
/// whatever is currently at the path string. Workers spawned via this
/// helper therefore always match the running master's version.
///
/// The master hot-upgrade path deliberately skips this helper because the
/// operator's whole point is to switch to a different version. There the
/// path-based `Command::new(executable_path)` is correct.
///
/// On successful exec the kernel closes the fd via `O_CLOEXEC`. On failed
/// exec the forked child logs the error and leaves through `_exit(1)`
/// (`fork_main_into_worker`), so the fd cannot accumulate across spawn
/// attempts — the helper is called inside the child immediately before
/// `execve(2)`, never in the long-running master.
///
/// On every other platform we fall back to the historical path-string
/// approach. The race window is identical to before; the
/// migration target is Linux operators who hit #515 in production.
///
/// [#515]: https://github.com/sozu-proxy/sozu/issues/515
/// [`crates/bin/src/worker.rs`]: ../worker/index.html
/// [`crates/bin/src/upgrade.rs`]: ../upgrade/index.html
#[cfg(target_os = "linux")]
pub fn get_executable_exec_path() -> Result<String, UtilError> {
    use std::os::fd::IntoRawFd;
    let owned_fd = nix::fcntl::open(
        "/proc/self/exe",
        nix::fcntl::OFlag::O_PATH | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .map_err(|errno| {
        UtilError::Read(
            "/proc/self/exe".to_string(),
            IoError::from_raw_os_error(errno as i32),
        )
    })?;
    // Convert OwnedFd → RawFd. The fd is intentionally not dropped: it
    // must remain open until exec(2) consumes it. O_CLOEXEC closes it
    // automatically on successful exec; on failed exec the forked child
    // leaves through `_exit(1)`, so no leak persists on the long-running
    // master.
    let raw_fd = owned_fd.into_raw_fd();
    Ok(format!("/proc/self/fd/{raw_fd}"))
}

#[cfg(not(target_os = "linux"))]
pub fn get_executable_exec_path() -> Result<String, UtilError> {
    // Other platforms keep the path-string approach. /proc/self/exe is
    // not portable; the existing race window is unchanged on these
    // platforms (out of scope for #515 / v2.0.0).
    // SAFETY: see `get_executable_path` — the path is the running
    // executable's filesystem location.
    unsafe { get_executable_path() }
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
/// # Safety
///
/// Nothing in it is unsafe. It is marked so because it is on Linux.
pub unsafe fn get_executable_path() -> Result<String, UtilError> {
    current_executable_path()
}

/// The path of the running executable, as the standard library finds it. For the
/// systems that have no `get_executable_path` of their own, and for its test.
#[cfg(any(test, not(any(target_os = "linux", target_os = "freebsd"))))]
fn current_executable_path() -> Result<String, UtilError> {
    utf8_path(std::env::current_exe().map_err(UtilError::CurrentExe)?)
}

/// `path` as text, since it is an argument of the processes that Sōzu starts.
#[cfg(any(test, not(target_os = "linux")))]
fn utf8_path(path: PathBuf) -> Result<String, UtilError> {
    path.clone()
        .into_os_string()
        .into_string()
        .map_err(|string_err| UtilError::OsString(path, string_err))
}

/// The CPU each worker is pinned to when `handle_process_affinity` is on.
///
/// `workers` are `(worker id, pid)` pairs. They take the `allowed` CPUs in
/// the order of their ids, one each, and start over from the first CPU when
/// there are more workers than CPUs. `allowed` is the set the main process
/// may run on ([`allowed_cpus`]), never `0..nproc`: under a cpuset or
/// `taskset` the CPUs a process may use need not start at zero nor be
/// contiguous, and `sched_setaffinity(2)` refuses a CPU outside the set.
///
/// The main process is not pinned. It forks every worker, which starts with
/// its mask, and a main started by `sozu upgrade` inherits the old one's: a
/// pinned main would leave a new worker on its single CPU until pinned, and
/// leave a new main with one CPU to share out.
pub fn worker_affinity_plan(
    workers: &[(command::server::WorkerId, libc::pid_t)],
    allowed: &[usize],
) -> Vec<(libc::pid_t, usize)> {
    if allowed.is_empty() {
        return Vec::new();
    }
    let mut workers = workers.to_vec();
    workers.sort_unstable_by_key(|(id, _)| *id);
    let plan: Vec<(libc::pid_t, usize)> = workers
        .iter()
        .zip(allowed.iter().cycle())
        .map(|((_, pid), cpu)| (*pid, *cpu))
        .collect();
    debug_assert_eq!(plan.len(), workers.len(), "every worker gets a CPU");
    debug_assert!(
        plan.iter().all(|(_, cpu)| allowed.contains(cpu)),
        "no worker is given a CPU outside the allowed set"
    );
    plan
}

/// The CPUs this process may run on, as `sched_getaffinity(2)` reports them,
/// in ascending order.
#[cfg(target_os = "linux")]
pub fn allowed_cpus() -> Result<Vec<usize>, IoError> {
    // SAFETY: `cpu_set_t` is a C POD whose all-zero pattern is the empty set.
    let mut cpu_set: cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: the kernel writes at most `size_of::<cpu_set_t>()` bytes into
    // `cpu_set`, which is that large; pid 0 names the calling thread.
    let result =
        unsafe { libc::sched_getaffinity(0, std::mem::size_of::<cpu_set_t>(), &mut cpu_set) };
    if result != 0 {
        return Err(IoError::last_os_error());
    }
    let cpus: Vec<usize> = (0..libc::CPU_SETSIZE as usize)
        // SAFETY: `cpu` is below `CPU_SETSIZE`, the number of bits of `cpu_set`.
        .filter(|cpu| unsafe { libc::CPU_ISSET(*cpu, &cpu_set) })
        .collect();
    debug_assert!(!cpus.is_empty(), "a running thread has a CPU to run on");
    Ok(cpus)
}

/// Pin the process `pid` to the CPU `cpu`.
#[cfg(target_os = "linux")]
pub fn set_process_affinity(pid: pid_t, cpu: usize) -> Result<(), IoError> {
    debug_assert!(pid > 0, "only a real process is pinned");
    debug_assert!(
        cpu < libc::CPU_SETSIZE as usize,
        "CPU_SET writes no bit past the set"
    );
    // SAFETY: `cpu_set_t` is a C POD whose all-zero pattern is the empty set,
    // and `CPU_SET` sets one bit of it, `cpu` being below `CPU_SETSIZE`.
    let mut cpu_set: cpu_set_t = unsafe { std::mem::zeroed() };
    unsafe { libc::CPU_SET(cpu, &mut cpu_set) };
    // SAFETY: the kernel reads exactly `size_of::<cpu_set_t>()` bytes of
    // `cpu_set` and validates both the pid and the mask.
    let result =
        unsafe { libc::sched_setaffinity(pid, std::mem::size_of::<cpu_set_t>(), &cpu_set) };
    if result != 0 {
        return Err(IoError::last_os_error());
    }
    Ok(())
}

/// Kernel clocksources that can set a `vdso_clock_mode` other than
/// `VDSO_CLOCKMODE_NONE`, so that the vDSO reads them in user space: `tsc`
/// (x86), `kvm-clock` and `xen` (KVM and Xen guests, when the host reports a
/// stable TSC), `hyperv_clocksource_tsc_page` (Hyper-V guests),
/// `arch_sys_counter` (arm64) and `riscv_clocksource` (RISC-V). Any other
/// source, `hpet`, `acpi_pm` or `jiffies` among them, turns every
/// `clock_gettime` behind `Instant::now()` into a real syscall. The name is a
/// heuristic: a listed source can still lose its vDSO mode at runtime.
const FAST_CLOCKSOURCES: &[&str] = &[
    "tsc",
    "kvm-clock",
    "xen",
    "hyperv_clocksource_tsc_page",
    "arch_sys_counter",
    "riscv_clocksource",
];

const CURRENT_CLOCKSOURCE: &str =
    "/sys/devices/system/clocksource/clocksource0/current_clocksource";

/// Warning to log when `clocksource`, the content of the sysfs
/// `current_clocksource` file, makes `clock_gettime` a syscall.
/// An empty value is not a verdict and yields no warning.
pub fn slow_clocksource_warning(clocksource: &str) -> Option<String> {
    let clocksource = clocksource.trim();
    if clocksource.is_empty() || FAST_CLOCKSOURCES.contains(&clocksource) {
        return None;
    }
    Some(format!(
        "the kernel clocksource is '{clocksource}', which the vDSO cannot read: every \
         Instant::now() Sōzu takes for timeouts and metrics becomes a clock_gettime syscall, \
         which can dominate CPU time under load (see issue #500). Compare \
         {CURRENT_CLOCKSOURCE} with its sibling available_clocksource and, if one of {} is \
         listed, switch to it (echo <source> > {CURRENT_CLOCKSOURCE}, or the clocksource= \
         kernel parameter)",
        FAST_CLOCKSOURCES.join(", ")
    ))
}

/// Log a warning once, at main-process startup, when the kernel clocksource
/// is slow to read. An unreadable sysfs file is skipped silently.
#[cfg(target_os = "linux")]
pub fn warn_on_slow_clocksource() {
    match std::fs::read_to_string(CURRENT_CLOCKSOURCE) {
        Ok(clocksource) => match slow_clocksource_warning(&clocksource) {
            Some(warning) => warn!("{}", warning),
            None => debug!("kernel clocksource: {}", clocksource.trim()),
        },
        Err(e) => debug!("could not read {}: {}", CURRENT_CLOCKSOURCE, e),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn warn_on_slow_clocksource() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// `handle_process_affinity` shares the CPUs the main process may use
    /// among the workers, in the order of their ids, one each, starting over
    /// when there are more workers than CPUs.
    #[test]
    fn worker_affinity_plan_shares_the_allowed_cpus_in_worker_id_order() {
        // Fewer workers than CPUs, listed out of id order: the order of the
        // ids decides, not the order of the map they come from.
        assert_eq!(
            worker_affinity_plan(&[(2, 102), (0, 100), (1, 101)], &[0, 1, 2, 3]),
            vec![(100, 0), (101, 1), (102, 2)]
        );
        // More workers than CPUs: the plan starts over from the first CPU.
        assert_eq!(
            worker_affinity_plan(&[(0, 100), (1, 101), (2, 102)], &[0, 1]),
            vec![(100, 0), (101, 1), (102, 0)]
        );
        // A cpuset that neither starts at zero nor is contiguous: only its
        // CPUs are handed out.
        assert_eq!(
            worker_affinity_plan(&[(4, 104), (7, 107), (9, 109), (12, 112)], &[2, 5, 7]),
            vec![(104, 2), (107, 5), (109, 7), (112, 2)]
        );
        // Nothing to share, or no one to share it with.
        assert_eq!(worker_affinity_plan(&[(0, 100)], &[]), vec![]);
        assert_eq!(worker_affinity_plan(&[], &[0, 1]), vec![]);
    }

    /// `allowed_cpus` reads the mask of the calling thread, which holds the
    /// CPU it runs on.
    #[cfg(target_os = "linux")]
    #[test]
    fn allowed_cpus_holds_the_cpu_this_thread_runs_on() {
        let allowed = allowed_cpus().expect("sched_getaffinity");
        // SAFETY: `sched_getcpu` takes no argument and returns a CPU number
        // or -1.
        let current = unsafe { libc::sched_getcpu() };
        assert!(current >= 0, "sched_getcpu");
        assert!(
            allowed.contains(&(current as usize)),
            "this thread runs on CPU {current}, outside {allowed:?}"
        );
        assert!(
            allowed.is_sorted(),
            "the CPUs are listed in ascending order"
        );
    }

    /// `set_process_affinity` pins another process to one CPU, and says so
    /// when the kernel refuses.
    #[cfg(target_os = "linux")]
    #[test]
    fn set_process_affinity_pins_a_child_to_one_cpu() {
        let allowed = allowed_cpus().expect("sched_getaffinity");
        let cpu = *allowed.last().expect("at least one CPU");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as pid_t;

        let pinned = set_process_affinity(pid, cpu);
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"));
        let _ = child.kill();
        let _ = child.wait();

        pinned.expect("sched_setaffinity");
        let status = status.expect("read the child's status");
        let line = status
            .lines()
            .find(|line| line.starts_with("Cpus_allowed_list:"))
            .expect("Cpus_allowed_list");
        assert_eq!(
            line.split_whitespace().nth(1),
            Some(cpu.to_string().as_str())
        );

        // A process that does not exist is refused, not ignored.
        assert!(
            set_process_affinity(pid_t::MAX, cpu).is_err(),
            "no such pid"
        );
    }

    /// The path a system without `/proc/self/exe` gives: that of this very test.
    #[test]
    fn the_executable_path_names_the_running_binary() {
        // SAFETY: it is marked unsafe for its other implementations only.
        let on_this_system = unsafe { get_executable_path() }.expect("a path");
        let elsewhere = current_executable_path().expect("a path");
        for path in [on_this_system, elsewhere] {
            assert!(
                std::fs::metadata(&path).is_ok_and(|meta| meta.is_file()),
                "{path} is not a file"
            );
            assert_eq!(
                std::path::Path::new(&path),
                std::env::current_exe().expect("this test")
            );
        }
    }

    /// Closes [#515]: `get_executable_exec_path` returns a path string that
    /// resolves to the running binary even when the on-disk file at
    /// `/proc/self/exe`'s symlink target has been replaced.
    ///
    /// This unit test asserts the shape of the returned path and that the
    /// underlying fd is valid (resolvable via the kernel's `/proc/self/fd`).
    /// The race-free property under binary replacement follows from the
    /// kernel-tested magic-symlink semantics of `/proc/self/exe`; this
    /// unit test asserts the helper's shape only.
    ///
    /// [#515]: https://github.com/sozu-proxy/sozu/issues/515
    #[cfg(target_os = "linux")]
    #[test]
    fn get_executable_exec_path_returns_proc_self_fd_on_linux() {
        let path = get_executable_exec_path().expect("open /proc/self/exe O_PATH");
        assert!(
            path.starts_with("/proc/self/fd/"),
            "expected /proc/self/fd/<n>, got {path}"
        );
        // The fd is intentionally leaked for exec, so the path resolves
        // for the rest of the test process. Verify it points at a regular
        // file via `std::fs::metadata` which follows the magic symlink to
        // the original inode.
        let meta =
            std::fs::metadata(&path).unwrap_or_else(|e| panic!("metadata({path}) failed: {e}"));
        assert!(
            meta.is_file(),
            "/proc/self/fd/<n> did not resolve to a regular file"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn get_executable_exec_path_distinct_calls_yield_distinct_fds() {
        // Each call opens a fresh fd; the path returned is unique per call.
        // This is intentional: callers leak the fd until exec or process
        // exit, so we don't multiplex one fd across multiple call sites.
        let p1 = get_executable_exec_path().expect("first call");
        let p2 = get_executable_exec_path().expect("second call");
        assert_ne!(
            p1, p2,
            "expected distinct fd paths from two opens, got {p1} and {p2}"
        );
    }

    #[test]
    fn slow_clocksource_warning_accepts_vdso_capable_sources() {
        for source in FAST_CLOCKSOURCES {
            assert_eq!(slow_clocksource_warning(source), None, "{source}");
        }
        for source in [
            "tsc",
            "kvm-clock",
            "arch_sys_counter",
            "hyperv_clocksource_tsc_page",
        ] {
            assert!(FAST_CLOCKSOURCES.contains(&source), "{source}");
            assert_eq!(slow_clocksource_warning(source), None, "{source}");
        }
    }

    #[test]
    fn slow_clocksource_warning_flags_syscall_only_sources() {
        for source in ["hpet", "acpi_pm", "jiffies"] {
            let warning = slow_clocksource_warning(source).expect(source);
            assert!(warning.contains(&format!("'{source}'")), "{warning}");
            assert!(warning.contains("current_clocksource"), "{warning}");
        }
    }

    #[test]
    fn slow_clocksource_warning_trims_the_sysfs_newline() {
        assert_eq!(slow_clocksource_warning("tsc\n"), None);
        assert_eq!(slow_clocksource_warning("  kvm-clock \n"), None);
        let warning = slow_clocksource_warning("hpet\n").expect("hpet is slow");
        assert!(warning.contains("'hpet'"), "{warning}");
        assert!(!warning.contains("hpet\n"), "{warning}");
        assert_eq!(slow_clocksource_warning(" \n"), None);
    }

    fn pid_file_config(path: &std::path::Path) -> Config {
        Config {
            pid_file_path: Some(path.to_str().expect("utf-8 temp path").to_owned()),
            ..Default::default()
        }
    }

    /// The path of the build serves a configuration without `pid_file_path`.
    #[test]
    fn the_configured_pid_file_wins_over_the_one_of_the_build() {
        let (configured, built_in) = (Some("/run/a.pid"), Some("/run/b.pid"));
        assert_eq!(choose_pid_file(configured, built_in), configured);
        assert_eq!(choose_pid_file(configured, None), configured);
        assert_eq!(choose_pid_file(None, built_in), built_in);
        assert_eq!(choose_pid_file(None, Some("")), None);
        assert_eq!(choose_pid_file(None, None), None);
    }

    /// A rolled-back main upgrade must not leave an empty pid file behind:
    /// checking a missing pid file creates nothing, and only the post-COMMIT
    /// publish writes it.
    #[test]
    fn open_pid_file_defers_creating_a_missing_file_until_publish() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("sozu.pid");

        let (published_path, file) = open_pid_file(&pid_file_config(&path))
            .expect("a writable parent directory is accepted")
            .expect("a configured pid file is returned");
        assert!(file.is_none());
        assert!(
            !path.exists(),
            "the pre-COMMIT check must not create the file"
        );

        publish_pid_file(&published_path, file).expect("publish creates the file");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read pid file"),
            std::process::id().to_string()
        );
    }

    #[test]
    fn open_pid_file_keeps_an_existing_file_until_publish() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("sozu.pid");
        std::fs::write(&path, "123456789").expect("seed pid file");

        let (published_path, file) = open_pid_file(&pid_file_config(&path))
            .expect("an existing writable file is accepted")
            .expect("a configured pid file is returned");
        assert!(file.is_some());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "123456789");

        publish_pid_file(&published_path, file).expect("publish rewrites the file");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            std::process::id().to_string()
        );
    }

    #[test]
    fn open_pid_file_rejects_a_missing_parent_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("missing").join("sozu.pid");

        assert!(matches!(
            open_pid_file(&pid_file_config(&path)),
            Err(UtilError::CreatePidFile(_, _))
        ));
        assert!(!path.exists());
    }

    /// `O_CREAT` follows a dangling symlink and creates its target, so the
    /// directory that must accept the new file is the target's parent, not
    /// the link's. A link into a missing directory passes a check of the
    /// link's parent but fails the post-COMMIT publish with `ENOENT`.
    #[test]
    fn open_pid_file_rejects_a_dangling_symlink_into_a_missing_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("sozu.pid");
        let target = temp.path().join("missing").join("sozu.pid");
        std::os::unix::fs::symlink(&target, &path).expect("symlink");

        assert!(matches!(
            open_pid_file(&pid_file_config(&path)),
            Err(UtilError::CreatePidFile(_, _))
        ));
        assert!(!temp.path().join("missing").exists());
    }

    /// A dangling symlink whose target directory exists stays publishable:
    /// the check creates nothing, and the publish creates the target.
    #[test]
    fn open_pid_file_follows_a_dangling_relative_symlink_to_its_target() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(temp.path().join("run")).expect("target directory");
        let path = temp.path().join("sozu.pid");
        std::os::unix::fs::symlink("run/sozu.pid", &path).expect("symlink");

        let (published_path, file) = open_pid_file(&pid_file_config(&path))
            .expect("the symlink target's parent is writable")
            .expect("a configured pid file is returned");
        assert!(file.is_none());
        assert!(!temp.path().join("run").join("sozu.pid").exists());

        publish_pid_file(&published_path, file).expect("publish creates the target");
        assert_eq!(
            std::fs::read_to_string(temp.path().join("run").join("sozu.pid"))
                .expect("read pid file"),
            std::process::id().to_string()
        );
    }

    /// What a hardened (or not) forked child reports about itself.
    #[cfg(target_os = "linux")]
    #[derive(Debug)]
    struct ChildHardening {
        core_soft: u64,
        core_hard: u64,
        dumpable: i32,
    }

    /// An owned forked child, killed and reaped on every exit from a test.
    #[cfg(target_os = "linux")]
    struct ForkedChild {
        pid: libc::pid_t,
        reported: std::fs::File,
        /// The child exits when this write end closes or is dropped.
        release: Option<std::fs::File>,
    }

    #[cfg(target_os = "linux")]
    impl Drop for ForkedChild {
        fn drop(&mut self) {
            drop(self.release.take());
            // SAFETY: `pid` is a child this fixture forked and has not yet
            // reaped; `kill` and `waitpid` take no pointer but a status slot.
            unsafe {
                libc::kill(self.pid, libc::SIGKILL);
                let mut status = 0;
                libc::waitpid(self.pid, &mut status, 0);
            }
        }
    }

    /// Fork a child that optionally runs `harden_process`, reports its core
    /// limits and dumpable flag on a pipe, then blocks until the parent closes
    /// the release pipe. The parent process is never hardened.
    ///
    /// The child only makes async-signal-safe calls after the fork (the
    /// helper under test, `getrlimit`, `prctl`, `read`, `write`, `_exit`).
    #[cfg(target_os = "linux")]
    fn fork_child(harden: bool) -> (ForkedChild, ChildHardening) {
        use std::{io::Read, os::fd::FromRawFd};

        let mut report = [0 as libc::c_int; 2];
        let mut release = [0 as libc::c_int; 2];
        // SAFETY: both arrays hold the two descriptors `pipe` writes.
        unsafe {
            assert_eq!(libc::pipe(report.as_mut_ptr()), 0);
            assert_eq!(libc::pipe(release.as_mut_ptr()), 0);
        }
        // SAFETY: the child below calls only async-signal-safe functions and
        // leaves through `_exit`, never returning into the test harness.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            // SAFETY: see above; descriptors belong to this child's copy.
            unsafe {
                libc::close(report[0]);
                libc::close(release[1]);
                if harden && harden_process().is_err() {
                    libc::_exit(2);
                }
                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                libc::getrlimit(libc::RLIMIT_CORE, &mut limit);
                let dumpable = libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0);
                let mut message = [0u8; 20];
                message[..8].copy_from_slice(&limit.rlim_cur.to_le_bytes());
                message[8..16].copy_from_slice(&limit.rlim_max.to_le_bytes());
                message[16..].copy_from_slice(&dumpable.to_le_bytes());
                libc::write(report[1], message.as_ptr().cast(), message.len());
                let mut byte = 0u8;
                libc::read(release[0], (&mut byte as *mut u8).cast(), 1);
                libc::_exit(0);
            }
        }
        // SAFETY: the parent owns these descriptors and wraps each once.
        let (mut reported, release) = unsafe {
            libc::close(report[1]);
            libc::close(release[0]);
            (
                std::fs::File::from_raw_fd(report[0]),
                std::fs::File::from_raw_fd(release[1]),
            )
        };
        let mut child = ForkedChild {
            pid,
            reported: reported.try_clone().expect("clone the report pipe"),
            release: Some(release),
        };
        let mut message = [0u8; 20];
        // Blocks on the pipe: the child reports once it is (or is not) hardened.
        reported
            .read_exact(&mut message)
            .expect("the forked child reports its hardening");
        child.reported = reported;
        let report = ChildHardening {
            core_soft: u64::from_le_bytes(message[..8].try_into().unwrap()),
            core_hard: u64::from_le_bytes(message[8..16].try_into().unwrap()),
            dumpable: i32::from_le_bytes(message[16..].try_into().unwrap()),
        };
        (child, report)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_hardened_child_has_no_core_dump_and_is_not_dumpable() {
        let (child, report) = fork_child(true);
        assert_eq!(
            (report.core_soft, report.core_hard, report.dumpable),
            (0, 0, 0),
            "{report:?}"
        );
        drop(child);
    }

    /// The same-user view of a non-dumpable process: its `exe` link is not
    /// readable by its parent. The un-hardened control proves the denial comes
    /// from the hardening, not from the environment.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_hardened_child_hides_its_exe_link_from_its_parent() {
        let (control, control_report) = fork_child(false);
        assert_eq!(control_report.dumpable, 1, "{control_report:?}");
        read_link(format!("/proc/{}/exe", control.pid))
            .expect("an un-hardened same-user child exposes /proc/<pid>/exe");
        drop(control);

        let (hardened, _) = fork_child(true);
        let denied = read_link(format!("/proc/{}/exe", hardened.pid))
            .expect_err("a hardened child must hide /proc/<pid>/exe");
        assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
        drop(hardened);
    }

    /// The parent test process stays as it was: nothing above hardened it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_test_process_itself_is_never_hardened() {
        // SAFETY: `PR_GET_DUMPABLE` reads a flag and takes no pointer.
        let dumpable = unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) };
        assert_eq!(dumpable, 1);
    }
}
