//! # Connector module
//!
//! This module provides a connector that create a consumer and execute

use std::{
    path::PathBuf,
    sync::{Arc, LazyLock},
    time::Duration,
};

use magnetar::{
    proto::{
        pb::command_subscribe::{InitialPosition, SubType},
        IncomingMessage, OperationRetryConfig, TokenAuth,
    },
    runtime_tokio::{ClientError, Consumer},
    PulsarClient, PulsarError,
};
use prometheus::{register_int_counter_vec, IntCounterVec};
use sozu_client::{
    channel::ConnectionProperties, config::canonicalize_command_socket, Client, Sender,
};
use sozu_command_lib::{
    config::Config,
    proto::{
        command::{request::RequestType, Request, WorkerRequest},
        display::format_request_type,
    },
    state::ConfigState,
};
use tempfile::TempDir;
use tokio::{
    fs::File,
    io::{AsyncWriteExt, BufWriter},
    task::{spawn_blocking as blocking, JoinError},
    time::{sleep_until, Instant},
};
use tracing::{debug, error, info, info_span, trace, warn, Instrument};

use crate::svc::{
    config::{ConnectorConfiguration, Retry},
    messaging::message::RequestMessage,
};

// -----------------------------------------------------------------------------
// Telemetry

static REQUEST_EMITTED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "pulsar_connector_request_emitted",
        "Number of request emitted by the pulsar connector",
        &["kind"]
    )
    .expect("'pulsar_connector_request_emitted' to not be already registered")
});

// -----------------------------------------------------------------------------
// ConnectorError

#[derive(thiserror::Error, Debug)]
pub enum ConnectorError {
    #[error("failed to create Sōzu client, {0}")]
    CreateClient(sozu_client::Error),
    #[error("failed to canonicalize path to command socket, {0}")]
    CanonicalizeSocket(Box<sozu_client::config::Error>),
    #[error("failed to create pulsar client, {0}")]
    CreatePulsarClient(PulsarError),
    #[error("failed to create consumer, {0}")]
    CreateConsumer(PulsarError),
    #[error("failed to retrieve hostname to use as consumer name, {0}")]
    Hostname(std::io::Error),
    #[error("failed to consume topic, {0}")]
    Consume(ClientError),
    #[error("failed to send batch message to Sōzu, {0}")]
    Send(sozu_client::Error),
    #[error("failed to spawn task on tokio runtime, {0}")]
    TokioSpawn(JoinError),
    #[error("failed to create temporary directory, {0}")]
    CreateTempDir(std::io::Error),
    #[error("failed to create temporary file, {0}")]
    CreateFile(std::io::Error),
    #[error("failed to serialize request, {0}")]
    Serde(serde_json::Error),
    #[error("failed to write request on writer, {0}")]
    Write(std::io::Error),
    #[error("failed to flush request of writer on disk, {0}")]
    Flush(std::io::Error),
}

impl From<JoinError> for ConnectorError {
    #[tracing::instrument]
    fn from(err: JoinError) -> Self {
        Self::TokioSpawn(err)
    }
}

// -----------------------------------------------------------------------------
// BatchingState

/// State machine for the batching process.
/// Either we receive an incoming request to batch,
/// or we reached a tick and stop receiving, to send a batch
#[derive(Default)]
pub enum BatchingState {
    /// Receiving a request to be added to the batch
    ///
    /// If the payload option is None, it means the stream of messages has ended,
    /// which is normal behaviour
    Receiving(Option<Box<IncomingMessage>>),
    /// Tick has been reached, the batch should be sent
    Ticked,
    /// Waiting for the stream to be connected, once it will be connected using
    /// the [`PularConnector::connect`] method. it will take one of the above values
    #[default]
    WaitingForConnection,
}

// -----------------------------------------------------------------------------
// PulsarConnector

