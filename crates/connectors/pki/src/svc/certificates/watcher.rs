//! # Watcher module
//!
//! This module provides a watcher to handle certificates refreshment

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::Duration,
};

use prometheus::{IntCounterVec, register_int_counter_vec};
use sozu_client::{
    Client, Sender,
    channel::ConnectionProperties,
    config::canonicalize_command_socket,
    lifeline::{self, Lifeline},
};
use sozu_command_lib::{
    certificate::Fingerprint,
    proto::{
        command::{AddCertificate, request::RequestType},
        display::format_request_type,
    },
};
use tokio::time::interval;
use tracing::{debug, error, info, trace};

use crate::svc::{
    certificates::{self, Metadata, message},
    config::ConnectorConfiguration,
};

// -----------------------------------------------------------------------------
// Telemetry

static CERTIFICATE_REQUEST_EMITTED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "proxy_manager_certificate_request_emitted",
        "Number of request emitted by the certificate daemon",
        &["kind"]
    )
    .expect("'proxy_manager_certificate_request_emitted' to not be already registered")
});

static CERTIFICATE_REQUEST_EMITTED_ERROR: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "proxy_manager_certificate_request_emitted_error",
        "Number of request emitted by the certificate daemon in error",
        &["kind"]
    )
    .expect("'proxy_manager_certificate_request_emitted_error' to not be already registered")
});

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to find certificates at '{0}', {1}")]
    FindCertificates(PathBuf, certificates::Error),
    #[error("failed to compute message, {0}")]
    ComputeMessage(message::Error),
    #[error("failed to send request to update Sōzu certificate, {0}")]
    Send(sozu_client::Error),
    /// Boxed, like `Error::CanonicalizeSocket` below: `sozu_client::config::Error`
    /// is large enough that carrying it inline makes every `Result<_, Error>` in
    /// this module oversized (`clippy::result_large_err`), and both of these are
    /// start-up paths taken once.
    #[error("failed to load sōzu configuration, {0}")]
    SozuConfiguration(Box<sozu_client::config::Error>),
    #[error("failed to create Sōzu client, {0}")]
    CreateClient(sozu_client::Error),
    #[error("failed to canonicalize path to command socket, {0}")]
    CanonicalizeSocket(Box<sozu_client::config::Error>),
    #[error("{0}")]
    Lifeline(#[from] lifeline::Error),
}

// -----------------------------------------------------------------------------
// Watcher

pub struct Watcher {
    /// Configuration of the connector
    config: Arc<ConnectorConfiguration>,
    /// How to connect to Sōzu's command socket
    opts: ConnectionProperties,
    /// Sōzu client
    client: Client,
    /// Connection to the Sōzu that accepted `metadata`
    lifeline: Option<Lifeline>,
    /// Certificates that the running Sōzu accepted
    metadata: HashMap<PathBuf, Metadata>,
    /// Certificates that a previous run of Sōzu accepted, and the directories
    /// where they were on disk. The current run holds them too if it loaded a
    /// saved state, so those that left the disk have to be removed from it.
    inherited: HashMap<Fingerprint, HashSet<PathBuf>>,
}

impl Watcher {
    #[tracing::instrument(skip_all)]
    pub async fn try_new(config: Arc<ConnectorConfiguration>) -> Result<Self, Error> {
        // -------------------------------------------------------------------------
        // Load Sōzu configuration
        info!(
            path = config.sozu.configuration.display().to_string(),
            "Load Sōzu configuration"
        );

        let sozu_config = Arc::new(
            sozu_client::config::try_from(&config.sozu.configuration)
                .map_err(|error| Error::SozuConfiguration(Box::new(error)))?,
        );

        // -------------------------------------------------------------------------
        // Create Sōzu client
        info!("Create Sōzu client");
        let mut opts = ConnectionProperties::from(&*sozu_config);
        if opts.socket.is_relative() {
            opts.socket = canonicalize_command_socket(&config.sozu.configuration, &sozu_config)
                .map_err(|error| Error::CanonicalizeSocket(Box::new(error)))?;
        }

        let client = Client::try_new(opts.to_owned())
            .await
            .map_err(Error::CreateClient)?;

        Ok(Self {
            config,
            opts,
            client,
            lifeline: None,
            metadata: HashMap::new(),
            inherited: HashMap::new(),
        })
    }

