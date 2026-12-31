//! # Connector module
//!
//! This module provides a connector that create a consumer and execute

use std::{
    path::PathBuf,
    sync::{Arc, LazyLock},
    time::Duration,
};

use magnetar::{
    ClientBuilder, PulsarClient, PulsarError,
    proto::{
        IncomingMessage, MessageId, OperationRetryConfig, SupervisorConfig, TokenAuth,
        pb::command_subscribe::{InitialPosition, SubType},
    },
    runtime_tokio::{ClientError, Consumer},
};
use prometheus::{IntCounterVec, register_int_counter_vec};
use sozu_client::{
    Client, Sender, channel::ConnectionProperties, config::canonicalize_command_socket,
    lifeline::Lifeline,
};
use sozu_command_lib::{
    config::Config,
    proto::{
        command::{Request, WorkerRequest, request::RequestType},
        display::format_request_type,
    },
    state::{ConfigState, StateError},
};
use tempfile::TempDir;
use tokio::{
    fs::{File, remove_file},
    io::{AsyncWriteExt, BufWriter},
    task::{JoinError, JoinSet, spawn_blocking as blocking},
    time::{Instant, sleep_until},
};
use tracing::{Instrument, debug, error, info, info_span, trace, warn};

use crate::svc::{
    config::{ConnectorConfiguration, Pulsar, Retry},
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
// Constants

/// Size of the buffer through which Sōzu reads a batch file when its
/// `max_command_buffer_size` is lower, see `load_state_from`
/// (`crates/bin/src/command/requests.rs`)
const MIN_LOAD_STATE_BUFFER_SIZE: u64 = 200_000;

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
    #[error("failed to read the broker trust certificates from '{0}', {1}")]
    ReadTrustCerts(PathBuf, std::io::Error),
    #[error(
        "'tls-trust-certs' and 'tls-allow-insecure-connection' are mutually exclusive: an insecure connection verifies no certificate, so the trust certificates would be ignored"
    )]
    ConflictingTlsSettings,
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
    /// If the payload option is None, the topic is terminated and every message
    /// of it was received, which is normal behaviour. A lost broker is an error
    Receiving(Option<Box<IncomingMessage>>),
    /// Tick has been reached, the batch should be sent
    Ticked,
    /// Waiting for the stream to be connected, once it will be connected using
    /// the [`PulsarConnector::connect`] method. It will take one of the above values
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
    /// The client the consumer comes from. It has to live as long: the consumer
    /// finds through it the broker that serves the topic, each time the topic
    /// moves to another one.
    pulsar_client: PulsarClient,
    /// Pulsar consumer
    consumer: Consumer,
    /// Whether the last turn of the loop saw a connection to a broker down
    broker_lost: bool,
    /// The subscription tried from `url` meanwhile, see
    /// [`PulsarConnector::look_up_again`]. One at a time
    lookup: JoinSet<Result<(PulsarClient, Consumer), ConnectorError>>,
    /// What the running Sōzu received from this connector, to filter redundant
    /// requests. See [`PulsarConnector::is_redundant`]
    config_state: ConfigState,
    /// Path of the command socket of Sōzu
    command_socket: PathBuf,
    /// Connection to the Sōzu that received what `config_state` holds
    lifeline: Option<Lifeline>,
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
    /// Size of the largest record that Sōzu reads in a batch file, in bytes
    max_record_size: u64,
    /// Last message handled, that is written to a batch or left out of it on
    /// purpose, while the broker still has to be told
    unacknowledged: Option<MessageId>,
    /// When to send the current batch at the latest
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
///
/// `pulsar` also applied them to a connection lost later. `magnetar` opens one
/// again only if it is told to, with settings of their own: `reconnect`, which
/// the exporter leaves out because it ends when it loses the broker.
pub(crate) struct ClientRetryTuning {
    /// `[pulsar.retry] timeout`, onto `ClientBuilder::operation_timeout`.
    pub(crate) operation_timeout: Duration,
    /// `[pulsar.retry] keep-alive`, onto `ClientBuilder::keepalive`.
    pub(crate) keep_alive: Duration,
    /// The backoff bounds and the retry cap, onto `ClientBuilder::operation_retry`.
    pub(crate) operation_retry: OperationRetryConfig,
    /// The same bounds and cap for a connection that was lost, onto
    /// `ClientBuilder::enable_reconnect`. `None` with no retry.
    pub(crate) reconnect: Option<SupervisorConfig>,
}

