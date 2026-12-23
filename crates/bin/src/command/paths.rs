//! Which paths a command-socket client may make the main process open.
//!
//! `SaveState`, `LoadState` and `ReloadConfiguration` carry a path, and it is
//! the main process that opens it, with its own credentials: root in the
//! default deployment. A client the socket mode admits (`command_socket_mode`
//! `0660` or wider) but that is neither root nor the user Sōzu runs as would
//! otherwise borrow those credentials: `SaveState` created or truncated any
//! file on the host with content the client partly controls, which is a write
//! to `/etc/ld.so.preload` away from root, and the other two read any file.
//!
//! [`confine`] is the one place that decides. A peer that already holds the
//! filesystem rights of the main process names any path, as before. Any other
//! peer names only what the main process would open anyway, or what the peer
//! could have read by itself:
//!
//! | verb                  | path a peer without those rights may name            |
//! |-----------------------|------------------------------------------------------|
//! | `SaveState`           | the `saved_state` file of the configuration          |
//! | `LoadState`           | that file, or a regular file the peer owns           |
//! | `ReloadConfiguration` | none, or the configuration file in use               |
//!
//! A reloaded configuration names further files (certificates, keys, answer
//! templates, header values) that the main process then reads, so no rule on
//! the configuration file alone could make a foreign one safe. A state file
//! only holds requests its owner could have sent over the socket one by one,
//! which is why `LoadState` may take a file the peer owns: it is also how
//! `sozu-client` batches requests.

use std::{
    fmt,
    fs::File,
    path::{Path, PathBuf},
};

use sozu_command_lib::{config::Config, proto::command::request::RequestType};

/// The verbs whose payload is a path the main process opens itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PathVerb {
    SaveState,
    LoadState,
    ReloadConfiguration,
}

impl fmt::Display for PathVerb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PathVerb::SaveState => "state save",
            PathVerb::LoadState => "state load",
            PathVerb::ReloadConfiguration => "configuration reload",
        })
    }
}

/// Who sent the request, and whose rights the main process would lend it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Peer {
    /// `SO_PEERCRED` user of the client, `None` when it could not be read.
    pub(crate) uid: Option<u32>,
    /// Effective user of the main process.
    pub(crate) main_euid: u32,
    /// Permission bits of the command socket, read for a peer without
    /// credentials only. `None` when they could not be read either.
    pub(crate) socket_mode: Option<u32>,
}

impl Peer {
    /// The peer of a session accepted on the command socket at `socket_path`.
    ///
    /// The mode comes from the socket itself rather than from
    /// `command_socket_mode`: that key is applied once, at `bind(2)`, so the
    /// socket may have been given another mode since, by hand or by a
    /// reloaded configuration that no longer describes it.
    pub(crate) fn of(actor_uid: Option<u32>, socket_path: &str) -> Self {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};

        let socket_mode = match actor_uid {
            Some(_) => None,
            None => std::fs::metadata(socket_path)
                .ok()
                .filter(|metadata| metadata.file_type().is_socket())
                .map(|metadata| metadata.permissions().mode()),
        };
        Peer {
            uid: actor_uid,
            main_euid: nix::unistd::geteuid().as_raw(),
            socket_mode,
        }
    }

    /// Whether the peer already holds the filesystem rights the main process
    /// would use: it is root, or the very user Sōzu runs as.
    ///
    /// A peer without credentials (a platform with no `SO_PEERCRED`, or a
    /// failed `getsockopt`) is judged by the only gate that admitted it: a
    /// socket nobody but its owner can connect to was reached by that owner
    /// or by root. Once the mode admits a group or everyone, or cannot be
    /// read, an unknown peer is anyone.
    pub(crate) fn holds_main_rights(&self) -> bool {
        match self.uid {
            Some(uid) => uid == 0 || uid == self.main_euid,
            None => self.socket_mode.is_some_and(|mode| mode & 0o077 == 0),
        }
    }
}

/// A request the main process may run, and what it opened to decide so.
#[derive(Debug)]
pub(crate) struct Confined {
    /// The request, its path replaced by the one the main process will open.
    pub(crate) request: RequestType,
    /// For a `LoadState` of a file the peer owns: that file, already open.
    /// The path is not walked a second time, so what was checked is what is
    /// read.
    pub(crate) opened: Option<File>,
}