    /// Forget what Sōzu accepted if it is not the Sōzu that runs now, so that
    /// this lookup sends every certificate again.
    ///
    /// Called before anything is sent: a Sōzu that restarts later ends the
    /// connection opened here, and the next lookup sees it.
    #[tracing::instrument(skip_all)]
    async fn follow_restarts(&mut self) -> Result<(), Error> {
        if self.lifeline.as_ref().is_some_and(Lifeline::is_open) {
            return Ok(());
        }

        self.lifeline = None;
        self.lifeline = Some(Lifeline::open(&self.opts.socket).await?);

        // The pool of the client may hold connections to the previous Sōzu, on
        // which the first request would fail.
        self.client = Client::try_new(self.opts.to_owned())
            .await
            .map_err(Error::CreateClient)?;

        if !self.metadata.is_empty() {
            info!(
                number = self.metadata.len(),
                "Sōzu restarted, send every certificate again"
            );
            for (path, meta) in self.metadata.drain() {
                self.inherited
                    .entry(meta.fingerprint)
                    .or_default()
                    .insert(path);
            }
        }

        Ok(())
    }

    /// Send one request to Sōzu, and return whether Sōzu accepted it.
    ///
    /// An error means that Sōzu did not answer, so that nothing is known of
    /// the request.
    #[tracing::instrument(skip_all)]
    async fn send(&self, path: &Path, request: RequestType) -> Result<bool, Error> {
        let kind = format_request_type(&request).to_owned();

        match self.client.send(request).await {
            Ok(_) => {
                CERTIFICATE_REQUEST_EMITTED
                    .with_label_values(&[&kind])
                    .inc();

                Ok(true)
            }
            Err(err @ sozu_client::Error::Failure(..)) => {
                CERTIFICATE_REQUEST_EMITTED_ERROR
                    .with_label_values(&[&kind])
                    .inc();

                error!(
                    error = err.to_string(),
                    path = path.display().to_string(),
                    kind = kind,
                    "Could not send certificate request to Sōzu"
                );

                Ok(false)
            }
            Err(err) => Err(Error::Send(err)),
        }
    }

    #[tracing::instrument(skip_all)]
    pub async fn lookup(&mut self) -> Result<(), Error> {
        self.follow_restarts().await?;

        // -----------------------------------------------------------------------------
        // Retrieve certificates and keys on disk
        info!(
            path = self.config.sozu.pki.to_string_lossy().to_string(),
            "Load pki from disk"
        );

        let certificates::Pki {
            certificates,
            mut metadata,
            unusable,
        } = certificates::find(&self.config.sozu.pki, &self.metadata)
            .await
            .map_err(|err| Error::FindCertificates(self.config.sozu.pki.to_owned(), err))?;

        info!(number = certificates.len(), "Loaded pki from disk");

        // A directory that is being renewed, or whose rights were changed by
        // mistake, says nothing against the certificate that Sōzu serves. It
        // counts as unchanged, so that nothing is sent for it.
        for (path, err) in &unusable {
            let accepted = self.metadata.get(path);
            error!(
                error = err.to_string(),
                path = path.display().to_string(),
                kept = accepted.is_some(),
                "Could not load the certificate of a directory"
            );

            if let Some(accepted) = accepted {
                metadata.insert(path.to_owned(), accepted.to_owned());
            }
        }

        // -----------------------------------------------------------------------------
        // Create messages to update Sōzu and send them
        debug!("Create diff and messages to send to the proxy");
        let requests = message::create(
            self.config.sozu.listener,
            &self.metadata,
            &metadata,
            &certificates,
        )
        .map_err(Error::ComputeMessage)?;

        let len = requests.len();
        debug!(number = len, "Number of requests to send to the proxy");

        if !requests.is_empty() {
            info!(number = len, "Send certificates requests to the proxy");
            for (idx, (path, request)) in requests.into_iter().enumerate() {
                trace!(
                    number = idx + 1,
                    total = len,
                    "Send certificate request to Sōzu"
                );

                // Sōzu replaces nothing on a listener that holds no certificate,
                // and another client may have removed the last one.
                let addition = match &request {
                    RequestType::ReplaceCertificate(replace) => {
                        Some(RequestType::AddCertificate(AddCertificate {
                            address: replace.address,
                            certificate: replace.new_certificate.to_owned(),
                            expired_at: replace.new_expired_at,
                        }))
                    }
                    _ => None,
                };

                // A request that Sōzu refuses leaves `self.metadata` as it is,
                // so the next iteration sends it again. A replacement is then
                // accepted, and removes the old certificate if it is there.
                if self.send(&path, request).await? {
                    match metadata.get(&path) {
                        Some(meta) => self.metadata.insert(path, meta.to_owned()),
                        None => self.metadata.remove(&path),
                    };

                    if 0 == idx % 1000 {
                        info!(
                            number = idx + 1,
                            total = len,
                            "Successfully sent request to Sōzu"
                        );
                    }

                    trace!(
                        number = idx + 1,
                        total = len,
                        "Successfully sent request to Sōzu"
                    );
                } else if let Some(addition) = addition {
                    self.send(&path, addition).await?;
                }
            }

            info!(number = len, "Sent certificates requests to the proxy");
        }

        self.remove_inherited(&metadata, &unusable).await
    }