/// Apply the `[pulsar]` TLS settings to `builder`.
///
/// The broker's certificate is verified unless the configuration explicitly
/// opts out with `tls-allow-insecure-connection`: against the system trust
/// store by default, or against the PEM bundle named by `tls-trust-certs`.
/// Verification matters here because the connection carries the `token`
/// and every request the connector applies to Sōzu's command socket. Both
/// settings together are refused rather than resolved, because `magnetar`
/// lets the insecure flag win silently. Only `pulsar+ssl://` URLs are
/// affected; a `pulsar://` URL is plaintext whatever these settings say.
pub(crate) async fn configure_tls(
    builder: ClientBuilder,
    pulsar: &Pulsar,
) -> Result<ClientBuilder, ConnectorError> {
    match (
        &pulsar.tls_trust_certs,
        pulsar.tls_allow_insecure_connection,
    ) {
        (Some(_), true) => Err(ConnectorError::ConflictingTlsSettings),
        (None, true) => {
            warn!(
                "'tls-allow-insecure-connection' is set: the broker's certificate is not verified, \
                 so the Pulsar token and the requests applied to Sōzu are exposed to anyone \
                 on the path to the broker"
            );
            Ok(builder.tls_allow_insecure_connection(true))
        }
        (Some(path), false) => {
            let pem = tokio::fs::read(path)
                .await
                .map_err(|err| ConnectorError::ReadTrustCerts(path.to_owned(), err))?;
            Ok(builder.tls_trust_certs_pem(pem))
        }
        (None, false) => Ok(builder),
    }
}

/// Map the `[pulsar.retry]` configuration onto [`ClientRetryTuning`].
pub(crate) fn client_retry_tuning(retry: &Retry) -> ClientRetryTuning {
    let min_backoff = Duration::from_millis(retry.min_backoff_duration);
    let max_backoff = Duration::from_millis(retry.max_backoff_duration);

    ClientRetryTuning {
        operation_timeout: Duration::from_millis(retry.timeout),
        keep_alive: Duration::from_millis(retry.keep_alive),
        operation_retry: OperationRetryConfig {
            initial_backoff: min_backoff,
            max_backoff,
            // `pulsar` took a bare `u32`; `magnetar` takes an `Option<u32>`
            // where `None` means "no count cap". The configuration file has no
            // way to express that, so every value stays a cap, `0` included
            // (which `magnetar` documents as "no retries").
            max_retries: Some(retry.max_retries),
        },
        reconnect: (retry.max_retries > 0).then(|| SupervisorConfig {
            initial_backoff: min_backoff,
            max_backoff,
            max_attempts: Some(retry.max_retries),
            ..SupervisorConfig::default()
        }),
    }
}

/// Connect to the broker of `url`, ask it which one serves the topic, and
/// subscribe there.
#[tracing::instrument(skip_all)]
async fn subscribe(pulsar: &Pulsar) -> Result<(PulsarClient, Consumer), ConnectorError> {
    let hostname = hostname::get()
        .map(|str| str.to_string_lossy().to_string())
        .map_err(ConnectorError::Hostname)?;

    let tuning = client_retry_tuning(&pulsar.retry);

    let mut builder = PulsarClient::builder().service_url(pulsar.url.to_owned());
    if let Some(reconnect) = tuning.reconnect {
        builder = builder.enable_reconnect(reconnect);
    }
    let client = configure_tls(builder, pulsar)
        .await?
        .auth(Arc::new(TokenAuth::from_string(pulsar.token.to_owned())))
        .operation_timeout(tuning.operation_timeout)
        .keepalive(tuning.keep_alive)
        .operation_retry(tuning.operation_retry)
        .build()
        .instrument(info_span!("PulsarClient::builder.build"))
        .await
        .map_err(ConnectorError::CreatePulsarClient)?;

    let consumer = client
        .consumer(&pulsar.topic)
        .subscription("sozu-pulsar-connector")
        .subscription_type(SubType::Failover)
        .name(hostname)
        .initial_position(InitialPosition::Earliest)
        .read_compacted(false)
        .subscribe()
        .instrument(info_span!("ConsumerBuilder.subscribe"))
        .await;

    match consumer {
        Ok(consumer) => Ok((client, consumer)),
        Err(err) => {
            discard(client);
            Err(ConnectorError::CreateConsumer(err))
        }
    }
}

