//! The three programs that the connector talks to, and a connector between them.

// Each file of tests uses a part of it.
#![allow(dead_code)]

pub mod acme;
pub mod dns;
pub mod log;
pub mod sozu;

use std::{
    fs,
    net::SocketAddr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use acme::Acme;
use base64::{Engine, prelude::BASE64_STANDARD};
use dns::Dns;
use sozu::Sozu;
use sozu_acme_connector::{
    Error, serve,
    svc::{config::ConnectorConfiguration, store::Store},
};
use tempfile::TempDir;
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

pub const LISTENER: &str = "127.0.0.1:8443";

pub struct Bench {
    pub directory: TempDir,
    pub dns: Dns,
    pub acme: Acme,
    pub sozu: Sozu,
    /// Written in the configuration of the connector
    pub key_name: &'static str,
    pub secret: Vec<u8>,
    pub propagation_delay: u64,
    /// In milliseconds
    pub interval: u64,
    /// The name of each certificate, and its domains
    pub certificates: Vec<(&'static str, Vec<&'static str>)>,
    /// More lines of the section `[acme]`
    pub acme_options: &'static str,
}

impl Bench {
    pub async fn new() -> Self {
        let directory = tempfile::tempdir().expect("a directory");
        let dns = Dns::start().await;
        Self {
            acme: Acme::start(dns.view(), directory.path()).await,
            sozu: Sozu::start(directory.path()),
            dns,
            directory,
            key_name: dns::KEY_NAME,
            secret: dns::SECRET.to_vec(),
            propagation_delay: 0,
            interval: 50,
            certificates: vec![("site", vec!["www.example.com"])],
            acme_options: "",
        }
    }

    pub fn state_directory(&self) -> PathBuf {
        self.directory.path().join("state")
    }

    /// The files that the connector reads and writes.
    pub fn store(&self) -> Store {
        Store::open(&self.state_directory(), &self.acme.url).expect("a store")
    }

    pub fn config(&self) -> ConnectorConfiguration {
        let secret_file = self.directory.path().join("tsig.secret");
        fs::write(&secret_file, BASE64_STANDARD.encode(&self.secret)).expect("to write");
        fs::set_permissions(&secret_file, fs::Permissions::from_mode(0o600)).expect("the rights");

        let certificates: String = self
            .certificates
            .iter()
            .map(|(name, domains)| {
                format!("[[certificates]]\nname = \"{name}\"\ndomains = {domains:?}\n")
            })
            .collect();
        let content = format!(
            r#"
                listening-address = "127.0.0.1:0"
                interval = {}
                state-directory = "{}"

                [sozu]
                listener = "{LISTENER}"
                configuration = "{}"

                [acme]
                directory-url = "{}"
                accept-terms-of-service = true
                contacts = ["mailto:admin@example.com"]
                ca-file = "{}"
                {}

                [dns]
                propagation-delay = {}

                [dns.rfc2136]
                server = "{}"
                zones = ["{}"]
                key-name = "{}"
                secret-file = "{}"

                {certificates}
            "#,
            self.interval,
            self.state_directory().display(),
            self.sozu.configuration.display(),
            self.acme.url,
            self.acme.ca_file.display(),
            self.acme_options,
            self.propagation_delay,
            self.dns.address,
            dns::ZONE,
            self.key_name,
            secret_file.display(),
        );
        let path = self.directory.path().join("connector.toml");
        fs::write(&path, content).expect("to write the configuration");
        ConnectorConfiguration::try_from(path).expect("a configuration")
    }

    pub fn start(&self) -> Connector {
        let (stop, stopped) = oneshot::channel();
        let config = self.config();
        Connector {
            stop,
            task: tokio::spawn(async move {
                let stopped = async {
                    stopped.await.expect("the test stops the connector");
                };
                serve(config, stopped).await
            }),
        }
    }
}

/// A connector that runs.
pub struct Connector {
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<(), Error>>,
}

impl Connector {
    pub async fn stop(self) {
        self.stop.send(()).expect("a connector that runs");
        timeout(Duration::from_secs(30), self.task)
            .await
            .expect("it does not wait for the end of an order")
            .expect("no panic")
            .expect("no error");
    }
}

/// Wait until `condition` holds.
pub async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(Instant::now() < deadline, "no {what} after 30 seconds");
        sleep(Duration::from_millis(10)).await;
    }
}

/// Long enough for the connector to do what a test checks that it does not do: several
/// times its `interval`.
pub async fn a_while() {
    sleep(Duration::from_millis(500)).await;
}

/// Every file and every directory under `path`, with its rights.
pub fn rights(path: &Path) -> Vec<(PathBuf, u32)> {
    let metadata = fs::metadata(path).expect("the metadata");
    let mut found = vec![(path.to_owned(), metadata.permissions().mode() & 0o7777)];
    if metadata.is_dir() {
        for entry in fs::read_dir(path).expect("a directory") {
            found.extend(rights(&entry.expect("an entry").path()));
        }
    }
    found
}

pub fn listener() -> SocketAddr {
    LISTENER.parse().expect("an address")
}