    /// Remove from Sōzu the certificates of its previous run that left the
    /// disk since. Sōzu answers a removal it has nothing to do for with a
    /// success, and one that it refuses is sent again by the next lookup.
    ///
    /// A certificate that came from an `unusable` directory waits: whether it
    /// left the disk is not known until the directory can be read again.
    #[tracing::instrument(skip_all)]
    async fn remove_inherited(
        &mut self,
        on_disk: &HashMap<PathBuf, Metadata>,
        unusable: &HashMap<PathBuf, certificates::Error>,
    ) -> Result<(), Error> {
        let wanted: HashSet<_> = on_disk.values().map(|meta| &meta.fingerprint).collect();
        self.inherited
            .retain(|fingerprint, _| !wanted.contains(fingerprint));

        for (fingerprint, paths) in self.inherited.clone() {
            if paths.iter().any(|path| unusable.contains_key(path)) {
                continue;
            }
            let Some(path) = paths.iter().next() else {
                continue;
            };

            let request = message::remove(self.config.sozu.listener, &fingerprint);
            if self.send(path, request).await? {
                self.inherited.remove(&fingerprint);
            }
        }

        Ok(())
    }
}

// -----------------------------------------------------------------------------
// helpers

#[tracing::instrument(skip_all)]
pub async fn lookup_every(config: Arc<ConnectorConfiguration>) -> Result<(), Error> {
    // -------------------------------------------------------------------------
    // Start the watcher
    let mut ticker = interval(Duration::from_millis(config.interval.get()));
    let mut watcher = Watcher::try_new(config).await?;

    loop {
        if let Err(err) = watcher.lookup().await {
            error!(
                error = err.to_string(),
                "Could not lookup into pki directory and send updates to Sōzu"
            );
        }

        // -----------------------------------------------------------------------------
        // Wait for the next iteration to come
        info!("Waiting for next iteration to lookup certificates directory");
        ticker.tick().await;
    }
}

// -----------------------------------------------------------------------------
// Tests

/// What reaches a Sōzu that restarts, checked against a fake one.
///
/// The fake Sōzu listens on a command socket and applies each request to a
/// [`ConfigState`], so that it accepts and refuses what the main process of the
/// real one does.
#[cfg(test)]
mod tests {
    use std::{
        fs,
        net::Shutdown,
        num::NonZeroU64,
        os::unix::net::UnixStream,
        os::unix::{fs::symlink, net::UnixListener},
        sync::{Mutex, MutexGuard},
        thread,
    };

    use sozu_command_lib::{
        channel::Channel,
        proto::command::{Request, Response, ResponseStatus},
        state::ConfigState,
    };
    use tempfile::TempDir;
    use tokio::time::{sleep, timeout};

    use super::*;
    use crate::svc::{config::Sozu, logging::capture};

    const LISTENER: &str = "127.0.0.1:8443";

    /// A certificate of `crates/lib/assets/`, its key and a name of its own.
    type Pair = (&'static str, &'static str);

    macro_rules! pair {
        ($certificate:literal, $key:literal) => {
            (
                include_str!(concat!("../../../../../lib/assets/", $certificate)),
                include_str!(concat!("../../../../../lib/assets/", $key)),
            )
        };
    }

    const FIRST: Pair = pair!("local-certificate.pem", "local-key.pem");
    const SECOND: Pair = pair!("cn-ne-san-cert.pem", "cn-ne-san-key.pem");
    const RENEWED: Pair = pair!("multi-sni-cert.pem", "multi-sni-key.pem");