/// A simple connector that consumes Sōzu request messages on a pulsar topic
/// and writes them to a Sōzu instance
pub struct PulsarConnector {
    /// Connector configuration where is store batching-related information
    config: Arc<ConnectorConfiguration>,
    /// Pooled client to Sōzu
    client: Client,
    /// Pulsar consumer
    consumer: Consumer,
    /// A Sōzu state to filter redundant requests.
    ///
    /// In order to deduplicate the requests, we feed them to a Sōzu state,
    /// that will tell us if they are redundant.
    ///
    /// Needed: `ConfigState::dispatch()` in `sozu_command_lib` should return a custom error that we could pattern-match on
    config_state: ConfigState,
    /// Either waiting for a request, receiving one to batch, or a tick is reached
    batching_state: BatchingState,
    /// total number of requests ever received
    ///
    /// May be higher than `requests_sent` because the received requests are
    /// checked for redundancy before batching and sending them to Sōzu.
    requests_received: u64,
    /// Total number of requests ever batched and sent
    requests_sent: u64,
    /// the value of the `requests_sent` counter as the time of the last batch.
    last_sent_idx: u64,
    /// size of the current batch, in bytes
    current_batch_size: u64,
    /// Next tick to respect interval of time between to load state.
    instant: Instant,
    /// the temporary directory in which the batch file will be created
    temp_dir: TempDir,
    /// Path to file that it is used to batch loading of requests
    path: PathBuf,
    /// writes on the batch file
    writer: BufWriter<File>,
}

/// The `[pulsar.retry]` configuration, expressed in milliseconds, mapped onto
/// the knobs `magnetar`'s client builder exposes.
///
/// `pulsar` took all five values in one `ConnectionRetryOptions` struct.
/// `magnetar` splits them: the two backoff bounds and the retry cap belong to
/// `OperationRetryConfig`, while the connection timeout and the keep-alive
/// interval are set directly on the builder. They are gathered here rather than
/// applied inline so that the mapping of every field stays assertable in one
/// unit test, as it was when the client took a single struct.
struct ClientRetryTuning {
    /// `[pulsar.retry] timeout`, onto `ClientBuilder::operation_timeout`.
    operation_timeout: Duration,
    /// `[pulsar.retry] keep-alive`, onto `ClientBuilder::keepalive`.
    keep_alive: Duration,
    /// The backoff bounds and the retry cap, onto `ClientBuilder::operation_retry`.
    operation_retry: OperationRetryConfig,
}

/// Map the `[pulsar.retry]` configuration onto [`ClientRetryTuning`].
fn client_retry_tuning(retry: &Retry) -> ClientRetryTuning {
    ClientRetryTuning {
        operation_timeout: Duration::from_millis(retry.timeout),
        keep_alive: Duration::from_millis(retry.keep_alive),
        operation_retry: OperationRetryConfig {
            initial_backoff: Duration::from_millis(retry.min_backoff_duration),
            max_backoff: Duration::from_millis(retry.max_backoff_duration),
            // `pulsar` took a bare `u32`; `magnetar` takes an `Option<u32>`
            // where `None` means "no count cap". The configuration file has no
            // way to express that, so every value stays a cap, `0` included
            // (which `magnetar` documents as "no retries").
            max_retries: Some(retry.max_retries),
        },
    }
}

impl PulsarConnector {
    #[tracing::instrument(skip_all)]
    pub async fn try_new(
        config: Arc<ConnectorConfiguration>,
        sozu_config: Arc<Config>,
    ) -> Result<Self, ConnectorError> {
        let instant = Instant::now() + Duration::from_secs(config.sozu.batch.max_wait_time);
        let temp_dir = blocking(move || {
            tempfile::Builder::new()
                .prefix(concat!(env!("CARGO_PKG_NAME"), "."))
                .tempdir()
                .map_err(ConnectorError::CreateTempDir)
        })
        .await??;

        let path = temp_dir.path().join("requests-0.json");
        let writer = BufWriter::new(
            File::create(&path)
                .await
                .map_err(ConnectorError::CreateFile)?,
        );

        // ---------------------------------------------------------------------
        // Create Sōzu client
        info!("Create Sōzu client");
        let mut opts = ConnectionProperties::from(&*sozu_config);
        if opts.socket.is_relative() {
            opts.socket = canonicalize_command_socket(&config.sozu.configuration, &sozu_config)
                .map_err(|error| ConnectorError::CanonicalizeSocket(Box::new(error)))?;
        }

        let client = Client::try_new(opts)
            .await
            .map_err(ConnectorError::CreateClient)?;

        // ---------------------------------------------------------------------
        // Create pulsar consumer
        info!("Create pulsar consumer");
        let hostname = hostname::get()
            .map(|str| str.to_string_lossy().to_string())
            .map_err(ConnectorError::Hostname)?;

        let tuning = client_retry_tuning(&config.pulsar.retry);

        let pulsar_client = PulsarClient::builder()
            .service_url(config.pulsar.url.to_owned())
            // Carried over from the `pulsar` client's
            // `with_allow_insecure_connection(true)`: the connector does not
            // verify the broker's certificate chain. Preserved as-is by the
            // port so it stays one behaviour change at a time, but it is worth
            // revisiting separately.
            .tls_allow_insecure_connection(true)
            .auth(Arc::new(TokenAuth::from_string(
                config.pulsar.token.to_owned(),
            )))
            .operation_timeout(tuning.operation_timeout)
            .keepalive(tuning.keep_alive)
            .operation_retry(tuning.operation_retry)
            .build()
            .instrument(info_span!("PulsarClient::builder.build"))
            .await
            .map_err(ConnectorError::CreatePulsarClient)?;

        let consumer = pulsar_client
            .consumer(&config.pulsar.topic)
            .subscription("sozu-pulsar-connector")
            .subscription_type(SubType::Failover)
            .name(hostname)
            .initial_position(InitialPosition::Earliest)
            .read_compacted(false)
            .subscribe()
            .instrument(info_span!("ConsumerBuilder.subscribe"))
            .await
            .map_err(ConnectorError::CreateConsumer)?;

        Ok(Self {
            config,
            client,
            consumer,
            config_state: ConfigState::new(),
            batching_state: BatchingState::default(),
            requests_received: 0,
            requests_sent: 0,
            last_sent_idx: 0,
            current_batch_size: 0,
            instant,
            temp_dir,
            path,
            writer,
        })
    }