/// Why a path was refused. Its text is sent to the client: it says the same
/// thing whether or not the refused path exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PathRefusal {
    pub(crate) verb: PathVerb,
    /// The path as the client spelt it.
    pub(crate) path: String,
    peer_uid: Option<u32>,
    main_euid: u32,
    allowed: String,
}

impl fmt::Display for PathRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let peer = match self.peer_uid {
            Some(uid) => format!("UID {uid}"),
            None => "a peer without credentials".to_owned(),
        };
        write!(
            f,
            "{} refused for '{}': {peer} is neither root nor the user Sōzu runs as (UID {}), \
             so it may name {} and nothing else",
            self.verb, self.path, self.main_euid, self.allowed
        )
    }
}

impl std::error::Error for PathRefusal {}

/// Decide what `request` may make the main process open on behalf of `peer`.
///
/// A request without a path, and any request of a peer that holds the rights
/// of the main process, comes back unchanged. Otherwise the path is either
/// replaced by the configured one it names, opened under the rule of the
/// module documentation, or refused.
pub(crate) fn confine(
    config: &Config,
    peer: Peer,
    request: RequestType,
) -> Result<Confined, PathRefusal> {
    let confined = !peer.holds_main_rights();
    let (verb, path) = match request {
        RequestType::SaveState(path) if confined => (PathVerb::SaveState, path),
        RequestType::LoadState(path) if confined => (PathVerb::LoadState, path),
        // An empty path asks for the configuration already in use.
        RequestType::ReloadConfiguration(path) if confined && !path.is_empty() => {
            (PathVerb::ReloadConfiguration, path)
        }
        request => {
            return Ok(Confined {
                request,
                opened: None,
            });
        }
    };
    let saved_state = config.saved_state.as_deref();
    let refusal = |allowed: String| PathRefusal {
        verb,
        path: path.to_owned(),
        peer_uid: peer.uid,
        main_euid: peer.main_euid,
        allowed,
    };
    let state_file = || match saved_state {
        Some(configured) => format!("the `saved_state` file of the configuration ('{configured}')"),
        None => "the `saved_state` file of the configuration (none is set)".to_owned(),
    };

    match verb {
        PathVerb::SaveState => match saved_state {
            Some(configured) if names_same_file(&path, configured) => Ok(Confined {
                request: RequestType::SaveState(configured.to_owned()),
                opened: None,
            }),
            _ => Err(refusal(state_file())),
        },
        PathVerb::LoadState => {
            if let Some(configured) = saved_state
                && names_same_file(&path, configured)
            {
                return Ok(Confined {
                    request: RequestType::LoadState(configured.to_owned()),
                    opened: None,
                });
            }
            match peer
                .uid
                .and_then(|uid| open_owned_by(Path::new(&path), uid))
            {
                Some(file) => Ok(Confined {
                    request: RequestType::LoadState(path),
                    opened: Some(file),
                }),
                None => Err(refusal(format!(
                    "{} or a regular file it owns",
                    state_file()
                ))),
            }
        }
        PathVerb::ReloadConfiguration => {
            if names_same_file(&path, &config.config_path) {
                Ok(Confined {
                    request: RequestType::ReloadConfiguration(config.config_path.to_owned()),
                    opened: None,
                })
            } else {
                Err(refusal(format!(
                    "the configuration file in use ('{}')",
                    config.config_path
                )))
            }
        }
    }
}

/// `path` with its symbolic links resolved. A file that does not exist yet
/// resolves through its directory, so a destination can be named before it is
/// first written.
fn resolved(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = path.canonicalize() {
        return Some(canonical);
    }
    let name = path.file_name()?;
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    Some(directory.canonicalize().ok()?.join(name))
}

/// Whether the client's `requested` path is the `configured` one. The caller
/// then opens `configured`, never `requested`: a symbolic link the client owns
/// may point elsewhere by the time it is opened.
fn names_same_file(requested: &str, configured: &str) -> bool {
    if requested.is_empty() || configured.is_empty() {
        return false;
    }
    match (
        resolved(Path::new(requested)),
        resolved(Path::new(configured)),
    ) {
        (Some(requested), Some(configured)) => requested == configured,
        _ => false,
    }
}