    fn fingerprint((certificate, _): Pair) -> Fingerprint {
        let pem = sozu_command_lib::certificate::parse_pem(certificate.as_bytes())
            .expect("a certificate");
        Fingerprint(sozu_command_lib::certificate::calculate_fingerprint_from_der(&pem.contents))
    }

    // -------------------------------------------------------------------------
    // Fake Sōzu

    /// One run of Sōzu, from its start to its stop.
    #[derive(Default)]
    struct Run {
        state: ConfigState,
        /// Kind of each request received, and whether it was accepted
        requests: Vec<(String, bool)>,
        connections: Vec<UnixStream>,
        /// How many of the next requests to refuse
        refusals: usize,
        stopped: bool,
    }

    impl Run {
        fn answer(&mut self, request: &Request) -> Response {
            let kind = request.request_type.as_ref().map(format_request_type);
            let refused = self.refusals > 0;
            self.refusals = self.refusals.saturating_sub(1);
            let accepted = !refused && self.state.dispatch(request).is_ok();
            self.requests
                .push((kind.expect("a request").to_owned(), accepted));

            let status = if accepted {
                ResponseStatus::Ok
            } else {
                ResponseStatus::Failure
            };
            Response {
                status: status as i32,
                ..Response::default()
            }
        }
    }

    /// Sōzu, its certificates directory and the connector that watches it.
    struct Bench {
        directory: TempDir,
        run: Arc<Mutex<Run>>,
        watcher: Watcher,
    }

    impl Bench {
        async fn start(certificates: &[(&str, Pair)]) -> Self {
            let directory = tempfile::tempdir().expect("a temporary directory");
            let command_socket = directory.path().join("sozu.sock");
            Self::start_in(directory, &command_socket, certificates).await
        }

        /// [`Bench::start`] in `directory`, where Sōzu listens on `sozu.sock`,
        /// with a configuration that gives `command_socket` as its path.
        async fn start_in(
            directory: TempDir,
            command_socket: &Path,
            certificates: &[(&str, Pair)],
        ) -> Self {
            let configuration = directory.path().join("sozu.toml");
            fs::write(
                &configuration,
                format!(
                    "command_socket = \"{}\"\nmax_connections = 10\n",
                    command_socket.display()
                ),
            )
            .expect("to write the configuration of Sōzu");
            fs::create_dir(directory.path().join("pki")).expect("to create the pki directory");

            let run = serve(directory.path(), ConfigState::new());
            let watcher = Watcher::try_new(Arc::new(ConnectorConfiguration {
                listening_address: "127.0.0.1:0".parse().expect("an address"),
                interval: NonZeroU64::new(1_000).expect("not zero"),
                sozu: Sozu {
                    pki: directory.path().join("pki"),
                    configuration,
                    listener: LISTENER.parse().expect("an address"),
                },
                sentry: None,
            }))
            .await
            .expect("a watcher");

            let mut bench = Self {
                directory,
                run,
                watcher,
            };
            for (name, pair) in certificates {
                bench.write(name, *pair);
            }
            bench.lookup().await;
            assert_eq!(
                bench.held().len(),
                certificates.len(),
                "the first lookup must send every certificate"
            );
            bench
        }

        fn write(&self, name: &str, (certificate, key): Pair) {
            fs::create_dir_all(self.directory.path().join("pki").join(name))
                .expect("to create a certificate directory");
            fs::write(self.file(name, "crt"), certificate).expect("to write a certificate");
            fs::write(self.file(name, "key"), key).expect("to write a key");
        }

        /// The certificate or the key of the directory `name`.
        fn file(&self, name: &str, extension: &str) -> PathBuf {
            let directory = self.directory.path().join("pki").join(name);
            directory.join(format!("{name}.{extension}"))
        }

        fn write_options(&self, name: &str, options: &str) {
            let directory = self.directory.path().join("pki").join(name);
            fs::write(directory.join("options.json"), options).expect("to write the options");
        }

        fn remove(&self, name: &str, extension: &str) {
            fs::remove_file(self.file(name, extension)).expect("to remove a file");
        }

        fn delete(&self, name: &str) {
            fs::remove_dir_all(self.directory.path().join("pki").join(name))
                .expect("to delete a certificate directory");
        }

        fn run(&self) -> MutexGuard<'_, Run> {
            self.run.lock().expect("the run of Sōzu")
        }