    #[tracing::instrument(skip_all)]
    pub fn should_send_batch(&self) -> bool {
        (matches!(self.batching_state, BatchingState::Ticked)
            && self.last_sent_idx != self.requests_sent)
            || self
                .requests_sent
                .is_multiple_of(self.config.sozu.batch.max_requests)
            || self.current_batch_size >= self.config.sozu.batch.max_size
    }

    #[tracing::instrument(skip_all)]
    pub async fn write_request_on_batch_file(
        &mut self,
        request: &Request,
    ) -> Result<(), ConnectorError> {
        if let Some(request_type) = &request.request_type {
            let request_kind = format_request_type(request_type);
            REQUEST_EMITTED.with_label_values(&[request_kind]).inc();
        }

        let worker_request = WorkerRequest {
            id: format!("{}-{}", env!("CARGO_PKG_NAME"), self.requests_sent).to_uppercase(),
            content: request.to_owned(),
        };

        let payload =
            blocking(move || serde_json::to_string(&worker_request).map_err(ConnectorError::Serde))
                .await??;

        self.writer
            .write_all(format!("{payload}\n\0").as_bytes())
            .await
            .map_err(ConnectorError::Write)?;

        self.current_batch_size += (payload.len() + 2) as u64;
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    pub async fn send_batched_requests_to_sozu(&mut self) -> Result<(), ConnectorError> {
        info!(
            requests_received = self.requests_received,
            requests_sent = self.requests_sent,
            path = self.path.display().to_string(),
            "Forward requests to Sōzu"
        );

        self.writer.flush().await.map_err(ConnectorError::Flush)?;

        let request_type = RequestType::LoadState(self.path.to_string_lossy().to_string());

        let request_kind = format_request_type(&request_type);
        REQUEST_EMITTED.with_label_values(&[request_kind]).inc();

        self.client
            .send(request_type)
            .await
            .map_err(ConnectorError::Send)?;

        Ok(())
    }

    #[tracing::instrument(skip_all)]
    pub async fn recreate_batch_file(&mut self) -> Result<(), ConnectorError> {
        self.path = self
            .temp_dir
            .path()
            .join(format!("requests-{}.json", self.requests_sent));

        debug!(
            path = self.path.display().to_string(),
            "Create new batching file"
        );
        self.writer = BufWriter::new(
            File::create(&self.path)
                .await
                .map_err(ConnectorError::CreateFile)?,
        );

        Ok(())
    }

    /// Consume the pulsar topic, batch the requests by writing them in a temporary file
    /// and periodically tell Sōzu to load this file as state
    #[tracing::instrument(skip_all)]
    pub async fn connect(&mut self) -> Result<(), ConnectorError> {
        loop {
            // -----------------------------------------------------------------
            // Create a timeout with the instant
            if self.instant.elapsed() > Duration::from_secs(self.config.sozu.batch.max_wait_time) {
                self.instant =
                    Instant::now() + Duration::from_secs(self.config.sozu.batch.max_wait_time);
            }

            // -----------------------------------------------------------------
            // try receiving pulsar messages
            self.batching_state = tokio::select! {
                r = self.consumer.receive() => match r {
                    Ok(message) => BatchingState::Receiving(Some(Box::new(message))),
                    // `pulsar` exposed the consumer as a stream, which yielded
                    // `None` once it ended; the batching loop below treats that
                    // as "drain what is batched, then return". `magnetar` has
                    // no stream — `receive` reports the two terminal conditions
                    // as errors instead, so they are mapped back onto that
                    // `None` to keep the shutdown path identical. Every other
                    // error still aborts, as `try_next`'s did.
                    Err(ClientError::EndOfTopic | ClientError::Closed) => {
                        BatchingState::Receiving(None)
                    }
                    Err(err) => return Err(ConnectorError::Consume(err)),
                },
                _ = sleep_until(self.instant) => BatchingState::Ticked,
            };

            // -----------------------------------------------------------------
            // either send a batch
            if self.should_send_batch() {
                self.send_batched_requests_to_sozu().await?;
                self.recreate_batch_file().await?;

                self.current_batch_size = 0;
                self.last_sent_idx = self.requests_sent;
            }

            // -----------------------------------------------------------------
            // or add the received request to the current batch
            if let BatchingState::Receiving(message) = &self.batching_state {
                let result = match message {
                    Some(message) => {
                        // Acknowledge the message. `magnetar` acknowledges by
                        // message id, which is `Copy`, where `pulsar` took the
                        // message itself.
                        if let Err(err) = self.consumer.ack(message.message_id).await {
                            error!(
                                error = err.to_string(),
                                // `effective_partition_key` rather than the raw
                                // metadata: it reads a batch member's own key
                                // before falling back to the batch's.
                                message = message.effective_partition_key(),
                                "Could not acknowledge message"
                            )
                        }

                        RequestMessage::decode_payload(&message.payload)
                    }
                    None => {
                        // send the remaining requests and exit the loop
                        self.send_batched_requests_to_sozu().await?;
                        return Ok(());
                    }
                };

                trace!("Received request {:?}", result);

                self.requests_received += 1;
                let request = match result {
                    Ok(RequestMessage {
                        inner:
                            Request {
                                request_type: Some(request_type),
                            },
                    }) => Request::from(request_type),
                    Ok(_) => {
                        warn!("Received a request that do not have content, skipping...");
                        continue;
                    }
                    Err(err) => {
                        error!(
                            error = err.to_string(),
                            "Received a request that we are unable to parse, skipping..."
                        );
                        continue;
                    }
                };

                if self.config.sozu.deduplicate {
                    // Check if the request is legit and write it on the batch file if it is the case.
                    // if the state returns an error when dispatching a request,
                    // it most probably means the request is redundant
                    if self.config_state.dispatch(&request).is_ok() {
                        self.write_request_on_batch_file(&request).await?;
                        self.requests_sent += 1;
                    }
                } else {
                    self.write_request_on_batch_file(&request).await?;
                    self.requests_sent += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_retry_tuning_follows_the_retry_configuration() {
        // Every field gets a distinct value, so a field read from the wrong
        // setting cannot go unnoticed.
        let tuning = client_retry_tuning(&Retry {
            timeout: 30_000,
            keep_alive: 60_000,
            min_backoff_duration: 100,
            max_backoff_duration: 600_000,
            max_retries: 15,
        });

        assert_eq!(tuning.operation_timeout, Duration::from_millis(30_000));
        assert_eq!(tuning.keep_alive, Duration::from_millis(60_000));
        assert_eq!(
            tuning.operation_retry.initial_backoff,
            Duration::from_millis(100)
        );
        assert_eq!(
            tuning.operation_retry.max_backoff,
            Duration::from_millis(600_000)
        );
        assert_eq!(tuning.operation_retry.max_retries, Some(15));
    }

    #[test]
    fn a_zero_retry_cap_stays_a_cap_rather_than_becoming_unbounded() {
        // `magnetar` reads `None` as "no count cap" and `Some(0)` as "no
        // retries". The configuration cannot express the former, so `0` must
        // not be translated into it.
        let tuning = client_retry_tuning(&Retry {
            timeout: 1,
            keep_alive: 1,
            min_backoff_duration: 1,
            max_backoff_duration: 1,
            max_retries: 0,
        });

        assert_eq!(tuning.operation_retry.max_retries, Some(0));
    }
}
