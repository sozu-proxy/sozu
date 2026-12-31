//! # Acme module
//!
//! This module obtains a certificate from an ACME server (RFC 8555) with the DNS-01
//! challenge

use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    HeaderMap, Request, Response, StatusCode,
    body::Bytes,
    header::{HeaderValue, RETRY_AFTER, USER_AGENT},
};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use instant_acme::{
    Account, AuthorizationStatus, BodyWrapper, BytesResponse, ChallengeType, HttpClient,
    Identifier, NewAccount, NewOrder, Order, OrderStatus, Problem, RetryPolicy,
};
use rcgen::{CertificateParams, DistinguishedName, KeyPair};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{
        CertificateDer,
        pem::{self, PemObject},
    },
};
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use tracing::{debug, error, info};

use crate::svc::{
    certificate::{self, Certificate},
    config::{self, ConnectorConfiguration},
    provider::{self, Provider, TxtRecord},
    store::{self, Store},
    with_causes,
};

/// How long the ACME server can take to answer one request.
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
/// The longest answer of the ACME server that is read. A chain is a few kilobytes.
const ANSWER_LIMIT: usize = 1024 * 1024;
/// How long an order can take, without the propagation of the records.
const ORDER_LIMIT: Duration = Duration::from_secs(10 * 60);
/// How long the removal of all the records of an order can take.
const REMOVAL_LIMIT: Duration = Duration::from_secs(60);
/// When to ask the ACME server whether it is done, unless it says when.
const POLLING: RetryPolicy = RetryPolicy::new()
    .initial_delay(Duration::from_millis(500))
    .backoff(1.5)
    .timeout(Duration::from_secs(180));

// -----------------------------------------------------------------------------
// Error