/// Close a client that nothing uses any more. Without this, `magnetar` keeps
/// its connections and goes on opening a lost one again. The close waits for
/// the attempt in progress, so it runs in a task of its own.
fn discard(client: PulsarClient) {
    tokio::spawn(client.close());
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

        let command_socket = opts.socket.to_owned();
        let lifeline = if config.sozu.deduplicate {
            Lifeline::open(&command_socket).await.ok()
        } else {
            None
        };
        let client = Client::try_new(opts)
            .await
            .map_err(ConnectorError::CreateClient)?;

        // ---------------------------------------------------------------------
        // Create pulsar consumer
        info!("Create pulsar consumer");
        let (pulsar_client, consumer) = subscribe(&config.pulsar).await?;

        Ok(Self {
            config,
            client,
            pulsar_client,
            consumer,
            broker_lost: false,
            lookup: JoinSet::new(),
            config_state: ConfigState::new(),
            command_socket,
            lifeline,
            batching_state: BatchingState::default(),
            requests_received: 0,
            requests_sent: 0,
            last_sent_idx: 0,
            current_batch_size: 0,
            max_record_size: sozu_config
                .max_command_buffer_size
                .max(MIN_LOAD_STATE_BUFFER_SIZE),
            unacknowledged: None,
            instant,
            temp_dir,
            path,
            writer,
        })
    }

    #[tracing::instrument(skip_all)]
    pub fn should_send_batch(&self) -> bool {
        let batched = self.requests_sent - self.last_sent_idx;

        batched > 0
            && (matches!(self.batching_state, BatchingState::Ticked)
                || batched >= self.config.sozu.batch.max_requests
                || self.current_batch_size >= self.config.sozu.batch.max_size)
    }

    #[tracing::instrument(skip_all)]
    pub async fn write_request_on_batch_file(
        &mut self,
        request: &Request,
    ) -> Result<(), ConnectorError> {
        let worker_request = WorkerRequest {
            id: format!("{}-{}", env!("CARGO_PKG_NAME"), self.requests_sent).to_uppercase(),
            content: request.to_owned(),
        };

        let payload =
            blocking(move || serde_json::to_string(&worker_request).map_err(ConnectorError::Serde))
                .await??;

        let record = format!("{payload}\n\0");
        let record_size = record.len() as u64;
        if record_size > self.max_record_size {
            // Sōzu stops reading a batch file at such a record, on every
            // attempt, so the messages after it would never be applied.
            error!(
                request = request.short_name(),
                size = record_size,
                limit = self.max_record_size,
                "Received a request larger than what Sōzu reads in a batch, skipping..."
            );
            return Ok(());
        }

        self.writer
            .write_all(record.as_bytes())
            .await
            .map_err(ConnectorError::Write)?;

        if let Some(request_type) = &request.request_type {
            let request_kind = format_request_type(request_type);
            REQUEST_EMITTED.with_label_values(&[request_kind]).inc();
        }

        self.current_batch_size += record_size;
        self.requests_sent += 1;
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

    /// Start another batch file, in place of the one that Sōzu loaded: it may
    /// hold private keys, and the connector runs for months.
    #[tracing::instrument(skip_all)]
    pub async fn recreate_batch_file(&mut self) -> Result<(), ConnectorError> {
        let next = self
            .temp_dir
            .path()
            .join(format!("requests-{}.json", self.requests_sent));
        let loaded = std::mem::replace(&mut self.path, next);
        if let Err(err) = remove_file(&loaded).await {
            warn!(
                error = err.to_string(),
                path = loaded.display().to_string(),
                "Could not remove a batch file"
            );
        }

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

    /// Send the current batch to Sōzu, if it holds a request, then acknowledge
    /// the messages it was made of.
    ///
    /// The order matters: the broker forgets a message once it is
    /// acknowledged, and sends the others again to the next connection. A batch
    /// that did not reach Sōzu, or that a stop of the connector cuts short, is
    /// therefore consumed again when the connector starts.
    #[tracing::instrument(skip_all)]
    async fn settle_batch(&mut self) -> Result<(), ConnectorError> {
        // A deadline that stays in the past would tick at every turn of the loop.
        self.instant = Instant::now() + Duration::from_secs(self.config.sozu.batch.max_wait_time);

        if self.requests_sent == self.last_sent_idx {
            self.acknowledge().await;
            return Ok(());
        }

        let sent = self.send_batched_requests_to_sozu().await;
        if sent.as_ref().map_or_else(was_loaded, |()| true) {
            self.acknowledge().await;
        }
        sent?;

        self.recreate_batch_file().await?;
        self.current_batch_size = 0;
        self.last_sent_idx = self.requests_sent;

        Ok(())
    }

    /// Acknowledge every message handled so far.
    ///
    /// The acknowledgement is cumulative, which a failover subscription
    /// allows. What the broker sends again is then always the end of the
    /// topic, in order, and consuming it twice leads to the same
    /// configuration; a message sent again alone, after newer ones, could undo
    /// them. It also makes up for a previous acknowledgement that failed,
    /// which is why a failure is not retried here.
    #[tracing::instrument(skip_all)]
    async fn acknowledge(&mut self) {
        let Some(message_id) = self.unacknowledged.take() else {
            return;
        };

        if let Err(err) = self.consumer.ack_cumulative(message_id).await {
            error!(
                error = err.to_string(),
                message = message_id.to_string(),
                "Could not acknowledge messages"
            )
        }
    }

    /// Write the request that a message carries to the batch file, unless it
    /// has no place there.
    #[tracing::instrument(skip_all)]
    async fn handle_message(&mut self, message: &IncomingMessage) -> Result<(), ConnectorError> {
        let result = RequestMessage::decode_payload(&message.payload);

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
                error!("Received a request that do not have content, skipping...");
                return Ok(());
            }
            Err(err) => {
                error!(
                    error = err.to_string(),
                    "Received a request that we are unable to parse, skipping..."
                );
                return Ok(());
            }
        };

        if !is_batchable(&request) {
            error!(
                request = request.short_name(),
                "Received an order on running workers, which a batch of state cannot carry, skipping..."
            );
            return Ok(());
        }

        if self.config.sozu.deduplicate && self.is_redundant(&request).await {
            return Ok(());
        }

        self.write_request_on_batch_file(&request).await
    }

    /// Whether Sōzu holds already what `request` adds.
    ///
    /// The state that answers knows what this connector sent since it started,
    /// and not what Sōzu had before. A removal, or an addition to a cluster, of
    /// which it knows nothing is therefore for Sōzu to judge: it is not
    /// redundant. Neither is anything that a Sōzu which stopped since had
    /// received.
    async fn is_redundant(&mut self, request: &Request) -> bool {
        let is_held = |state: &mut ConfigState| {
            matches!(state.dispatch(request), Err(StateError::Exists { .. }))
        };
        if !is_held(&mut self.config_state) {
            return false;
        }
        if self.lifeline.as_ref().is_some_and(Lifeline::is_open) {
            return true;
        }

        info!("Sōzu restarted, forget what the previous one received");
        self.lifeline = Lifeline::open(&self.command_socket)
            .await
            .inspect_err(|err| warn!(error = err.to_string(), "Could not reach Sōzu"))
            .ok();
        self.config_state = ConfigState::new();
        is_held(&mut self.config_state)
    }

    /// Whether a connection is down: the one that brings the messages, or the
    /// one to the broker of `url`, which tells where the topic moved.
    fn is_broker_lost(&self) -> bool {
        !self.consumer.is_connected() || !self.pulsar_client.is_connected()
    }

    /// Say that the broker is lost, once, and that it is back.
    ///
    /// `magnetar` connects again on its own and `receive` just waits meanwhile,
    /// so that nothing else would tell an operator why Sōzu gets no change.
    fn follow_connection(&mut self) {
        let lost = self.is_broker_lost();
        match (self.broker_lost, lost) {
            (false, true) => error!(
                url = self.config.pulsar.url,
                "Lost the connection to the pulsar broker, trying to connect again"
            ),
            (true, false) => info!(
                url = self.config.pulsar.url,
                "Connected to the pulsar broker again"
            ),
            _ => {}
        }
        self.broker_lost = lost;
    }

    /// Ask the broker of `url` again which one serves the topic, and subscribe
    /// there, while the current connections are tried again.
    ///
    /// `magnetar` opens a lost connection to the same address again, whatever
    /// happens to the topic meanwhile. A broker that is gone for good would
    /// keep the connector waiting while another one serves its topic. The other
    /// way round, the consumer may still be connected when the broker of `url`
    /// is the lost one, hence a task that the loop does not wait for.
    fn look_up_again(&mut self) {
        if self.lookup.is_empty() {
            let config = self.config.to_owned();
            self.lookup
                .spawn(async move { subscribe(&config.pulsar).await });
        }
    }

    /// Read the topic through the connection that
    /// [`PulsarConnector::look_up_again`] found, if it found one and the
    /// current ones are not back.
    #[tracing::instrument(skip_all)]
    async fn change_connection(
        &mut self,
        found: Result<(PulsarClient, Consumer), ConnectorError>,
    ) -> Result<(), ConnectorError> {
        match found {
            Ok((pulsar_client, _)) if !self.is_broker_lost() => discard(pulsar_client),
            Ok((pulsar_client, consumer)) => {
                // The new connection receives again what is not acknowledged.
                self.settle_batch().await?;
                self.consumer = consumer;
                discard(std::mem::replace(&mut self.pulsar_client, pulsar_client));
            }
            Err(err) => warn!(
                error = err.to_string(),
                "Could not subscribe to the topic through another connection"
            ),
        }

        Ok(())
    }

    /// Consume the pulsar topic, batch the requests by writing them in a temporary file
    /// and periodically tell Sōzu to load this file as state
    #[tracing::instrument(skip_all)]
    pub async fn connect(&mut self) -> Result<(), ConnectorError> {
        loop {
            // -----------------------------------------------------------------
            // try receiving pulsar messages
            self.batching_state = tokio::select! {
                r = self.consumer.receive() => match r {
                    Ok(message) => BatchingState::Receiving(Some(Box::new(message))),
                    // The topic was terminated: what is batched is sent,
                    // then the connector is done.
                    Err(ClientError::EndOfTopic) => BatchingState::Receiving(None),
                    // The connector never closes its consumer, so the broker
                    // is lost, after `max-retries` attempts to reach it again.
                    // Sōzu gets what was received all the same: the broker
                    // sends it again on the next start, whenever that is.
                    Err(err @ ClientError::Closed) => {
                        self.settle_batch().await?;
                        return Err(ConnectorError::Consume(err));
                    }
                    Err(err) => return Err(ConnectorError::Consume(err)),
                },
                Some(found) = self.lookup.join_next() => {
                    self.change_connection(found?).await?;
                    continue;
                }
                _ = sleep_until(self.instant) => BatchingState::Ticked,
            };
            self.follow_connection();

            // -----------------------------------------------------------------
            // either send a batch
            // (a tick also settles messages that were all left out of the batch)
            if self.should_send_batch() || matches!(self.batching_state, BatchingState::Ticked) {
                self.settle_batch().await?;
            }
            if self.broker_lost && matches!(self.batching_state, BatchingState::Ticked) {
                self.look_up_again();
            }

            // -----------------------------------------------------------------
            // or add the received request to the current batch
            match std::mem::take(&mut self.batching_state) {
                BatchingState::Receiving(Some(message)) => {
                    self.handle_message(&message).await?;
                    self.unacknowledged = Some(message.message_id);
                }
                BatchingState::Receiving(None) => {
                    // send the remaining requests and exit the loop
                    return self.settle_batch().await;
                }
                BatchingState::Ticked | BatchingState::WaitingForConnection => {}
            }
        }
    }
}