        /// Stop Sōzu, which closes its connections and its socket, and start
        /// another one that holds `state`.
        fn restart(&mut self, state: impl FnOnce(&ConfigState) -> ConfigState) {
            let state = {
                let mut run = self.run();
                run.stopped = true;
                for connection in run.connections.drain(..) {
                    let _ = connection.shutdown(Shutdown::Both);
                }
                state(&run.state)
            };
            fs::remove_file(self.directory.path().join("sozu.sock")).expect("to remove the socket");
            self.run = serve(self.directory.path(), state);
        }

        async fn lookup(&mut self) {
            self.watcher.lookup().await.expect("a lookup");
        }

        /// The fingerprints of the certificates that Sōzu holds.
        fn held(&self) -> HashSet<Fingerprint> {
            self.run()
                .state
                .certificates
                .values()
                .flat_map(|certificates| certificates.keys().cloned())
                .collect()
        }

        /// The TLS versions that Sōzu holds with each of its certificates.
        fn versions(&self) -> Vec<Vec<i32>> {
            self.run()
                .state
                .certificates
                .values()
                .flat_map(|certificates| certificates.values())
                .map(|certificate| certificate.versions.to_owned())
                .collect()
        }

        /// The requests that Sōzu received since it started or since the last
        /// call.
        fn requests(&self) -> Vec<(String, bool)> {
            std::mem::take(&mut self.run().requests)
        }
    }

    /// Start a fake Sōzu that listens on `sozu.sock` in `directory`.
    fn serve(directory: &Path, state: ConfigState) -> Arc<Mutex<Run>> {
        let listener =
            UnixListener::bind(directory.join("sozu.sock")).expect("to bind the command socket");
        let run = Arc::new(Mutex::new(Run {
            state,
            ..Run::default()
        }));

        let current = run.to_owned();
        thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                {
                    let mut run = current.lock().expect("the run of Sōzu");
                    if run.stopped {
                        return;
                    }
                    run.connections
                        .push(stream.try_clone().expect("to clone a connection"));
                }

                let current = current.to_owned();
                thread::spawn(move || {
                    stream.set_nonblocking(true).expect("a non-blocking socket");
                    let stream = mio::net::UnixStream::from_std(stream);
                    let mut channel = Channel::<Response, Request>::new(stream, 16_384, 163_840);
                    channel.blocking().expect("a blocking channel");

                    while let Ok(request) = channel.read_message() {
                        let answer = current.lock().expect("the run of Sōzu").answer(&request);
                        if channel.write_message(&answer).is_err() {
                            return;
                        }
                    }
                });
            }
        });

        run
    }

    fn accepted(kinds: &[&str]) -> Vec<(String, bool)> {
        kinds.iter().map(|kind| (kind.to_string(), true)).collect()
    }

    // -------------------------------------------------------------------------
    // Tests

    /// `command_socket = "./sozu.sock"`, as the sample configuration of Sōzu
    /// has it.
    #[tokio::test]
    async fn a_relative_command_socket_is_found() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let bench = Bench::start_in(directory, Path::new("./sozu.sock"), &[("first", FIRST)]).await;

        assert_eq!(bench.held(), HashSet::from([fingerprint(FIRST)]));
    }

    #[tokio::test]
    async fn a_sozu_restarted_without_its_state_gets_every_certificate_again() {
        let mut bench = Bench::start(&[("first", FIRST), ("second", SECOND)]).await;

        bench.restart(|_| ConfigState::new());
        assert_eq!(bench.held(), HashSet::new());

        bench.lookup().await;
        assert_eq!(
            bench.held(),
            HashSet::from([fingerprint(FIRST), fingerprint(SECOND)])
        );
        assert_eq!(
            bench.requests(),
            accepted(&["AddCertificate", "AddCertificate"]),
            "the first lookup after the restart must be enough"
        );
    }

    /// A restarted Sōzu refuses to replace a certificate that it does not hold.
    #[tokio::test]
    async fn a_certificate_renewed_after_a_restart_is_loaded() {
        let mut bench = Bench::start(&[("first", FIRST)]).await;

        bench.restart(|_| ConfigState::new());
        bench.write("first", RENEWED);

        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(RENEWED)]));
    }

    /// Another client removed the certificate from Sōzu. The connector asked to
    /// replace it at each lookup, was refused each time, and the certificate that
    /// followed was never served.
    ///
    /// TO SEE THIS RED: in `Watcher::lookup`, send no `addition`.
    #[tokio::test]
    async fn a_renewed_certificate_that_sozu_no_longer_holds_is_added() {
        let mut bench = Bench::start(&[("first", FIRST)]).await;
        bench.requests();

        let removal = message::remove(LISTENER.parse().expect("an address"), &fingerprint(FIRST));
        let removed = bench.run().state.dispatch(&removal.into());
        removed.expect("another client to remove the certificate");
        bench.write("first", RENEWED);
        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(RENEWED)]));

        bench.lookup().await;
        bench.lookup().await;
        let requests: Vec<_> = [
            ("ReplaceCertificate", false),
            ("AddCertificate", true),
            ("ReplaceCertificate", true),
        ]
        .map(|(kind, accepted)| (kind.to_owned(), accepted))
        .to_vec();
        assert_eq!(bench.requests(), requests);
        assert_eq!(bench.held(), HashSet::from([fingerprint(RENEWED)]));
    }

    /// A replacement refused for another reason, such as a worker that did not answer in
    /// time, leaves the old certificate: it goes with the next lookup.
    #[tokio::test]
    async fn a_replacement_that_failed_once_removes_the_old_certificate_later() {
        let mut bench = Bench::start(&[("first", FIRST)]).await;

        bench.write("first", RENEWED);
        bench.run().refusals = 1;
        bench.lookup().await;
        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(RENEWED)]));
    }

    #[tokio::test]
    async fn a_certificate_deleted_while_sozu_was_down_is_removed_from_its_saved_state() {
        let mut bench = Bench::start(&[("first", FIRST), ("second", SECOND)]).await;

        bench.restart(ConfigState::to_owned);
        bench.delete("second");

        // A refused removal is not forgotten.
        bench.run().refusals = 2;
        bench.lookup().await;
        assert_eq!(bench.held().len(), 2);

        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(FIRST)]));
        bench.requests();

        bench.lookup().await;
        assert_eq!(bench.requests(), []);
    }

    #[tokio::test]
    async fn a_certificate_renewed_while_sozu_was_down_replaces_the_saved_one() {
        let mut bench = Bench::start(&[("first", FIRST)]).await;

        bench.restart(ConfigState::to_owned);
        bench.write("first", RENEWED);

        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(RENEWED)]));
    }

    #[tokio::test]
    async fn nothing_is_sent_again_while_sozu_runs() {
        let mut bench = Bench::start(&[("first", FIRST)]).await;
        assert_eq!(bench.requests(), accepted(&["AddCertificate"]));

        bench.lookup().await;
        assert_eq!(bench.requests(), []);

        bench.write("first", RENEWED);
        bench.lookup().await;
        assert_eq!(bench.requests(), accepted(&["ReplaceCertificate"]));

        bench.delete("first");
        bench.lookup().await;
        assert_eq!(bench.requests(), accepted(&["RemoveCertificate"]));
        assert_eq!(bench.held(), HashSet::new());
    }

    #[tokio::test]
    async fn a_refused_request_is_sent_again() {
        let mut bench = Bench::start(&[]).await;

        bench.write("first", FIRST);
        bench.run().refusals = 1;
        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::new());

        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(FIRST)]));
        assert_eq!(
            bench.requests(),
            [
                ("AddCertificate".to_owned(), false),
                ("AddCertificate".to_owned(), true),
            ]
        );
    }

    /// Sōzu knows a certificate by its fingerprint, and the connector by its
    /// directory.
    #[tokio::test]
    async fn a_certificate_whose_directory_is_renamed_stays_loaded() {
        let mut bench = Bench::start(&[("first", FIRST)]).await;

        bench.write("renamed", FIRST);
        bench.delete("first");

        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(FIRST)]));
    }

    #[tokio::test]
    async fn a_certificate_that_another_directory_holds_stays_loaded() {
        let mut bench = Bench::start(&[("first", FIRST)]).await;
        bench.write("copy", FIRST);
        bench.write("other", FIRST);
        bench.lookup().await;

        bench.delete("copy");
        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(FIRST)]));

        bench.write("other", RENEWED);
        bench.lookup().await;
        assert_eq!(
            bench.held(),
            HashSet::from([fingerprint(FIRST), fingerprint(RENEWED)])
        );

        bench.delete("first");
        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(RENEWED)]));
    }

    /// Sōzu refuses to replace a certificate on a listener that holds none.
    #[tokio::test]
    async fn a_certificate_is_replaced_before_its_copy_is_removed() {
        let mut bench = Bench::start(&[("first", FIRST)]).await;
        bench.write("copy", FIRST);
        bench.lookup().await;

        bench.write("first", RENEWED);
        bench.delete("copy");
        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(RENEWED)]));
    }

    /// Something that is wrong with the directory "first", and how it gets so.
    type Break = (&'static str, fn(&Bench));

    /// What a renewal in progress or a mistake leaves in a directory.
    const BREAKS: [Break; 6] = [
        ("no key", |bench| bench.remove("first", "key")),
        ("no certificate", |bench| bench.remove("first", "crt")),
        ("an empty certificate", |bench| {
            fs::write(bench.file("first", "crt"), "").expect("to write");
        }),
        ("half a certificate", |bench| {
            fs::write(bench.file("first", "crt"), &FIRST.0[..200]).expect("to write");
        }),
        ("a broken chain", |bench| {
            fs::write(bench.file("first", "crt"), broken_chain(FIRST)).expect("to write");
        }),
        ("links to nothing", |bench| {
            for extension in ["crt", "key"] {
                bench.remove("first", extension);
                symlink("/nonexistent/file", bench.file("first", extension)).expect("to link");
            }
        }),
    ];

    /// The certificate, then an authority that is not base64.
    fn broken_chain((certificate, _): Pair) -> String {
        format!("{certificate}\n-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n")
    }

    /// Sōzu was told to remove a certificate that was still valid.
    #[tokio::test]
    async fn a_directory_that_cannot_be_loaded_keeps_its_certificate() {
        capture::start();

        for (what, make) in BREAKS {
            let mut bench = Bench::start(&[("first", FIRST), ("second", SECOND)]).await;
            bench.requests();

            make(&bench);
            for _ in 0..2 {
                bench.lookup().await;
                assert_eq!(bench.requests(), [], "nothing to say with {what}");
            }

            let path = bench.directory.path().join("pki").join("first");
            let logged = capture::logged();
            let errors: Vec<_> = logged
                .lines()
                .filter(|line| line.contains("ERROR") && line.contains(&format!("{path:?}")))
                .collect();
            assert_eq!(errors.len(), 2, "one error for each lookup with {what}");
            assert!(errors[0].contains("kept=true"), "got {errors:?}");

            bench.delete("first");
            bench.write("first", RENEWED);
            bench.lookup().await;
            assert_eq!(
                bench.requests(),
                accepted(&["ReplaceCertificate"]),
                "the renewal that follows {what}"
            );
            assert_eq!(
                bench.held(),
                HashSet::from([fingerprint(RENEWED), fingerprint(SECOND)])
            );
        }
    }

    #[tokio::test]
    async fn an_emptied_directory_has_its_certificate_removed() {
        let mut bench = Bench::start(&[("first", FIRST), ("second", SECOND)]).await;
        bench.requests();
        bench.write_options("first", "[]");

        for extension in ["crt", "key"] {
            assert_eq!(bench.held().len(), 2);
            bench.remove("first", extension);
            bench.lookup().await;
        }

        assert_eq!(bench.requests(), accepted(&["RemoveCertificate"]));
        assert_eq!(bench.held(), HashSet::from([fingerprint(SECOND)]));
    }

    /// Sōzu sends the chain in the order of the file.
    #[tokio::test]
    async fn a_change_of_the_order_of_the_chain_is_sent() {
        let mut bench = Bench::start(&[("first", FIRST)]).await;

        for chain in [[SECOND, RENEWED], [RENEWED, SECOND]] {
            let [one, two] = chain.map(|(certificate, _)| certificate);
            fs::write(
                bench.file("first", "crt"),
                format!("{}\n{one}\n{two}", FIRST.0),
            )
            .expect("to write the chain");
            bench.requests();
            bench.lookup().await;
            assert_eq!(bench.requests(), accepted(&["ReplaceCertificate"]));

            let held: Vec<_> = {
                let run = bench.run();
                let certificates = run.state.certificates.values();
                certificates
                    .flat_map(|certificates| certificates.values())
                    .flat_map(|certificate| &certificate.certificate_chain)
                    .map(|certificate| {
                        sozu_command_lib::certificate::calculate_fingerprint(certificate.as_bytes())
                            .expect("a certificate")
                    })
                    .map(Fingerprint)
                    .collect()
            };
            assert_eq!(held, chain.map(fingerprint));
        }

        bench.lookup().await;
        assert_eq!(bench.requests(), []);
    }

    /// The error of one directory ended the lookup, for all the others too.
    #[tokio::test]
    async fn a_broken_chain_stops_no_other_certificate() {
        let mut bench = Bench::start(&[]).await;

        bench.write("first", FIRST);
        fs::write(bench.file("first", "crt"), broken_chain(FIRST)).expect("to write");
        bench.write("second", SECOND);
        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(SECOND)]));

        bench.write("first", FIRST);
        bench.lookup().await;
        assert_eq!(
            bench.held(),
            HashSet::from([fingerprint(FIRST), fingerprint(SECOND)])
        );
    }

    #[tokio::test]
    async fn a_directory_that_cannot_be_loaded_keeps_its_certificate_across_a_restart() {
        // "copy" goes while "first", which has the same certificate, cannot be
        // read: Sōzu knows both under one fingerprint.
        let mut bench = Bench::start(&[("second", SECOND)]).await;
        bench.write("first", FIRST);
        bench.write("copy", FIRST);
        bench.lookup().await;

        bench.restart(ConfigState::to_owned);
        bench.remove("first", "key");
        bench.delete("copy");
        for _ in 0..2 {
            bench.lookup().await;
            assert_eq!(
                bench.held(),
                HashSet::from([fingerprint(FIRST), fingerprint(SECOND)])
            );
        }

        // It goes with its directory, once that is known.
        bench.delete("first");
        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(SECOND)]));

        // A Sōzu without a saved state gets it when it can be read.
        bench.write("first", FIRST);
        bench.lookup().await;
        bench.restart(|_| ConfigState::new());
        bench.remove("first", "key");
        bench.lookup().await;
        assert_eq!(bench.held(), HashSet::from([fingerprint(SECOND)]));
        bench.write("first", FIRST);
        bench.lookup().await;
        assert_eq!(
            bench.held(),
            HashSet::from([fingerprint(FIRST), fingerprint(SECOND)])
        );
    }

    #[tokio::test]
    async fn a_change_of_the_options_alone_is_sent() {
        const TLS_1_2: i32 = 4;
        const TLS_1_3: i32 = 5;
        capture::start();
        let mut bench = Bench::start(&[("first", FIRST)]).await;
        bench.requests();
        assert_eq!(bench.versions(), [Vec::<i32>::new()]);

        bench.write_options("first", &format!("[{TLS_1_2}, {TLS_1_3}]"));
        bench.lookup().await;
        assert_eq!(bench.versions(), [[TLS_1_2, TLS_1_3]]);

        bench.write_options("first", &format!("[{TLS_1_3}]"));
        bench.lookup().await;
        assert_eq!(bench.versions(), [[TLS_1_3]]);
        assert_eq!(
            bench.requests(),
            accepted(&["ReplaceCertificate", "ReplaceCertificate"])
        );

        // Half written, for instance.
        bench.write_options("first", "[5");
        bench.lookup().await;
        assert_eq!(bench.requests(), []);
        let logged = capture::logged();
        let error = logged
            .lines()
            .find(|line| line.contains("Could not deserialize TLS versions"));
        assert!(
            error.is_some_and(|line| line.contains("ERROR") && line.contains("options.json")),
            "an operator must know which file, got {error:?}"
        );

        bench.write("second", SECOND);
        bench.write_options("second", "not a list");
        bench.lookup().await;
        assert_eq!(
            bench.held(),
            HashSet::from([fingerprint(FIRST), fingerprint(SECOND)]),
            "a new certificate is loaded all the same"
        );
    }

    /// The packaged unit passes no `-v`, which leaves the errors alone.
    #[tokio::test]
    async fn a_failed_lookup_is_an_error_in_the_log() {
        capture::start();
        let bench = Bench::start(&[]).await;
        fs::remove_dir(bench.directory.path().join("pki")).expect("to remove the pki");

        const FAILED: &str = "Could not lookup into pki directory";
        let failed = async {
            while !capture::logged().contains(FAILED) {
                sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            ended = lookup_every(bench.watcher.config.to_owned()) => {
                panic!("the connector must try again, got {ended:?}")
            }
            failed = timeout(Duration::from_secs(10), failed) => {
                failed.expect("the failure to be logged");
            }
        }

        let logged = capture::logged();
        let error = logged.lines().find(|line| line.contains(FAILED));
        assert!(
            error.is_some_and(|line| line.contains("ERROR")),
            "got {error:?}"
        );
    }
}
