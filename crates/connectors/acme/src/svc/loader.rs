//! # Loader module
//!
//! This module loads the certificates into Sōzu, with the orders that
//! `sozu-pki-connector` sends

use std::{
    collections::{BTreeMap, HashSet},
    convert::Infallible,
    net::SocketAddr,
    sync::LazyLock,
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
        command::{AddCertificate, RemoveCertificate, ReplaceCertificate, request::RequestType},
        display::format_request_type,
    },
};
use tokio::{
    sync::watch,
    time::{MissedTickBehavior, interval},
};
use tracing::{debug, error, info};

use crate::svc::{
    certificate::Certificate,
    config::ConnectorConfiguration,
    issuer::{Certificates, ToLoad},
    store::Store,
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
    #[error("failed to send request to update Sōzu certificate, {0}")]
    Send(sozu_client::Error),
    /// Boxed, as `Error::CanonicalizeSocket`: the error of the configuration is large
    /// (`clippy::result_large_err`).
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
// Loader

pub struct Loader {
    /// The HTTPS listener that serves the certificates
    listener: SocketAddr,
    /// How long to wait between two checks
    interval: Duration,
    /// How to connect to Sōzu's command socket
    opts: ConnectionProperties,
    client: Client,
    /// Where a certificate that Sōzu accepted takes the place of the former one
    store: Store,
    /// Connection to the Sōzu that holds `accepted`
    lifeline: Option<Lifeline>,
    /// What the running Sōzu accepted, by the name of the certificate
    accepted: BTreeMap<String, Fingerprint>,
    /// What this connector does not serve any more and Sōzu may still hold: a previous
    /// run of Sōzu accepted it, and the current one may have loaded a saved state
    inherited: HashSet<Fingerprint>,
}

impl Loader {
    pub async fn try_new(config: &ConnectorConfiguration, store: Store) -> Result<Self, Error> {
        let path = &config.sozu.configuration;
        info!(path = path.display().to_string(), "Load Sōzu configuration");
        let sozu_config = sozu_client::config::try_from(path)
            .map_err(|error| Error::SozuConfiguration(Box::new(error)))?;

        let mut opts = ConnectionProperties::from(&sozu_config);
        if opts.socket.is_relative() {
            opts.socket = canonicalize_command_socket(path, &sozu_config)
                .map_err(|error| Error::CanonicalizeSocket(Box::new(error)))?;
        }
        let client = Client::try_new(opts.to_owned())
            .await
            .map_err(Error::CreateClient)?;

        Ok(Self {
            listener: config.sozu.listener,
            interval: Duration::from_millis(config.interval.get()),
            opts,
            client,
            store,
            lifeline: None,
            accepted: BTreeMap::new(),
            inherited: HashSet::new(),
        })
    }

    /// Give `certificates` to Sōzu when they change, and at each interval what it refused
    /// or lost with a restart.
    pub async fn run(
        mut self,
        mut certificates: watch::Receiver<Certificates>,
    ) -> Result<Infallible, Error> {
        let mut ticker = interval(self.interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                // The sender only goes with the connector.
                Ok(()) = certificates.changed() => {}
            }
            let wanted = certificates.borrow_and_update().to_owned();
            if let Err(err) = self.load(&wanted).await {
                error!(
                    error = err.to_string(),
                    "Could not load the certificates into Sōzu"
                );
            }
        }
    }

    /// Send to Sōzu what it does not have. What it refuses is sent again by the next
    /// call, and meanwhile Sōzu gets the certificate that it accepted before.
    async fn load(&mut self, wanted: &Certificates) -> Result<(), Error> {
        self.follow_restarts().await?;

        let mut complete = true;
        for (name, to_load) in wanted {
            let ToLoad {
                certificate,
                former,
            } = to_load;
            let accepted = self.accepted.get(name);
            if accepted == Some(&certificate.fingerprint) {
                continue;
            }
            let request = message(self.listener, certificate, accepted);
            let mut is_loaded = self.send(name, request).await?;
            if !is_loaded && let Some(replaced) = self.accepted.remove(name) {
                // Sōzu replaces nothing on a listener that holds no certificate, and
                // another client may have removed the last one.
                self.inherited.insert(replaced);
                let addition = message(self.listener, certificate, None);
                is_loaded = self.send(name, addition).await?;
            }
            if is_loaded {
                info!(
                    name = name,
                    fingerprint = certificate.fingerprint.to_string(),
                    "Loaded a certificate into Sōzu"
                );
                self.accepted
                    .insert(name.to_owned(), certificate.fingerprint.to_owned());
                if let Err(err) = self.store.accept(name, &certificate.fingerprint) {
                    error!(
                        name = name,
                        error = err.to_string(),
                        "Could not put a certificate in the place of the former one"
                    );
                }
                continue;
            }

            complete = false;
            if let Some(former) = former
                && self
                    .send(name, message(self.listener, former, None))
                    .await?
            {
                info!(
                    name = name,
                    fingerprint = former.fingerprint.to_string(),
                    "Loaded the former certificate into Sōzu, which refuses the new one"
                );
                self.accepted
                    .insert(name.to_owned(), former.fingerprint.to_owned());
            }
        }

        // Last, so that no domain is without a certificate meanwhile.
        if complete {
            self.remove_inherited().await?;
        }
        Ok(())
    }

    /// Forget what Sōzu accepted if it is not the Sōzu that runs now, so that this call
    /// sends every certificate.
    async fn follow_restarts(&mut self) -> Result<(), Error> {
        if self.lifeline.as_ref().is_some_and(Lifeline::is_open) {
            return Ok(());
        }
        self.lifeline = None;
        self.lifeline = Some(Lifeline::open(&self.opts.socket).await?);

        // The pool may hold connections to the previous Sōzu.
        self.client = Client::try_new(self.opts.to_owned())
            .await
            .map_err(Error::CreateClient)?;

        if !self.accepted.is_empty() {
            info!(
                number = self.accepted.len(),
                "Sōzu restarted, send every certificate again"
            );
            self.inherited
                .extend(std::mem::take(&mut self.accepted).into_values());
        }
        Ok(())
    }

    /// Sōzu accepts to remove a certificate that it does not have.
    async fn remove_inherited(&mut self) -> Result<(), Error> {
        self.inherited
            .retain(|former| !self.accepted.values().any(|served| served == former));
        for fingerprint in self.inherited.clone() {
            let request = RequestType::RemoveCertificate(RemoveCertificate {
                address: self.listener.into(),
                fingerprint: fingerprint.to_string(),
            });
            if self.send("a former certificate", request).await? {
                self.inherited.remove(&fingerprint);
            }
        }
        Ok(())
    }

    /// Send one request, and return whether Sōzu accepted it. An error means that Sōzu
    /// did not answer.
    async fn send(&self, name: &str, request: RequestType) -> Result<bool, Error> {
        let kind = format_request_type(&request).to_owned();
        debug!(name = name, kind = kind, "Send a request to Sōzu");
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
                    name = name,
                    kind = kind,
                    error = err.to_string(),
                    "Sōzu refused a request"
                );
                Ok(false)
            }
            Err(err) => Err(Error::Send(err)),
        }
    }
}

// -----------------------------------------------------------------------------
// Helpers

/// The order that loads a certificate: in place of the one that Sōzu `accepted` under the
/// same name, if there is one.
pub fn message(
    listener: SocketAddr,
    certificate: &Certificate,
    accepted: Option<&Fingerprint>,
) -> RequestType {
    let material = certificate.material.to_owned();
    match accepted {
        None => RequestType::AddCertificate(AddCertificate {
            address: listener.into(),
            certificate: material,
            expired_at: None,
        }),
        Some(accepted) => RequestType::ReplaceCertificate(ReplaceCertificate {
            address: listener.into(),
            new_certificate: material,
            old_fingerprint: accepted.to_string(),
            new_expired_at: None,
        }),
    }
}
