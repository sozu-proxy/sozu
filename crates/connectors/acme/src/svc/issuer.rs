//! # Issuer module
//!
//! This module keeps every certificate of the configuration valid: it orders those that
//! are missing or due, and publishes what [`crate::svc::loader`] gives to Sōzu

use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime},
};

use prometheus::{IntCounterVec, IntGaugeVec, register_int_counter_vec, register_int_gauge_vec};
use tokio::{sync::watch, time::sleep};
use tracing::{error, info, warn};

use crate::svc::{
    acme::{self, Acme},
    certificate::Certificate,
    config::{CertificateConfiguration, ConnectorConfiguration},
    schedule::{self, Failures, Step},
    store::{self, Store},
};

/// The longest sleep between two looks at the clock. A timer does not see a machine that
/// was suspended, nor a clock that was set.
const LONGEST_SLEEP: Duration = Duration::from_secs(60);

// -----------------------------------------------------------------------------
// Telemetry

static ORDERS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "proxy_manager_acme_orders",
        "Number of certificates ordered from the ACME server",
        &["outcome"]
    )
    .expect("'proxy_manager_acme_orders' to not be already registered")
});

/// The `name` label is one of the configuration.
static NOT_AFTER: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "proxy_manager_acme_certificate_not_after",
        "End of the certificate, in seconds since the Unix epoch",
        &["name"]
    )
    .expect("'proxy_manager_acme_certificate_not_after' to not be already registered")
});

// -----------------------------------------------------------------------------
// Issuer

/// The certificates to load into Sōzu, by their name in the configuration.
pub type Certificates = BTreeMap<String, ToLoad>;

/// What to load into Sōzu for one certificate of the configuration.
#[derive(Clone)]
pub struct ToLoad {
    /// The last one that was obtained
    pub certificate: Arc<Certificate>,
    /// The one that Sōzu accepted before, for when it refuses `certificate`
    pub former: Option<Arc<Certificate>>,
}

/// A certificate of the configuration.
struct Entry {
    config: CertificateConfiguration,
    /// It stays until another certificate is obtained.
    to_load: Option<ToLoad>,
    failures: Failures,
}

impl Entry {
    fn next(&mut self, now: SystemTime) -> Step {
        // The one of a former configuration is served while the new one is ordered.
        let held = self
            .to_load
            .as_ref()
            .map(|to_load| &to_load.certificate)
            .filter(|certificate| certificate.covers(&self.config.domains));
        schedule::next(
            now,
            held.map(|certificate| &certificate.validity),
            &mut self.failures,
        )
    }
}

pub struct Issuer {
    acme: Acme,
    store: Store,
    entries: Vec<Entry>,
    published: watch::Sender<Certificates>,
}

impl Issuer {
    /// Read the certificates of the state directory. The ones that are still valid are
    /// published at once: they need no order.
    pub fn new(config: &ConnectorConfiguration, acme: Acme, store: Store) -> Self {
        let now = SystemTime::now();
        let entries = config
            .certificates
            .iter()
            .map(|config| {
                let accepted = usable(&config.name, store.accepted(&config.name), now);
                let to_load = match usable(&config.name, store.obtained(&config.name), now) {
                    Some(certificate) => Some(ToLoad {
                        certificate,
                        former: accepted,
                    }),
                    None => accepted.map(|certificate| ToLoad {
                        certificate,
                        former: None,
                    }),
                };
                Entry {
                    config: config.to_owned(),
                    to_load,
                    failures: Failures::default(),
                }
            })
            .collect();

        let issuer = Self {
            acme,
            store,
            entries,
            published: watch::Sender::default(),
        };
        issuer.publish();
        issuer
    }

    /// The certificates to load into Sōzu, now and after each order.
    pub fn certificates(&self) -> watch::Receiver<Certificates> {
        self.published.subscribe()
    }

    fn publish(&self) {
        let certificates: Certificates = self
            .entries
            .iter()
            .filter_map(|entry| Some((entry.config.name.to_owned(), entry.to_load.to_owned()?)))
            .collect();
        for (name, ToLoad { certificate, .. }) in &certificates {
            let not_after = certificate
                .validity
                .not_after
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default();
            NOT_AFTER
                .with_label_values(&[name])
                .set(not_after.as_secs().try_into().unwrap_or(i64::MAX));
        }
        self.published.send_replace(certificates);
    }