/// Whether Sōzu loaded the batch file although it answered with a failure,
/// because workers refused some of its requests.
///
/// Sōzu has then applied the rest of the batch and would refuse the same
/// requests again, so consuming the batch another time leads nowhere. Every
/// other failure (Sōzu is unreachable, it may not read the file, a worker did
/// not answer in time) may pass, and leaves the batch to be consumed again.
/// The text is the answer of `LoadStateTask::on_finish`
/// (`crates/bin/src/command/requests.rs`).
fn was_loaded(error: &ConnectorError) -> bool {
    matches!(
        error,
        ConnectorError::Send(sozu_client::Error::Failure(_, _, response))
            if response.message.starts_with("loading state: ")
                && response.message.contains("timed out: false")
    )
}

/// Whether a request consumed from the topic goes into the batch file.
///
/// A batch is applied by Sōzu as a state file (`LoadState`), and a state file
/// carries configuration: listeners, clusters, frontends, backends,
/// certificates, health checks. An order on running workers or a question to
/// them (`RequestType::is_runtime_only`: a stop, the return of the listen
/// sockets, the log level, a connection limit, a query) is not configuration.
/// A Sōzu that predates this check replays such a record to every worker, so
/// one `HardStop` message on the topic stopped them all; a current one refuses
/// the record. The connector leaves it out of the batch either way, so that
/// what a topic can do does not depend on the version of the proxy behind it.
fn is_batchable(request: &Request) -> bool {
    request
        .request_type
        .as_ref()
        .is_some_and(|request_type| !request_type.is_runtime_only())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A message of the topic that is an order on running workers never
    /// reaches a batch file, and configuration does.
    ///
    /// To SEE THIS RED, make `is_batchable` answer for the presence of a
    /// request alone (`request.request_type.is_some()`): the first assertion
    /// fails on `HardStop`.
    #[test]
    fn an_order_on_running_workers_is_left_out_of_the_batch() {
        use sozu_command_lib::proto::command::{
            Cluster, HardStop, QueryMetricsOptions, ReturnListenSockets, SoftStop, Status,
        };

        for order in [
            RequestType::HardStop(HardStop {}),
            RequestType::SoftStop(SoftStop {}),
            RequestType::ReturnListenSockets(ReturnListenSockets {}),
            RequestType::Logging(String::from("off")),
            RequestType::SetMaxConnectionsPerIp(1),
            RequestType::Status(Status {}),
            RequestType::QueryMetrics(QueryMetricsOptions::default()),
        ] {
            let request = Request::from(order);
            assert!(!is_batchable(&request), "{}", request.short_name());
        }
        for configuration in [
            RequestType::AddCluster(Cluster {
                cluster_id: String::from("cluster_1"),
                ..Default::default()
            }),
            RequestType::RemoveCluster(String::from("cluster_1")),
        ] {
            let request = Request::from(configuration);
            assert!(is_batchable(&request), "{}", request.short_name());
        }
        assert!(!is_batchable(&Request { request_type: None }));
    }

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

        let reconnect = tuning.reconnect.expect("a lost broker to be tried again");
        assert_eq!(reconnect.initial_backoff, Duration::from_millis(100));
        assert_eq!(reconnect.max_backoff, Duration::from_millis(600_000));
        assert_eq!(reconnect.max_attempts, Some(15));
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
        assert!(
            tuning.reconnect.is_none(),
            "no retry means that a lost broker ends the connector"
        );
    }

    // -------------------------------------------------------------------------
    // Broker certificate verification

    /// Throwaway fixtures, see `crates/connectors/pulsar/tests/assets/README.md`.
    fn asset(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/assets")
            .join(name)
    }

    fn pulsar(tls_trust_certs: Option<PathBuf>, tls_allow_insecure_connection: bool) -> Pulsar {
        Pulsar {
            url: String::new(),
            token: String::new(),
            topic: String::new(),
            retry: Retry {
                timeout: 1,
                keep_alive: 1,
                min_backoff_duration: 1,
                max_backoff_duration: 1,
                max_retries: 0,
            },
            tls_trust_certs,
            tls_allow_insecure_connection,
        }
    }

    /// Accept one connection on a TLS broker whose certificate is signed by
    /// the throwaway CA, and report whether the client completed the
    /// handshake. A client that refuses the certificate aborts it with an
    /// alert, which surfaces here as an error.
    async fn broker_handshake(listener: tokio::net::TcpListener) -> Result<(), String> {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

        let (stream, _) = listener.accept().await.expect("the client to connect");
        let stream = stream.into_std().expect("a std stream");
        tokio::task::spawn_blocking(move || {
            stream.set_nonblocking(false).expect("a blocking stream");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("a read timeout");
            let certs = CertificateDer::pem_file_iter(asset("broker-cert.pem"))
                .expect("the broker certificate")
                .collect::<Result<Vec<_>, _>>()
                .expect("a parsable broker certificate");
            let key =
                PrivateKeyDer::from_pem_file(asset("broker-key.pem")).expect("the broker key");
            let config = rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("default protocol versions")
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .expect("a server configuration");
            let mut connection =
                rustls::ServerConnection::new(Arc::new(config)).expect("a server connection");
            let mut stream = stream;
            while connection.is_handshaking() {
                connection
                    .complete_io(&mut stream)
                    .map_err(|err| err.to_string())?;
            }
            Ok(())
        })
        .await
        .expect("the broker task to finish")
    }

    /// Run the connector's TLS configuration against a local broker and
    /// return what the broker saw of the handshake.
    async fn handshake_with(pulsar: &Pulsar) -> Result<(), String> {
        handshake_on("127.0.0.1", pulsar).await
    }

    /// [`handshake_with`] on a broker bound to, and dialled at, `address`.
    async fn handshake_on(address: &str, pulsar: &Pulsar) -> Result<(), String> {
        let listener = tokio::net::TcpListener::bind((address, 0))
            .await
            .expect("to bind a fake broker");
        let port = listener.local_addr().expect("the bound address").port();
        let broker = tokio::spawn(broker_handshake(listener));

        let builder = PulsarClient::builder()
            .service_url(format!("pulsar+ssl://{address}:{port}"))
            .operation_timeout(Duration::from_secs(2))
            .operation_retry(OperationRetryConfig {
                max_retries: Some(0),
                ..OperationRetryConfig::default()
            });
        let builder = configure_tls(builder, pulsar)
            .await
            .expect("a valid TLS configuration");
        // The fake broker never speaks Pulsar, so the client always fails in
        // the end; only the broker's view of the handshake matters.
        let _ = tokio::time::timeout(Duration::from_secs(10), builder.build()).await;

        tokio::time::timeout(Duration::from_secs(10), broker)
            .await
            .expect("the fake broker not to hang")
            .expect("the fake broker task to finish")
    }

    #[tokio::test]
    async fn the_broker_certificate_is_verified_against_the_system_store_by_default() {
        let outcome = handshake_with(&pulsar(None, false)).await;

        // The client refuses the certificate with an `UnknownCA` alert, which
        // tells this apart from a handshake that failed for another reason.
        let error = outcome.expect_err(
            "a broker certificate from an unknown CA must be refused, the handshake completed",
        );
        assert!(
            error.contains("UnknownCA"),
            "the client must refuse the certificate's issuer, got: {error}"
        );
    }

    #[tokio::test]
    async fn a_broker_signed_by_the_configured_trust_certs_is_accepted() {
        let outcome = handshake_with(&pulsar(Some(asset("ca-cert.pem")), false)).await;

        assert_eq!(outcome, Ok(()), "the configured CA must be trusted");
    }

    #[tokio::test]
    async fn a_trusted_certificate_for_another_name_is_refused() {
        // The broker certificate names `localhost` and `127.0.0.1` only, so a
        // broker dialled at `127.0.0.2` presents a certificate for another
        // name, from a CA the client does trust.
        let outcome = handshake_on("127.0.0.2", &pulsar(Some(asset("ca-cert.pem")), false)).await;

        let error = outcome.expect_err(
            "a certificate issued for another name must be refused, the handshake completed",
        );
        assert!(
            error.contains("BadCertificate"),
            "the client must refuse the certificate's name, got: {error}"
        );
    }

    #[tokio::test]
    async fn the_explicit_insecure_opt_in_still_accepts_any_certificate() {
        let outcome = handshake_with(&pulsar(None, true)).await;

        assert_eq!(outcome, Ok(()), "the opt-in must keep its old behaviour");
    }

    #[tokio::test]
    async fn trust_certs_and_the_insecure_opt_in_together_are_refused() {
        let outcome = configure_tls(
            PulsarClient::builder(),
            &pulsar(Some(asset("ca-cert.pem")), true),
        )
        .await;

        assert!(matches!(
            outcome,
            Err(ConnectorError::ConflictingTlsSettings)
        ));
    }

    #[tokio::test]
    async fn an_unreadable_trust_certs_file_fails_startup() {
        let missing = asset("does-not-exist.pem");
        let outcome = configure_tls(
            PulsarClient::builder(),
            &pulsar(Some(missing.clone()), false),
        )
        .await;

        assert!(matches!(
            outcome,
            Err(ConnectorError::ReadTrustCerts(path, _)) if path == missing
        ));
    }
}
