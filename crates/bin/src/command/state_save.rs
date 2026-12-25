//! `automatic_state_save`: write the state to the file of `saved_state` once a
//! client changed it.
//!
//! An order marks the state when it ends, after the revert of a change that no
//! worker accepted ([`Server::mark_state_changed`]). The next turn of the event
//! loop writes the file, and the changes of the following [`SAVE_INTERVAL`] wait
//! for one write: each write copies the whole state and is synced, so one per
//! order would keep the main process busy for as long as a connector sends
//! orders.
//!
//! What the main process loads when it starts is not a reason to write: a record
//! that it refuses then stays in the file until a client changes something.
//!
//! A write replaces the whole file. When the load stopped at a record that this version
//! cannot read, refused one, or had to undo one, the main process copies the file
//! beside it before the first write ([`Server::keep_unloaded_file`]). It does not for
//! the records that lose to those of the configuration file, nor for a setting that
//! this version ignores.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::command::{
    requests::{SaveStateError, new_state_file, sync_directory, write_state_file},
    server::Server,
};

/// How long the changes that follow a write wait for the next one.
const SAVE_INTERVAL: Duration = Duration::from_secs(1);

/// How long after a write that failed the next one is tried.
const RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// What `automatic_state_save` still has to write. An upgrade snapshot carries only
/// `loaded`: a new main process writes the state it takes over.
#[derive(Debug, Default)]
pub(crate) struct StateSave {
    /// A client changed something: the file is to follow the state from now on, also
    /// when the load of the start ends later and undoes some of its records.
    following: bool,
    /// The state changed since the last write that succeeded.
    pending: bool,
    /// No write before this instant.
    not_before: Option<Instant>,
    /// The last write failed, and the log says so already.
    failing: bool,
    /// The file of `saved_state` that may be replaced, because this main process, or the
    /// one before it, loaded all its records or wrote it. A write replaces no other file
    /// before a copy of it is made.
    pub(super) loaded: Option<PathBuf>,
}

impl StateSave {
    // The simulator asks, through `Server::unsettled`. The binary compiles this
    // module as its own, where nobody does.
    #[allow(dead_code)]
    pub(crate) fn is_pending(&self) -> bool {
        self.pending
    }
}

impl Server {
    /// The file `path` was loaded or written. If it is the file of `saved_state`,
    /// remember whether the state `has_it_all`.
    pub(super) fn note_state_file(&mut self, path: &Path, has_it_all: bool) {
        let Some(saved_state) = self.config.saved_state.as_ref().map(PathBuf::from) else {
            return;
        };
        // A client may name the same file in another way.
        let is_same = |real: PathBuf| fs::canonicalize(&saved_state).is_ok_and(|it| it == real);
        if path == saved_state || fs::canonicalize(path).is_ok_and(is_same) {
            self.state_save.loaded = has_it_all.then_some(saved_state);
        }
    }

    /// The orders that change the state ended, or this main process took the state of
    /// another one over: with `automatic_state_save`, the file has to follow. Without
    /// a client that `asked_for_it`, only if it already follows.
    pub(crate) fn mark_state_changed(&mut self, asked_for_it: bool) {
        if self.config.automatic_state_save && self.config.saved_state.is_some() {
            self.state_save.following |= asked_for_it;
            self.state_save.pending |= self.state_save.following;
        }
    }

    /// Write the state if it changed and its time has come. Returns how long the
    /// event loop may wait before it calls this again, `None` when nothing is
    /// left to write.
    pub(crate) fn save_state_when_due(&mut self, now: Instant) -> Option<Duration> {
        if !self.state_save.pending {
            return None;
        }
        let wait = self
            .state_save
            .not_before
            .map_or(Duration::ZERO, |date| date.saturating_duration_since(now));
        if !wait.is_zero() {
            return Some(wait);
        }
        let result = self.save_pending_state();
        // The time of the end of the write: a slow disk must not have the next
        // write follow at once.
        let interval = if result.is_ok() {
            SAVE_INTERVAL
        } else {
            RETRY_INTERVAL
        };
        self.state_save.not_before = Some(self.now() + interval);
        match result {
            Ok(()) if self.state_save.failing => {
                info!("The state is saved again after each change");
                self.state_save.failing = false;
            }
            Ok(()) => {}
            Err(error) if !self.state_save.failing => {
                error!(
                    "automatic_state_save: {}. The changes made since the last save are only in \
                     memory. Trying again every {} seconds",
                    error,
                    RETRY_INTERVAL.as_secs()
                );
                self.state_save.failing = true;
            }
            Err(error) => debug!("automatic_state_save: {}", error),
        }
        self.state_save.pending.then_some(interval)
    }