    /// Order the certificates when they are due, one at a time, until `stopped` holds
    /// `true`. Do not drop it before: an order in progress has records to remove.
    pub async fn run(mut self, mut stopped: watch::Receiver<bool>) {
        while !*stopped.borrow() {
            let mut longest = LONGEST_SLEEP;
            for index in 0..self.entries.len() {
                match self.entries[index].next(SystemTime::now()) {
                    Step::Wait(delay) => longest = longest.min(delay),
                    Step::Order => {
                        self.order(index, &mut stopped).await;
                        // Look again at the ones before: the order took time.
                        longest = Duration::ZERO;
                    }
                }
                if *stopped.borrow() {
                    return;
                }
            }

            tokio::select! {
                () = sleep(longest) => {}
                _ = stopped.wait_for(|stopped| *stopped) => {}
            }
        }
    }

    /// Order a certificate, and publish it. One that cannot be obtained leaves the former
    /// one in place.
    async fn order(&mut self, index: usize, stopped: &mut watch::Receiver<bool>) {
        let entry = &mut self.entries[index];
        let CertificateConfiguration { name, domains } = &entry.config;
        let renewed = entry.to_load.is_some();
        info!(
            name = name,
            domains = domains.join(", "),
            renewed = renewed,
            "Order a certificate"
        );

        let (bundle, certificate) = match self.acme.obtain(domains, stopped).await {
            Ok(obtained) => obtained,
            Err(failure) if matches!(failure.error, acme::Error::Stopped) => {
                info!(name = name, "Gave up the order of a certificate to stop");
                return;
            }
            Err(failure) => {
                ORDERS.with_label_values(&["failure"]).inc();
                let delay = entry.failures.record(
                    SystemTime::now(),
                    rand::random::<f64>(),
                    failure.retry_after,
                );
                error!(
                    name = name,
                    domains = domains.join(", "),
                    error = failure.error.to_string(),
                    failures = entry.failures.count(),
                    kept = renewed,
                    retry_in_seconds = delay.as_secs(),
                    "Could not obtain a certificate"
                );
                return;
            }
        };
        ORDERS.with_label_values(&["success"]).inc();
        info!(
            name = name,
            fingerprint = certificate.fingerprint.to_string(),
            not_after = httpdate::fmt_http_date(certificate.validity.not_after),
            "Obtained a certificate"
        );

        // The new certificate is used even if it cannot be written: another order would not
        // find more space on the disk.
        if let Err(err) = self.store.save_certificate(name, &bundle) {
            error!(
                name = name,
                error = err.to_string(),
                "Could not write a certificate: the connector orders another one when it restarts"
            );
        }

        entry.failures = Failures::default();
        let now = SystemTime::now();
        if certificate.validity.renewal() <= now {
            // The clock of this machine is wrong, or the one of the ACME server: do not
            // order again and again.
            let delay = entry.failures.record(now, 1.0, None);
            warn!(
                name = name,
                retry_in_seconds = delay.as_secs(),
                "The new certificate is already due for renewal, check the clock of this machine"
            );
        }
        // Not always the last one that was obtained: Sōzu can have refused it.
        let accepted = self.store.accepted(name).ok().flatten();
        entry.to_load = Some(ToLoad {
            certificate: Arc::new(certificate),
            former: accepted
                .filter(|accepted| !accepted.validity.is_over(now))
                .map(Arc::new),
        });
        self.publish();
    }
}

// -----------------------------------------------------------------------------
// Helpers

/// What the state directory has for `name`, unless it is over or cannot be used. One file
/// that is damaged costs one order, and nothing to the other certificates.
fn usable(
    name: &str,
    read: Result<Option<Certificate>, store::Error>,
    now: SystemTime,
) -> Option<Arc<Certificate>> {
    match read {
        Ok(Some(certificate)) if certificate.validity.is_over(now) => {
            warn!(name = name, "A certificate of the state directory is over");
            None
        }
        Ok(Some(certificate)) => {
            info!(
                name = name,
                fingerprint = certificate.fingerprint.to_string(),
                "Read a certificate from the state directory"
            );
            Some(Arc::new(certificate))
        }
        Ok(None) => None,
        Err(err) => {
            error!(
                name = name,
                error = err.to_string(),
                "Could not use a certificate of the state directory"
            );
            None
        }
    }
}
