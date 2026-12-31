//! # Sōzu acme connector
//!
//! Obtains certificates from an ACME server (RFC 8555), renews them, and loads them into
//! Sōzu over its command socket. It answers the DNS-01 challenge, through a name server
//! that takes dynamic updates (RFC 2136).
//!
//! The library target exists so `crates/bin/` can run the connector from the `sozu`
//! binary behind a compile-time feature while staying free of `async fn`: [`run`] is
//! blocking and builds its own tokio runtime. The standalone `sozu-acme-connector` binary
//! calls it too.

pub mod svc;

use std::{future::Future, path::PathBuf, pin::pin};

use tokio::{
    signal::unix::{SignalKind, signal},
    sync::watch,
};
use tracing::{error, info};

use crate::svc::{
    acme::{self, Acme},
    config::{self, ConnectorConfiguration},
    http,
    issuer::Issuer,
    loader::{self, Loader},
    logging::{self, Output},
    provider::{self, rfc2136::Rfc2136},
    store::{self, Store},
};

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to load configuration, {0}")]
    Configuration(config::Error),
    #[error("failed to initialize the logging system, {0}")]
    Logging(logging::Error),
    #[error("failed to create handler on termination signal, {0}")]
    Termination(std::io::Error),
    #[error("failed to build the tokio runtime, {0}")]
    Runtime(std::io::Error),
    #[error(
        "the terms of service of the ACME server are not accepted: \
         read them, then set `acme.accept-terms-of-service` to true"
    )]
    TermsOfService,
    #[error("failed to open the state directory, {0}")]
    Store(store::Error),
    #[error("failed to set up the changes of the DNS, {0}")]
    Provider(provider::Error),
    #[error("failed to set up the ACME client, {0}")]
    Acme(acme::Error),
    #[error("failed to set up the connection to Sōzu, {0}")]
    Loader(loader::Error),
    #[error("failed to serve http server, {0}")]
    HttpServer(http::Error),
}

// -----------------------------------------------------------------------------
// Termination

/// What resolves once the process receives SIGINT (Ctrl-C) or SIGTERM (what
/// `systemctl stop` sends), so that both take the graceful exit path.
fn terminated() -> std::io::Result<impl Future<Output = ()>> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;

    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    })
}

// -----------------------------------------------------------------------------
// Entry point

/// Blocking entry point of the connector: keep every certificate of the configuration
/// valid, and loaded into Sōzu.
///
/// Owns its tokio runtime, so a caller that must stay free of `async fn`, as
/// `crates/bin/`, only parses arguments and calls this. `output` is what differs between
/// the two callers: `sozu` has a logger, the standalone binary none of its own.
pub fn run(config_path: Option<PathBuf>, output: Output) -> Result<(), Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Runtime)?
        .block_on(async {
            let config = match config_path {
                Some(path) => ConnectorConfiguration::try_from(path),
                None => ConnectorConfiguration::try_new(),
            }
            .map_err(Error::Configuration)?;
            let _guard =
                logging::start(output, config.sentry.to_owned()).map_err(Error::Logging)?;

            let result = match terminated() {
                Ok(stop) => serve(config, stop).await,
                Err(err) => Err(Error::Termination(err)),
            };
            if let Err(err) = result {
                error!(
                    error = err.to_string(),
                    "Could not execute {} properly",
                    env!("CARGO_PKG_NAME")
                );
                return Err(err);
            }

            info!("Gracefully halted {}!", env!("CARGO_PKG_NAME"));
            Ok(())
        })
}

/// Run the connector until `stop` resolves, or until it cannot go on. The order in
/// progress removes its DNS records before this returns.
pub async fn serve(
    config: ConnectorConfiguration,
    stop: impl Future<Output = ()>,
) -> Result<(), Error> {
    if !config.acme.accept_terms_of_service {
        return Err(Error::TermsOfService);
    }

    // What the configuration got wrong is found here, and not by the first order.
    let store =
        Store::open(&config.state_directory, &config.acme.directory_url).map_err(Error::Store)?;
    let loader = Loader::try_new(&config, store.to_owned())
        .await
        .map_err(Error::Loader)?;
    let provider =
        Rfc2136::try_new(&config.dns.rfc2136).map_err(|err| Error::Provider(err.into()))?;
    let acme = Acme::try_new(&config, Box::new(provider), store.to_owned()).map_err(Error::Acme)?;
    let issuer = Issuer::new(&config, acme, store);
    let listener = http::bind(&config).await.map_err(Error::HttpServer)?;

    let certificates = issuer.certificates();
    let (stopping, stopped) = watch::channel(false);
    let mut issuer = pin!(issuer.run(stopped));
    let result = tokio::select! {
        () = stop => Ok(()),
        // It only ends once `stopping` says so.
        () = &mut issuer => return Ok(()),
        result = loader.run(certificates) => result.map(|never| match never {}).map_err(Error::Loader),
        result = http::serve(listener) => result.map_err(Error::HttpServer),
    };

    stopping.send_replace(true);
    issuer.await;
    result
}