    /// The main process ends: write what still waits, whatever the date.
    pub(crate) fn save_state_before_exit(&mut self) {
        if !self.state_save.pending {
            return;
        }
        if let Err(error) = self.save_pending_state() {
            error!(
                "automatic_state_save: {}. The changes made since the last save are lost",
                error
            );
        }
    }

    fn save_pending_state(&mut self) -> Result<(), SaveStateError> {
        // A reload can turn the key off while a change waits.
        let path = self.config.saved_state.as_ref().map(PathBuf::from);
        if let Some(path) = path.filter(|_| self.config.automatic_state_save) {
            self.keep_unloaded_file(&path)?;
            let count = write_state_file(&self.state, &path)?;
            debug!("saved {} records of the state to {}", count, path.display());
            self.state_save.loaded = Some(path);
        }
        self.state_save.pending = false;
        Ok(())
    }

    /// Copy the file `path`, about to be replaced, when the state may lack some of its
    /// records. Without a copy, they would be lost.
    fn keep_unloaded_file(&mut self, path: &Path) -> Result<(), SaveStateError> {
        if self.state_save.loaded.as_deref() == Some(path) {
            return Ok(());
        }
        if let Some(copy) = copy_aside(path)? {
            warn!(
                "automatic_state_save: the state may lack some records of {}. The file is \
                 copied to {} before the state replaces it",
                path.display(),
                copy.display()
            );
            // One copy, also when the write that follows fails and is tried again.
            self.state_save.loaded = Some(path.to_owned());
        }
        Ok(())
    }
}