/// Open `path` for reading if it is a regular file that `uid` owns.
///
/// `O_PATH` reaches the inode without opening it: nothing is read, no FIFO
/// blocks the main process and no device driver runs before the inode is known
/// to be a regular file of that user. The file is then opened through that
/// descriptor, so the path is walked once and cannot be swapped between the
/// check and the read. Every failure looks the same to the caller, which must
/// not tell a client whether a path it may not read exists.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_owned_by(path: &Path, uid: u32) -> Option<File> {
    use std::os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    };

    let handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = handle.metadata().ok()?;
    if !metadata.file_type().is_file() || metadata.uid() != uid {
        return None;
    }
    let file = File::open(format!("/proc/self/fd/{}", handle.as_raw_fd())).ok()?;
    // POSTCONDITION: the descriptor that will be read is the inode that was
    // checked. `/proc/self/fd/N` of an `O_PATH` descriptor reopens that inode
    // and nothing else; a different one would mean the check was bypassed.
    debug_assert!(
        file.metadata()
            .is_ok_and(|opened| opened.dev() == metadata.dev() && opened.ino() == metadata.ino()),
        "the reopened state file is not the inode whose owner was checked"
    );
    Some(file)
}

/// Without `O_PATH` there is no way to check the owner of a file before its
/// `open` runs, and these platforms report no peer credentials either: a peer
/// without the rights of the main process names the configured files only.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn open_owned_by(_path: &Path, _uid: u32) -> Option<File> {
    None
}

#[cfg(test)]
mod tests {
    use std::{io::Read, os::unix::fs::MetadataExt};

    use super::*;

    /// A user that is neither root nor the one running the tests.
    fn stranger() -> u32 {
        let own = nix::unistd::geteuid().as_raw();
        if own == 30_033 { 30_034 } else { 30_033 }
    }

    fn peer(uid: Option<u32>, socket_mode: u32) -> Peer {
        Peer {
            uid,
            main_euid: nix::unistd::geteuid().as_raw(),
            socket_mode: Some(socket_mode),
        }
    }

    fn config(directory: &Path, saved_state: bool) -> Config {
        let config_path = directory.join("config.toml");
        std::fs::write(&config_path, "").expect("write the configuration file");
        let saved_state = saved_state.then(|| {
            let path = directory.join("state.json");
            std::fs::write(&path, "").expect("write the state file");
            path.to_str().expect("a UTF-8 temp path").to_owned()
        });
        Config {
            config_path: config_path.to_str().expect("a UTF-8 temp path").to_owned(),
            saved_state,
            ..Config::default()
        }
    }

    fn path_of(request: &RequestType) -> &str {
        match request {
            RequestType::SaveState(path)
            | RequestType::LoadState(path)
            | RequestType::ReloadConfiguration(path) => path,
            other => panic!("not a path verb: {other:?}"),
        }
    }

    #[test]
    fn root_and_the_user_of_the_main_process_hold_its_rights() {
        let own = nix::unistd::geteuid().as_raw();
        for mode in [0o600, 0o660, 0o666] {
            assert!(peer(Some(0), mode).holds_main_rights());
            assert!(peer(Some(own), mode).holds_main_rights());
            assert!(!peer(Some(stranger()), mode).holds_main_rights());
        }
    }

    #[test]
    fn a_peer_without_credentials_is_judged_by_the_socket_mode() {
        for owner_only in [0o600, 0o700, 0o400] {
            assert!(peer(None, owner_only).holds_main_rights());
        }
        for shared in [0o660, 0o606, 0o666, 0o640, 0o604, 0o610, 0o601] {
            assert!(
                !peer(None, shared).holds_main_rights(),
                "mode {shared:o} admits someone else than the owner"
            );
        }
        let unreadable = Peer {
            socket_mode: None,
            ..peer(None, 0o600)
        };
        assert!(
            !unreadable.holds_main_rights(),
            "a mode that could not be read vouches for nobody"
        );
    }

    #[test]
    fn the_mode_is_read_from_the_socket_and_only_for_a_peer_without_credentials() {
        use std::os::unix::{fs::PermissionsExt, net::UnixListener};

        let dir = tempfile::tempdir().expect("a temporary directory");
        let socket = dir.path().join("command.sock");
        let _listener = UnixListener::bind(&socket).expect("bind the socket");
        let path = socket.to_str().expect("a UTF-8 temp path");
        let set_mode = |mode: u32| {
            std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(mode))
                .expect("set the socket mode");
        };