/// No variant holds a private key: the ones of [`instant_acme`] that are about a key only
/// say that there was a problem.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to set up TLS for the ACME server, {0}")]
    Tls(rustls::Error),
    #[error("failed to read the authorities of `acme.ca-file` at '{0}', {1}")]
    ReadAuthorities(PathBuf, pem::Error),
    #[error("this system has no authority to check the ACME server with, set `acme.ca-file`")]
    NoAuthority,
    #[error("failed to {}, {}", .0, with_causes(.1))]
    Request(&'static str, instant_acme::Error),
    /// Each domain, and what the ACME server has against it
    #[error("the ACME server did not validate {}", .0.join("; "))]
    NotValidated(Vec<String>),
    #[error("the ACME server has no DNS-01 challenge for '{0}'")]
    NoChallenge(String),
    /// Its record could be the one of any name of the zone.
    #[error("the ACME server asks for a record for '{0}', which is not in the order")]
    NotOrdered(String),
    #[error("failed to add the record of '{0}', {1}")]
    Present(String, provider::Error),
    #[error("{0}")]
    Store(#[from] store::Error),
    #[error("failed to create the private key of the certificate, {0}")]
    CreateKey(rcgen::Error),
    #[error("the ACME server gave a certificate that cannot be used, {0}")]
    Certificate(#[from] certificate::Error),
    #[error("the ACME server gave a certificate that does not have every domain")]
    MissingDomain,
    #[error("the order was not over after {0:?}")]
    TooLong(Duration),
    #[error("the connector stops")]
    Stopped,
}

/// An order that did not give a certificate.
#[derive(Debug)]
pub struct Failure {
    pub error: Error,
    /// When the ACME server accepts another order, if it said so
    pub retry_after: Option<SystemTime>,
}

// -----------------------------------------------------------------------------
// Acme

/// An ACME server, the account there and what answers its challenges.
pub struct Acme {
    config: config::Acme,
    propagation_delay: Duration,
    http: Http,
    provider: Box<dyn Provider>,
    store: Store,
    /// Read or created by the first order
    account: Option<Account>,
}

impl Acme {
    /// Nothing is sent before the first order.
    pub fn try_new(
        config: &ConnectorConfiguration,
        provider: Box<dyn Provider>,
        store: Store,
    ) -> Result<Self, Error> {
        debug_assert!(
            config.acme.accept_terms_of_service,
            "`serve` refuses to start otherwise"
        );
        // The first order can be two months away. The certificates of the state directory
        // do not need the account.
        if let Err(err) = store.account() {
            error!(
                error = err.to_string(),
                "Could not read the ACME account: every order fails until its file is repaired or removed"
            );
        }
        Ok(Self {
            config: config.acme.to_owned(),
            propagation_delay: Duration::from_secs(config.dns.propagation_delay),
            http: Http::try_new(config.acme.ca_file.as_ref())?,
            provider,
            store,
            account: None,
        })
    }

    /// Order a certificate for `domains`, and return it with its text for
    /// [`Store::save_certificate`].
    ///
    /// The order ends early when `stopped` holds `true`. Whatever its end, the records
    /// that it added are removed before this returns: do not drop it before.
    pub async fn obtain(
        &mut self,
        domains: &[String],
        stopped: &mut watch::Receiver<bool>,
    ) -> Result<(String, Certificate), Failure> {
        debug_assert!(!domains.is_empty(), "a certificate has a domain");
        self.http.forget_retry_after();

        let limit = self.propagation_delay + ORDER_LIMIT;
        let mut presented = Vec::new();
        let outcome = tokio::select! {
            outcome = timeout(limit, self.order(domains, &mut presented)) => {
                outcome.unwrap_or(Err(Error::TooLong(limit)))
            }
            _ = stopped.wait_for(|stopped| *stopped) => Err(Error::Stopped),
        };
        self.remove(&presented).await;

        outcome.map_err(|error| Failure {
            retry_after: match &error {
                Error::Request(_, instant_acme::Error::Timeout(Some(time))) => {
                    Some(SystemTime::now() + time.saturating_duration_since(Instant::now()))
                }
                _ => self.http.retry_after(),
            },
            error,
        })
    }

    /// The order itself. Each record is in `presented` before it is added: an update
    /// whose answer is lost may have been done.
    async fn order(
        &mut self,
        domains: &[String],
        presented: &mut Vec<TxtRecord>,
    ) -> Result<(String, Certificate), Error> {
        let account = self.account().await?;

        let identifiers: Vec<_> = domains.iter().cloned().map(Identifier::Dns).collect();
        let mut request = NewOrder::new(&identifiers);
        if let Some(profile) = &self.config.profile {
            request = request.profile(profile);
        }
        let mut order = account
            .new_order(&request)
            .await
            .map_err(|err| Error::Request("create the order", err))?;
        debug!(url = order.url(), "Created an order");

        self.present(&mut order, domains, presented).await?;
        if !presented.is_empty() {
            debug!(
                delay = format!("{:?}", self.propagation_delay),
                "Wait for the records to reach every name server"
            );
            sleep(self.propagation_delay).await;
        }
        answer(&mut order).await?;

        let key = KeyPair::generate().map_err(Error::CreateKey)?;
        let csr = CertificateParams::new(domains)
            .and_then(|mut params| {
                // Every domain is an alternative name, and nothing reads the subject.
                params.distinguished_name = DistinguishedName::new();
                params.serialize_request(&key)
            })
            .map_err(Error::CreateKey)?;
        order
            .finalize_csr(csr.der())
            .await
            .map_err(|err| Error::Request("finalize the order", err))?;
        let chain = order
            .poll_certificate(&POLLING)
            .await
            .map_err(|err| Error::Request("get the certificate", err))?;

        let bundle = Certificate::bundle(&key.serialize_pem(), &chain);
        let certificate = Certificate::parse(&bundle)?;
        if !certificate.covers(domains) {
            return Err(Error::MissingDomain);
        }
        Ok((bundle, certificate))
    }

    /// The account of this connector: the one in the state directory, or a new one, which
    /// is written there before anything is ordered with it.
    async fn account(&mut self) -> Result<Account, Error> {
        if let Some(account) = &self.account {
            return Ok(account.to_owned());
        }

        let builder = Account::builder_with_http(Box::new(self.http.to_owned()));
        let account = match self.store.account()? {
            Some(credentials) => builder
                .from_credentials(credentials)
                .await
                .map_err(|err| Error::Request("use the ACME account", err))?,
            None => {
                let contacts: Vec<_> = self.config.contacts.iter().map(String::as_str).collect();
                let (account, credentials) = builder
                    .create(
                        &NewAccount {
                            contact: &contacts,
                            terms_of_service_agreed: self.config.accept_terms_of_service,
                            only_return_existing: false,
                        },
                        self.config.directory_url.to_owned(),
                        None,
                    )
                    .await
                    .map_err(|err| Error::Request("create the ACME account", err))?;
                self.store.save_account(&credentials)?;
                info!(id = account.id(), "Created an ACME account");
                account
            }
        };
        Ok(self.account.insert(account).to_owned())
    }

    /// Add the record of every domain that the ACME server has not validated yet. The name
    /// of a record comes from `domains`, and never from the ACME server.
    async fn present(
        &self,
        order: &mut Order,
        domains: &[String],
        presented: &mut Vec<TxtRecord>,
    ) -> Result<(), Error> {
        let mut authorizations = order.authorizations();
        while let Some(authorization) = authorizations.next().await {
            let mut authorization =
                authorization.map_err(|err| Error::Request("read an authorization", err))?;
            let shown = authorization.identifier().to_string();
            // The name without `*.`: two domains can have the same one.
            let Some(domain) = domains
                .iter()
                .map(|domain| domain.strip_prefix("*.").unwrap_or(domain))
                .find(|domain| match authorization.identifier().identifier {
                    Identifier::Dns(name) => name.eq_ignore_ascii_case(domain),
                    _ => false,
                })
            else {
                return Err(Error::NotOrdered(shown));
            };
            match authorization.status {
                AuthorizationStatus::Pending => {}
                // From an earlier order.
                AuthorizationStatus::Valid => continue,
                status => return Err(Error::NotValidated(vec![format!("'{shown}': {status:?}")])),
            }

            let challenge = authorization
                .challenge(ChallengeType::Dns01)
                .ok_or_else(|| Error::NoChallenge(shown.to_owned()))?;
            let record = TxtRecord::new(domain, challenge.key_authorization().dns_value());

            presented.push(record.to_owned());
            if let Err(err) = self.provider.present(&record).await {
                if err.is_refusal() {
                    presented.pop();
                }
                return Err(Error::Present(shown, err));
            }
        }
        Ok(())
    }

    /// Remove the records of an order. One that stays harms nothing, but an operator who
    /// finds it wants to know where it comes from.
    async fn remove(&self, presented: &[TxtRecord]) {
        let removal = async {
            for record in presented {
                if let Err(err) = self.provider.remove(record).await {
                    error!(
                        record = record.name,
                        error = with_causes(&err),
                        "Could not remove the record of a challenge"
                    );
                }
            }
        };
        if timeout(REMOVAL_LIMIT, removal).await.is_err() {
            error!(
                records = presented.len(),
                "Could not remove the records of an order in time"
            );
        }
    }
}

// -----------------------------------------------------------------------------
// Helpers

/// Tell the ACME server to look at the records, and wait for its verdict.
async fn answer(order: &mut Order) -> Result<(), Error> {
    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let mut authorization =
            authorization.map_err(|err| Error::Request("read an authorization", err))?;
        if authorization.status != AuthorizationStatus::Pending {
            continue;
        }
        let shown = authorization.identifier().to_string();
        let answered = match authorization.challenge(ChallengeType::Dns01) {
            Some(mut challenge) => challenge.set_ready().await,
            None => return Err(Error::NoChallenge(shown)),
        };
        answered.map_err(|err| match err {
            // The server can give its verdict at once.
            instant_acme::Error::Api(problem) => {
                Error::NotValidated(vec![format!("'{shown}': {problem}")])
            }
            err => Error::Request("answer a challenge", err),
        })?;
    }

    let failure = match order.poll_ready(&POLLING).await {
        Ok(OrderStatus::Ready) => return Ok(()),
        Ok(status) => Error::NotValidated(vec![format!("the order, which is {status:?}")]),
        Err(err) => Error::Request("validate the domains", err),
    };
    // The order says that a domain is not validated, its authorization says why.
    let causes = refusals(order).await;
    Err(if causes.is_empty() {
        failure
    } else {
        Error::NotValidated(causes)
    })
}

/// Each domain that the ACME server refused to validate, with its reason.
async fn refusals(order: &mut Order) -> Vec<String> {
    let mut causes = Vec::new();
    let mut authorizations = order.authorizations();
    while let Some(Ok(mut authorization)) = authorizations.next().await {
        if authorization.refresh().await.is_err()
            || authorization.status != AuthorizationStatus::Invalid
        {
            continue;
        }
        let problem = authorization
            .challenges
            .iter()
            .find_map(|challenge| challenge.error.as_ref())
            .map_or_else(|| "no reason given".to_owned(), Problem::to_string);
        causes.push(format!("'{}': {problem}", authorization.identifier()));
    }
    causes
}

// -----------------------------------------------------------------------------
// Http

/// The HTTPS client of [`instant_acme`], with what its own does not have: a limit on the
/// time and on the size of an answer, `Retry-After` on a refusal, and aws-lc-rs whatever
/// the other crates of the program choose.
#[derive(Clone)]
struct Http {
    client: Client<HttpsConnector<HttpConnector>, BodyWrapper<Bytes>>,
    /// When the ACME server accepts requests again, from its last refusal
    retry_after: Arc<Mutex<Option<SystemTime>>>,
}

impl Http {
    fn try_new(ca_file: Option<&PathBuf>) -> Result<Self, Error> {
        let mut roots = RootCertStore::empty();
        match ca_file {
            Some(path) => {
                let failed = |err| Error::ReadAuthorities(path.to_owned(), err);
                for certificate in CertificateDer::pem_file_iter(path).map_err(failed)? {
                    roots
                        .add(certificate.map_err(failed)?)
                        .map_err(Error::Tls)?;
                }
            }
            None => {
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            }
        }
        if roots.is_empty() {
            return Err(Error::NoAuthority);
        }

        // Not the provider of the process: `sozu` can have several, and rustls panics
        // when it has to choose.
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(Error::Tls)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_only()
            .enable_http1()
            .build();
        Ok(Self {
            client: Client::builder(TokioExecutor::new()).build(connector),
            retry_after: Arc::default(),
        })
    }

    fn retry_after(&self) -> Option<SystemTime> {
        *self
            .retry_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn set_retry_after(&self, time: Option<SystemTime>) {
        *self
            .retry_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = time;
    }

    fn forget_retry_after(&self) {
        self.set_retry_after(None);
    }

    async fn exchange(
        &self,
        mut request: Request<BodyWrapper<Bytes>>,
    ) -> Result<BytesResponse, instant_acme::Error> {
        // RFC 8555 section 6.1.
        request.headers_mut().insert(
            USER_AGENT,
            HeaderValue::from_static(concat!(
                env!("CARGO_PKG_NAME"),
                "/",
                env!("CARGO_PKG_VERSION")
            )),
        );
        let answer = self
            .client
            .request(request)
            .await
            .map_err(|err| instant_acme::Error::Other(err.into()))?;

        let (mut parts, body) = answer.into_parts();
        let retry_after = retry_after(&parts.headers, SystemTime::now());
        if retry_after.is_none() {
            // `instant_acme` reads it too, and panics on a time that is out of range.
            parts.headers.remove(RETRY_AFTER);
        }
        let body = Limited::new(body, ANSWER_LIMIT)
            .collect()
            .await
            .map_err(instant_acme::Error::Other)?
            .to_bytes();
        if !parts.status.is_success() {
            self.set_retry_after(retry_after);
            // The page of a proxy, for example: the error would be about its JSON.
            if serde_json::from_slice::<Problem>(&body).is_err() {
                return Err(instant_acme::Error::Other(
                    UnexpectedStatus(parts.status).into(),
                ));
            }
        }
        Ok(Response::from_parts(parts, Full::new(body)).into())
    }
}

#[derive(thiserror::Error, Debug)]
#[error("the ACME server answered with the status {0}")]
struct UnexpectedStatus(StatusCode);

#[derive(thiserror::Error, Debug)]
#[error("the ACME server did not answer within {REQUEST_LIMIT:?}")]
struct NoAnswer;

impl HttpClient for Http {
    fn request(
        &self,
        request: Request<BodyWrapper<Bytes>>,
    ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, instant_acme::Error>> + Send>> {
        let http = self.to_owned();
        Box::pin(async move {
            timeout(REQUEST_LIMIT, http.exchange(request))
                .await
                .unwrap_or_else(|_| Err(instant_acme::Error::Other(NoAnswer.into())))
        })
    }
}

/// The time of a `Retry-After`, a number of seconds or a date (RFC 9110 section 10.2.3).
/// A number that is over [`u32::MAX`], 136 years, says nothing.
fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<SystemTime> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    match value.parse::<u32>() {
        Ok(seconds) => now.checked_add(Duration::from_secs(seconds.into())),
        Err(_) => httpdate::parse_http_date(value).ok(),
    }
}

// -----------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_is_a_number_of_seconds_or_a_date() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777);
        let read = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(RETRY_AFTER, HeaderValue::from_str(value).expect("a value"));
            retry_after(&headers, now)
        };

        assert_eq!(retry_after(&HeaderMap::new(), now), None);
        assert_eq!(read("120"), Some(now + Duration::from_secs(120)));
        assert_eq!(read("Sun, 06 Nov 1994 08:49:37 GMT"), Some(now));
        assert_eq!(read("soon"), None);
        assert_eq!(read("-1"), None);
        assert_eq!(read(&u64::MAX.to_string()), None, "a time out of range");
        // The last second that a clock of Linux has.
        assert_eq!(read(&(i64::MAX as u64 - 784_111_777).to_string()), None);
    }

    #[test]
    fn a_file_without_an_authority_is_refused() {
        let directory = tempfile::tempdir().expect("a directory");
        let path = directory.path().join("ca.pem");

        assert!(matches!(
            Http::try_new(Some(&path)),
            Err(Error::ReadAuthorities(..))
        ));
        std::fs::write(&path, "").expect("to write");
        assert!(matches!(
            Http::try_new(Some(&path)),
            Err(Error::NoAuthority)
        ));
    }
}