/// Copy the state file `path` to the first free name of `<path>.kept-1`,
/// `<path>.kept-2`, and so on. The copy is readable by its owner only, like any state
/// file. `None` when there is nothing to copy: no file, an empty one, or something that
/// [`write_state_file`] refuses to replace.
fn copy_aside(path: &Path) -> Result<Option<PathBuf>, SaveStateError> {
    let failed = |error| SaveStateError::Keep(path.to_owned(), error);
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() > 0 => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(error)),
    }
    let mut original = fs::File::open(path).map_err(failed)?;
    let mut copy = new_state_file(path)?;
    io::copy(&mut original, copy.as_file_mut()).map_err(failed)?;
    copy.as_file().sync_all().map_err(failed)?;

    let mut number = 1;
    loop {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".kept-{number}"));
        // Never over an earlier copy.
        match copy.persist_noclobber(&name) {
            Ok(_) => {
                // Before the original goes.
                sync_directory(path);
                return Ok(Some(name.into()));
            }
            Err(taken) if taken.error.kind() == io::ErrorKind::AlreadyExists => {
                copy = taken.file;
                number += 1;
            }
            Err(persist) => return Err(failed(persist.error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::Permissions,
        ops::ControlFlow,
        os::unix::fs::{PermissionsExt, symlink},
    };

    use sozu_command_lib::{
        proto::command::{
            Cluster, HardStop, HttpListenerConfig, MetricsConfiguration, PathRule,
            RequestHttpFrontend, RequestUdpFrontend, ResponseStatus, SocketAddress,
            UpdateHttpListenerConfig, WorkerRequest, request::RequestType,
        },
        state::ConfigState,
    };

    use super::*;
    use crate::command::{
        requests::{begin_stop, load_state},
        rollback::order_tests::Supervised,
        server::ServerState,
    };

    /// How long the workers of a [`Supervised`] have to answer one order.
    const WORKER_TIMEOUT: Duration = Duration::from_secs(10);

    fn add(cluster_id: &str) -> RequestType {
        RequestType::AddCluster(Cluster {
            cluster_id: cluster_id.to_owned(),
            ..Cluster::default()
        })
    }

    /// The hostname is the name of the cluster, in `example.com`.
    fn add_frontend(cluster_id: &str) -> RequestType {
        RequestType::add_http_frontend(RequestHttpFrontend {
            cluster_id: Some(cluster_id.to_owned()),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
            hostname: format!("{cluster_id}.example.com"),
            path: PathRule::prefix("/".to_owned()),
            ..RequestHttpFrontend::default()
        })
    }

    /// A main process with one worker, `automatic_state_save`, and no file yet.
    fn saving() -> (Supervised, PathBuf) {
        let mut main = Supervised::with_workers(1);
        let path = main.files.path().join("state.json");
        main.hub.server.config.automatic_state_save = true;
        main.hub.server.config.saved_state = Some(path.display().to_string());
        (main, path)
    }

    /// What the event loop does between two waits: end the tasks that are over,
    /// then save. Returns how long it may wait.
    fn turn(main: &mut Supervised) -> Option<Duration> {
        main.wait(Duration::ZERO);
        let now = main.hub.server.now();
        main.hub.server.save_state_when_due(now)
    }

    fn accepted(main: &mut Supervised, order: RequestType) {
        main.order(order);
        main.answer(0, ResponseStatus::Ok);
    }

    /// `order` as a state file holds it.
    fn record(order: RequestType) -> String {
        let record = WorkerRequest::new("SAVE-0".to_owned(), order.into());
        serde_json::to_string(&record).expect("a record") + "\n\0"
    }

    /// The copy number `number` of the state file `path`.
    fn kept(path: &Path, number: u32) -> PathBuf {
        PathBuf::from(format!("{}.kept-{number}", path.display()))
    }

    /// The clusters, then the hostnames of the HTTP frontends, that a main process
    /// starting with the file `path` would have.
    fn saved(path: &Path) -> Vec<String> {
        let mut state = ConfigState::new();
        for record in fs::read_to_string(path).expect("the file").split('\0') {
            if record.trim().is_empty() {
                continue;
            }
            let record: WorkerRequest = serde_json::from_str(record).expect("a record");
            state.dispatch(&record.content).expect("a change");
        }
        let clusters = state.clusters.keys().map(ToString::to_string);
        let frontends = state.http_fronts.into_values().map(|front| front.hostname);
        clusters.chain(frontends).collect()
    }

    /// The first change is in the file at the next turn of the event loop. Those
    /// of the following second wait for its end, and take one write.
    ///
    /// TO SEE THIS RED: call [`Server::mark_state_changed`] nowhere, or return
    /// `None` from [`Server::save_state_when_due`] while a change waits.
    #[test]
    fn a_change_is_saved_at_once_and_the_next_ones_together_a_second_later() {
        let (mut main, path) = saving();
        assert_eq!(turn(&mut main), None);
        assert!(!path.exists(), "nothing changed yet");

        accepted(&mut main, add("a"));
        assert_eq!(turn(&mut main), None, "nothing is left to write");
        assert_eq!(saved(&path), ["a"]);
        let mode = fs::metadata(&path).expect("the file").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        accepted(&mut main, add("b"));
        accepted(&mut main, add("c"));
        assert_eq!(turn(&mut main), Some(SAVE_INTERVAL));
        assert_eq!(saved(&path), ["a"], "a second has not passed");
        main.wait(SAVE_INTERVAL);
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["a", "b", "c"]);
    }

    /// An order that the workers have yet to answer may be in the file, as after
    /// `sozu state save`. When they refuse it, or say nothing until its time is over,
    /// the main process undoes it, and the file follows.
    ///
    /// TO SEE THIS RED: in `WorkerTask::on_finish`
    /// (`crates/bin/src/command/requests.rs`), call
    /// [`Server::mark_state_changed`] for the orders that succeed only.
    #[test]
    fn a_change_that_no_worker_accepted_does_not_stay_in_the_file() {
        for refused in [true, false] {
            let (mut main, path) = saving();
            accepted(&mut main, add("kept"));
            main.order(add_frontend("kept"));
            assert_eq!(turn(&mut main), None);
            assert_eq!(saved(&path), ["kept", "kept.example.com"]);

            if refused {
                main.answer(0, ResponseStatus::Failure);
            }
            main.wait(WORKER_TIMEOUT + SAVE_INTERVAL);
            assert_eq!(turn(&mut main), None);
            assert_eq!(saved(&path), ["kept"], "refused: {refused}");
        }
    }

    /// The file follows a state file that a client loads, also one cut in the middle
    /// of a record, of which the main process keeps what comes before, and a
    /// configuration that the client reloads.
    ///
    /// TO SEE THIS RED: remove the call of [`Server::mark_state_changed`] from
    /// `LoadStateTask::on_finish`, from `load_state_from` or from
    /// `LoadStaticConfigTask::on_finish` (`crates/bin/src/command/requests.rs`), or do
    /// not compare the paths in [`Server::note_state_file`].
    #[test]
    fn what_a_client_loads_is_saved() {
        let (mut main, path) = saving();
        main.replay(&[add("loaded")]);
        main.answer(0, ResponseStatus::Ok);
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["loaded"]);

        main.wait(SAVE_INTERVAL);
        let cut = main.files.path().join("cut.json");
        fs::write(&cut, format!("{}{{\"id\"", record(add("cut")))).expect("a file");
        let (server, client) = main.hub.get_client_mut(&main.client).expect("the client");
        load_state(server, Some(client), cut.to_str().expect("a UTF-8 path"));
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["cut", "loaded"]);

        main.wait(SAVE_INTERVAL);
        main.reload("[clusters.reloaded]\nprotocol = \"http\"\nfrontends = []\nbackends = []\n");
        main.answer(0, ResponseStatus::Ok);
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["cut", "loaded", "reloaded"]);
        assert!(!kept(&path, 1).exists(), "another file was cut");
    }

    /// A client changes something while the load of the start is under way, and the
    /// file then holds the records of that load. It does not keep the one that no
    /// worker accepts in the end.
    ///
    /// TO SEE THIS RED: in `LoadStateTask::on_finish`
    /// (`crates/bin/src/command/requests.rs`), call [`Server::mark_state_changed`]
    /// for a client only.
    #[test]
    fn the_file_follows_the_end_of_the_start_once_a_client_changed_something() {
        let (mut main, path) = saving();
        let start = main.files.path().join("start.json");
        fs::write(
            &start,
            record(add("start")) + &record(add_frontend("start")),
        )
        .expect("a file");
        load_state(&mut main.hub.server, None, start.to_str().expect("UTF-8"));
        let orders = main.received(0);

        main.order(add("client"));
        main.answer(0, ResponseStatus::Ok);
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["client", "start", "start.example.com"]);

        assert_eq!(orders.len(), 2);
        main.answer_to(0, orders, ResponseStatus::Failure);
        main.wait(SAVE_INTERVAL);
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["client", "start"]);
    }

    /// The state file that the main process loads when it starts stays as it is, with
    /// the record that this main process refuses, and so do the orders that change
    /// nothing a state file holds: `sozu top` sends one every few seconds.
    ///
    /// TO SEE THIS RED: in `LoadStateTask::on_finish`
    /// (`crates/bin/src/command/requests.rs`), call [`Server::mark_state_changed`]
    /// whoever asked for the load, or, in `WorkerTask::on_finish`, whatever the
    /// order was.
    #[test]
    fn a_start_and_an_order_that_no_state_holds_leave_the_file_alone() {
        let (mut main, path) = saving();
        let content = record(add("saved")) + &record(RequestType::RemoveCluster("no".to_owned()));
        fs::write(&path, &content).expect("the file");

        load_state(
            &mut main.hub.server,
            None,
            path.to_str().expect("a UTF-8 path"),
        );
        main.answer(0, ResponseStatus::Ok);
        assert_eq!(turn(&mut main), None);
        assert!(main.hub.server.state.clusters.contains_key("saved"));
        accepted(
            &mut main,
            RequestType::ConfigureMetrics(MetricsConfiguration::Enabled.into()),
        );
        assert_eq!(turn(&mut main), None);
        assert_eq!(fs::read_to_string(&path).expect("the file"), content);

        accepted(&mut main, add("changed"));
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["changed", "saved"]);
    }

    /// The file that a main process starts with holds a record that it cannot load: an
    /// order that a later version of Sōzu added, a damaged one, an order to stop. The
    /// first change of a client replaces the file, and what was there stays beside it,
    /// once, for its owner only, and never over an earlier copy.
    ///
    /// TO SEE THIS RED: remove the call of [`Server::keep_unloaded_file`], or call
    /// [`Server::note_state_file`] with `true` in `load_state_from`
    /// (`crates/bin/src/command/requests.rs`).
    #[test]
    fn a_file_that_was_not_all_loaded_is_kept_beside() {
        let unknown = "{\"id\":\"SAVE-1\",\"content\":{\"request_type\":{\"ADD_NEWS\":{}}}}\n\0";
        let stop = record(RequestType::HardStop(HardStop {}));
        for (lost, loads_the_rest) in [(unknown, false), ("{\"id\"\n\0", false), (&stop, true)] {
            let (mut main, path) = saving();
            let content = record(add("before")) + lost + &record(add("after"));
            fs::write(&path, &content).expect("the file");
            fs::set_permissions(&path, Permissions::from_mode(0o644)).expect("its mode");
            fs::write(kept(&path, 1), "an earlier copy").expect("a file");

            load_state(&mut main.hub.server, None, path.to_str().expect("UTF-8"));
            assert_eq!(turn(&mut main), None);
            assert_eq!(fs::read_to_string(&path).expect("the file"), content);

            for change in ["client", "client again"] {
                accepted(&mut main, add(change));
                assert_eq!(turn(&mut main), None);
                main.wait(SAVE_INTERVAL);
            }
            let after = loads_the_rest.then_some("after");
            let expected: Vec<&str> = after
                .into_iter()
                .chain(["before", "client", "client again"])
                .collect();
            assert_eq!(saved(&path), expected, "{lost}");

            let earlier = fs::read_to_string(kept(&path, 1)).expect("the earlier copy");
            assert_eq!(earlier, "an earlier copy");
            let copy = fs::read_to_string(kept(&path, 2)).expect("the copy");
            assert_eq!(copy, content);
            let mode = fs::metadata(kept(&path, 2))
                .expect("the copy")
                .permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
            assert!(!kept(&path, 3).exists(), "one copy is enough");
        }
    }

    /// No worker accepts a record of the start: the main process undoes it, and the
    /// file that held it is kept beside. So it is when the record is only undone after a
    /// newer order of a client on the same object.
    ///
    /// TO SEE THIS RED: remove the call of [`Server::note_state_file`] from
    /// `LoadStateTask::on_finish` (`crates/bin/src/command/requests.rs`), or make it only
    /// when that task reverted something itself.
    #[test]
    fn a_file_with_a_record_that_no_worker_accepted_is_kept_beside() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let listener = RequestType::AddHttpListener(HttpListenerConfig {
            address,
            ..HttpListenerConfig::default()
        });
        let update = RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
            address,
            front_timeout: Some(42),
            ..UpdateHttpListenerConfig::default()
        });
        for newer_order in [None, Some(update)] {
            let (mut main, path) = saving();
            let content = record(add("start")) + &record(listener.to_owned());
            fs::write(&path, &content).expect("the file");
            load_state(&mut main.hub.server, None, path.to_str().expect("UTF-8"));
            assert_eq!(main.hub.server.state.http_listeners.len(), 1);
            let start = main.received(0);
            if let Some(order) = newer_order {
                main.order(order);
            }
            main.answer_to(0, start, ResponseStatus::Failure);
            main.answer(0, ResponseStatus::Failure);
            main.wait(SAVE_INTERVAL);
            turn(&mut main);
            assert!(main.hub.server.state.http_listeners.is_empty());

            accepted(&mut main, add("client"));
            main.wait(SAVE_INTERVAL);
            assert_eq!(turn(&mut main), None);
            assert_eq!(saved(&path), ["client", "start"]);
            let copy = fs::read_to_string(kept(&path, 1)).expect("the copy");
            assert_eq!(copy, content);
        }
    }

    /// No copy of a file whose records are all in the state, after `sozu upgrade`
    /// either. The configuration file has the last word on the frontends that both hold:
    /// a copy for each start would pile up. Nor is there one of a file over which a
    /// client saves the state: that is what it asked for.
    ///
    /// TO SEE THIS RED: in `apply_saved_entry` (`crates/bin/src/command/requests.rs`),
    /// count a record that the state refuses as lost, remove the call of
    /// [`Server::note_state_file`] from `save_state`, or do not restore
    /// [`StateSave::loaded`] in `CommandHub::prepare_with_system`
    /// (`crates/bin/src/command/server.rs`).
    #[test]
    fn a_file_that_was_all_loaded_is_not_kept() {
        let (mut main, path) = saving();
        let same_route = |cluster_id: &str| {
            let RequestType::AddHttpFrontend(mut front) = add_frontend("start") else {
                panic!("not a frontend");
            };
            front.cluster_id = Some(cluster_id.to_owned());
            let udp = RequestType::AddUdpFrontend(RequestUdpFrontend {
                cluster_id: cluster_id.to_owned(),
                address: SocketAddress::new_v4(127, 0, 0, 1, 5353),
                ..RequestUdpFrontend::default()
            });
            [RequestType::AddHttpFrontend(front), udp]
        };
        for order in same_route("configuration") {
            let order = order.into();
            main.hub.server.state.dispatch(&order).expect("a change");
        }
        let routes = same_route("start").map(record).concat();
        fs::write(&path, record(add("start")) + &routes).expect("the file");
        load_state(&mut main.hub.server, None, path.to_str().expect("UTF-8"));
        main.answer(0, ResponseStatus::Ok);
        assert_eq!(turn(&mut main), None);

        let mut main = main.upgraded();
        assert_eq!(turn(&mut main), None, "the new main process saves");
        accepted(&mut main, add("client"));
        main.wait(SAVE_INTERVAL);
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["client", "start", "start.example.com"]);
        assert!(!kept(&path, 1).exists());

        let (mut main, path) = saving();
        fs::write(&path, "never loaded").expect("the file");
        accepted(&mut main, add("client"));
        let save = RequestType::SaveState(path.display().to_string());
        let (server, client) = main.hub.get_client_mut(&main.client).expect("the client");
        server.handle_client_request(client, save.into());
        assert_eq!(saved(&path), ["client"]);
        assert_eq!(turn(&mut main), None);
        assert!(!kept(&path, 1).exists());
    }

    /// Somebody puts another file in place, and has the main process load it under
    /// another name. It cannot be read to its end, and is kept beside.
    ///
    /// TO SEE THIS RED: in [`Server::note_state_file`], only compare the paths as they
    /// are written.
    #[test]
    fn a_file_that_a_client_loads_under_another_name_is_kept_too() {
        let (mut main, path) = saving();
        accepted(&mut main, add("a"));
        assert_eq!(turn(&mut main), None);

        let content = record(add("b")) + "{\"id\"\n\0" + &record(add("c"));
        fs::write(&path, &content).expect("the file");
        let name = main.files.path().join("name");
        symlink(&path, &name).expect("another name");
        let (server, client) = main.hub.get_client_mut(&main.client).expect("the client");
        load_state(server, Some(client), name.to_str().expect("UTF-8"));
        main.wait(SAVE_INTERVAL);
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["a", "b"]);
        let copy = fs::read_to_string(kept(&path, 1)).expect("the copy");
        assert_eq!(copy, content);
    }

    /// The new main process of `sozu upgrade` saves the state it takes over, and keeps
    /// the file that the one before it could not load. So does a main process whose
    /// `saved_state` becomes another file, which it never read: a reload that gives
    /// protected headers replaces the configuration.
    ///
    /// TO SEE THIS RED: let `CommandHub::prepare_with_system`
    /// (`crates/bin/src/command/server.rs`) take the file of `saved_state` for a loaded
    /// one.
    #[test]
    fn a_file_that_another_main_process_did_not_load_is_kept_too() {
        let (mut main, path) = saving();
        let content = record(add("before")) + "{\"id\"\n\0";
        fs::write(&path, &content).expect("the file");
        load_state(&mut main.hub.server, None, path.to_str().expect("UTF-8"));
        assert_eq!(turn(&mut main), None);

        let mut main = main.upgraded();
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["before"]);
        let copy = fs::read_to_string(kept(&path, 1)).expect("the copy");
        assert_eq!(copy, content);

        let other = main.files.path().join("other.json");
        fs::write(&other, record(add("other"))).expect("another file");
        main.hub.server.config.saved_state = Some(other.display().to_string());
        accepted(&mut main, add("client"));
        main.wait(SAVE_INTERVAL);
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&other), ["before", "client"]);
        assert_eq!(saved(&kept(&other, 1)), ["other"]);
    }

    /// `saved_state` alone names the file of `sozu state save`: only a client writes
    /// it.
    ///
    /// TO SEE THIS RED: do not read `automatic_state_save` in
    /// [`Server::mark_state_changed`] and in [`Server::save_pending_state`].
    #[test]
    fn nothing_is_saved_without_the_key() {
        let (mut main, path) = saving();
        main.hub.server.config.automatic_state_save = false;
        accepted(&mut main, add("a"));
        assert_eq!(turn(&mut main), None);
        main.hub.server.save_state_before_exit();
        assert!(!path.exists());
    }

    /// A file that cannot be written is tried again, and then holds what changed in
    /// the meantime. A symbolic link is never followed: the state holds private keys.
    ///
    /// TO SEE THIS RED: clear `pending` before the write in
    /// [`Server::save_pending_state`].
    #[test]
    fn a_save_that_fails_is_tried_again() {
        let (mut main, path) = saving();
        let elsewhere = main.files.path().join("elsewhere");
        fs::write(&elsewhere, "not a state").expect("another file");
        symlink(&elsewhere, &path).expect("a symbolic link");

        accepted(&mut main, add("a"));
        assert_eq!(turn(&mut main), Some(RETRY_INTERVAL));
        accepted(&mut main, add("b"));
        assert_eq!(turn(&mut main), Some(RETRY_INTERVAL), "no write per change");
        let content = fs::read_to_string(&elsewhere).expect("the other file");
        assert_eq!(content, "not a state");

        fs::remove_file(&path).expect("no link any more");
        main.wait(RETRY_INTERVAL);
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["a", "b"]);
    }

    /// The event loop does not end with a change that waits for the end of its
    /// second.
    ///
    /// TO SEE THIS RED: remove the call of [`Server::save_state_before_exit`] from
    /// `CommandHub::turn` (`crates/bin/src/command/server.rs`).
    #[test]
    fn a_main_process_that_stops_saves_what_waits() {
        let (mut main, path) = saving();
        accepted(&mut main, add("a"));
        assert_eq!(turn(&mut main), None);
        accepted(&mut main, add("b"));
        assert_eq!(turn(&mut main), Some(SAVE_INTERVAL));

        main.last_answer();
        main.hub.server.run_state = ServerState::Stopping;
        assert_eq!(main.hub.turn(), ControlFlow::Break(false));
        assert_eq!(saved(&path), ["a", "b"]);
    }

    /// A worker hangs, and the main process stops before the time of an order is over.
    /// It undoes the order, and the file, which had the change already, loses it.
    ///
    /// TO SEE THIS RED: do not call `on_finish` in `CommandHub::end_orders_in_flight`
    /// (`crates/bin/src/command/server.rs`).
    #[test]
    fn a_main_process_that_stops_does_not_save_what_no_worker_accepted() {
        let (mut main, path) = saving();
        accepted(&mut main, add("kept"));
        begin_stop(&mut main.hub.server, None, true);
        main.wait(WORKER_TIMEOUT / 2);
        main.order(add_frontend("kept"));
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["kept", "kept.example.com"]);

        main.wait(WORKER_TIMEOUT / 2 + SAVE_INTERVAL);
        main.last_answer();
        assert_eq!(main.hub.turn(), ControlFlow::Break(false));
        assert_eq!(saved(&path), ["kept"]);
    }

    /// `sozu upgrade` hands the state over, and not whether a change of it waits: the
    /// new main process writes it.
    ///
    /// TO SEE THIS RED: remove the call of [`Server::mark_state_changed`] from
    /// `PausedCommandHub::activate` (`crates/bin/src/command/server.rs`).
    #[test]
    fn a_new_main_process_saves_what_the_old_one_had_not() {
        let (mut main, path) = saving();
        accepted(&mut main, add("a"));
        assert_eq!(turn(&mut main), None);
        accepted(&mut main, add("b"));

        let mut main = main.upgraded();
        assert_eq!(saved(&path), ["a"]);
        assert_eq!(turn(&mut main), None);
        assert_eq!(saved(&path), ["a", "b"]);
    }
}