        set_mode(0o600);
        assert!(Peer::of(None, path).holds_main_rights());
        set_mode(0o660);
        assert!(
            !Peer::of(None, path).holds_main_rights(),
            "the socket now admits its group: an unknown peer is anyone in it"
        );
        assert_eq!(Peer::of(Some(stranger()), path).socket_mode, None);

        // Neither a missing socket nor another kind of file vouches for a peer.
        let missing = dir.path().join("missing.sock");
        assert!(!Peer::of(None, missing.to_str().expect("UTF-8")).holds_main_rights());
        let file = dir.path().join("regular");
        std::fs::write(&file, "").expect("a regular file");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))
            .expect("set the file mode");
        assert!(!Peer::of(None, file.to_str().expect("UTF-8")).holds_main_rights());
    }

    #[test]
    fn a_peer_with_the_rights_of_the_main_process_names_any_path() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let config = config(dir.path(), true);
        let own = nix::unistd::geteuid().as_raw();
        for uid in [Some(0), Some(own)] {
            for request in [
                RequestType::SaveState("/elsewhere/state.json".to_owned()),
                RequestType::LoadState("/elsewhere/state.json".to_owned()),
                RequestType::ReloadConfiguration("/elsewhere/config.toml".to_owned()),
            ] {
                let confined = confine(&config, peer(uid, 0o666), request.clone())
                    .expect("a peer that holds the rights of the main process is not confined");
                assert_eq!(confined.request, request, "the path must be left as sent");
                assert!(confined.opened.is_none());
            }
        }
    }

    #[test]
    fn a_stranger_saves_the_state_to_the_configured_file_only() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let config = config(dir.path(), true);
        let configured = config.saved_state.clone().expect("a saved state");
        let stranger = peer(Some(stranger()), 0o666);

        let refused = dir.path().join("elsewhere.json");
        let refusal = confine(
            &config,
            stranger,
            RequestType::SaveState(refused.display().to_string()),
        )
        .expect_err("a stranger must not choose where the main process writes");
        assert_eq!(refusal.verb, PathVerb::SaveState);
        assert!(refusal.to_string().contains(&configured), "{refusal}");
        assert!(!refused.exists(), "deciding must not create the file");

        // The configured file, spelt another way, is the configured file.
        let alias = dir.path().join(".").join("state.json");
        let confined = confine(
            &config,
            stranger,
            RequestType::SaveState(alias.display().to_string()),
        )
        .expect("the configured state file may be named");
        assert_eq!(path_of(&confined.request), configured);
    }

    #[test]
    fn a_link_to_the_configured_file_is_opened_as_the_configured_file() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let config = config(dir.path(), true);
        let configured = config.saved_state.clone().expect("a saved state");
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&configured, &link).expect("a symbolic link");

        let confined = confine(
            &config,
            peer(Some(stranger()), 0o666),
            RequestType::SaveState(link.display().to_string()),
        )
        .expect("the link names the configured file");
        assert_eq!(
            path_of(&confined.request),
            configured,
            "the main process must open its own path, not the client's link"
        );
    }

    #[test]
    fn without_a_configured_state_file_a_stranger_saves_nowhere() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let config = config(dir.path(), false);
        let refusal = confine(
            &config,
            peer(Some(stranger()), 0o666),
            RequestType::SaveState(dir.path().join("state.json").display().to_string()),
        )
        .expect_err("there is no file a stranger may name");
        assert!(refusal.to_string().contains("none is set"), "{refusal}");
    }

    #[test]
    fn a_stranger_reloads_the_configuration_in_use_only() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let config = config(dir.path(), true);
        let stranger = peer(Some(stranger()), 0o666);

        // No path: the configuration in use, which is not the client's choice.
        let unchanged = RequestType::ReloadConfiguration(String::new());
        let confined = confine(&config, stranger, unchanged.clone()).expect("no path to confine");
        assert_eq!(confined.request, unchanged);

        let confined = confine(
            &config,
            stranger,
            RequestType::ReloadConfiguration(config.config_path.clone()),
        )
        .expect("the configuration file in use may be named");
        assert_eq!(path_of(&confined.request), config.config_path);

        let other = dir.path().join("other.toml");
        std::fs::write(&other, "").expect("write another configuration");
        let refusal = confine(
            &config,
            stranger,
            RequestType::ReloadConfiguration(other.display().to_string()),
        )
        .expect_err("a stranger must not choose the configuration the main process reads");
        assert_eq!(refusal.verb, PathVerb::ReloadConfiguration);
    }

    /// Make `path` the file of a user that is not root, and return that user:
    /// the one running the tests, or [`stranger`] when the tests run as root.
    fn give_to_an_ordinary_user(path: &Path) -> u32 {
        let own = nix::unistd::geteuid();
        if !own.is_root() {
            return own.as_raw();
        }
        let owner = stranger();
        nix::unistd::chown(path, Some(nix::unistd::Uid::from_raw(owner)), None)
            .expect("root can give a file away");
        owner
    }

    #[test]
    fn a_state_file_is_loaded_for_its_owner_and_for_nobody_else() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let config = config(dir.path(), true);
        let batch = dir.path().join("requests.json");
        std::fs::write(&batch, "batched requests").expect("write the batch");
        let owner = give_to_an_ordinary_user(&batch);
        let request = RequestType::LoadState(batch.display().to_string());

        // The main process is made a third user, so that the rule under test
        // is ownership and not the rights of the main process.
        let peer_of = |uid: u32| Peer {
            uid: Some(uid),
            main_euid: owner.wrapping_add(2),
            socket_mode: None,
        };
        let confined = confine(&config, peer_of(owner), request.clone())
            .expect("the owner loads its own file");
        assert_eq!(confined.request, request);
        let mut content = String::new();
        confined
            .opened
            .expect("the file is handed over already open")
            .read_to_string(&mut content)
            .expect("read the opened batch");
        assert_eq!(content, "batched requests");

        let refusal = confine(&config, peer_of(owner.wrapping_add(1)), request)
            .expect_err("a file of another user must not be read for a stranger");
        assert_eq!(refusal.verb, PathVerb::LoadState);
    }

    #[test]
    fn a_link_does_not_lend_its_owner_the_file_it_points_to() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let target = dir.path().join("target.json");
        std::fs::write(&target, "").expect("write the target");
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&target, &link).expect("a symbolic link");
        let owner = std::fs::metadata(&target).expect("stat the target").uid();

        assert!(
            open_owned_by(&link, owner).is_some(),
            "the owner of the target reads it through a link"
        );
        assert!(
            open_owned_by(&link, stranger()).is_none(),
            "what counts is who owns the file the link reaches"
        );
    }

    #[test]
    fn nothing_but_a_regular_file_is_opened_for_its_owner() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let owner = std::fs::metadata(dir.path())
            .expect("stat the directory")
            .uid();
        assert!(
            open_owned_by(dir.path(), owner).is_none(),
            "a directory is not a state file"
        );

        // Opening a FIFO for reading blocks until a writer shows up: the
        // refusal has to come back without ever opening it.
        let fifo = dir.path().join("fifo");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("a FIFO");
        assert!(
            open_owned_by(&fifo, owner).is_none(),
            "a FIFO is not a state file"
        );

        assert!(open_owned_by(&dir.path().join("missing"), owner).is_none());
    }

    #[test]
    fn a_refusal_reads_the_same_whether_or_not_the_path_exists() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let config = config(dir.path(), true);
        let existing = dir.path().join("config.toml");
        let missing = dir.path().join("missing.json");
        let text = |path: &Path| {
            confine(
                &config,
                peer(Some(stranger()), 0o666),
                RequestType::LoadState(path.display().to_string()),
            )
            .expect_err("neither path may be loaded by a stranger")
            .to_string()
            .replace(&path.display().to_string(), "<path>")
        };
        assert_eq!(text(&existing), text(&missing));
    }

    #[test]
    fn a_peer_without_credentials_on_a_shared_socket_owns_no_file() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let config = config(dir.path(), true);
        let batch = dir.path().join("requests.json");
        std::fs::write(&batch, "").expect("write the batch");
        let request = RequestType::LoadState(batch.display().to_string());

        confine(&config, peer(None, 0o660), request.clone())
            .expect_err("nobody can be shown to own the file");
        confine(&config, peer(None, 0o600), request)
            .expect("an owner-only socket was reached by its owner");
    }
}
