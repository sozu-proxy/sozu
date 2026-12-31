//! When the connector acknowledges the messages of a batch, checked between a
//! fake broker and a fake Sōzu.
//!
//! A Pulsar broker forgets a message once it is acknowledged and sends the
//! others again to the next consumer of the subscription. The connector must
//! therefore acknowledge a batch once Sōzu has loaded it, and not before: these
//! tests stop it at each step in between, start it again and look at what
//! reaches Sōzu. They also take the broker away from it.
//!
//! The fake broker keeps what a real one keeps for a subscription, the messages
//! and which of them are acknowledged, and answers the few commands a consumer
//! sends. The fake Sōzu listens on a command socket and reads the batch file of
//! each `LoadState` before it answers.

use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    fs, io,
    net::Shutdown,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Once,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use magnetar::{
    proto::{
        encode_command, encode_payload,
        pb::{self, BaseCommand, base_command::Type, command_ack::AckType},
    },
    runtime_tokio::ClientError,
};
use prost::{Message, bytes::BytesMut};
use sozu_command_lib::{
    channel::Channel,
    config::Config,
    proto::command::{
        AddBackend, Cluster, HardStop, RemoveBackend, Request, RequestTcpFrontend, Response,
        ResponseStatus, SocketAddress, WorkerRequest, request::RequestType,
    },
};
use sozu_pulsar_connector::svc::{
    config::{Batch, ConnectorConfiguration, Pulsar, Retry, Sozu},
    messaging::{self, connector::ConnectorError},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::Mutex as AsyncMutex,
    time::{sleep, timeout},
};

/// Longest that anything here takes when it works.
const DEADLINE: Duration = Duration::from_secs(20);

// -----------------------------------------------------------------------------
// Broker

/// A topic with one subscription: its messages, and the ones acknowledged.
#[derive(Default)]
struct Topic {
    messages: Vec<Vec<u8>>,
    acknowledged: BTreeSet<u64>,
    /// How many messages the broker sent, over every connection
    sent: usize,
    /// The last consumer that subscribed, and the connection it reads
    consumer: Option<(u64, Arc<AsyncMutex<OwnedWriteHalf>>)>,
    /// The address of the broker that serves the topic
    owner: String,
}

impl Topic {
    fn send(&mut self, entry_id: u64, consumer_id: u64, out: &mut BytesMut) {
        self.sent += 1;
        let command = BaseCommand {
            r#type: Type::Message as i32,
            message: Some(pb::CommandMessage {
                consumer_id,
                message_id: pb::MessageIdData {
                    ledger_id: 1,
                    entry_id,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let metadata = pb::MessageMetadata {
            producer_name: String::from("producer"),
            sequence_id: entry_id,
            publish_time: 1,
            ..Default::default()
        };
        let payload = &self.messages[entry_id as usize];
        encode_payload(out, &command, &metadata, payload).expect("to encode a message");
    }
}

#[derive(Clone)]
struct Broker {
    url: String,
    topic: Arc<Mutex<Topic>>,
    /// Every connection accepted so far
    connections: Arc<Mutex<Vec<Arc<AsyncMutex<OwnedWriteHalf>>>>>,
    /// Whether the broker is gone: it closes every connection it accepts
    gone: Arc<AtomicBool>,
    /// Whether a broker that is gone leaves the connections open, without an
    /// answer
    silent: Arc<AtomicBool>,
    /// Whether the broker answers an acknowledgement without keeping it
    forgetful: Arc<AtomicBool>,
}

impl Broker {
    async fn start(messages: Vec<Vec<u8>>) -> Self {
        let broker = Self::start_serving(Arc::new(Mutex::new(Topic {
            messages,
            ..Topic::default()
        })))
        .await;
        broker.topic.lock().expect("the topic").owner = broker.url.to_owned();
        broker
    }

    /// Start a broker of the cluster that stores `topic`.
    async fn start_serving(topic: Arc<Mutex<Topic>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("to bind a fake broker");
        let address = listener.local_addr().expect("the bound address");
        let broker = Self {
            url: format!("pulsar://{address}"),
            topic,
            connections: Arc::default(),
            gone: Arc::default(),
            silent: Arc::default(),
            forgetful: Arc::default(),
        };

        let accepting = broker.to_owned();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let broker = accepting.to_owned();
                tokio::spawn(async move { broker.serve(stream).await });
            }
        });

        broker
    }

    /// Close every connection and refuse the ones that follow, as a broker that
    /// stops does.
    async fn stop(&self) {
        self.gone.store(true, Ordering::SeqCst);
        let connections = std::mem::take(&mut *self.connections.lock().expect("the connections"));
        for connection in connections {
            let _ = connection.lock().await.shutdown().await;
        }
    }

    /// [`Broker::stop`], for a broker that does not even refuse a connection.
    async fn stop_answering(&self) {
        self.silent.store(true, Ordering::SeqCst);
        self.stop().await;
    }

    /// Come back after [`Broker::stop`], with the topic as it was left.
    fn restart(&self) {
        self.forgetful.store(false, Ordering::SeqCst);
        self.gone.store(false, Ordering::SeqCst);
    }

    /// Add a message to the topic while no consumer reads it.
    fn store(&self, message: Vec<u8>) {
        self.topic.lock().expect("the topic").messages.push(message);
    }

    /// Hand the topic over to `other`: the consumer is told to leave this
    /// broker, which keeps the connection, and a lookup names the other one.
    async fn hand_over(&self, other: &Broker) {
        let mut out = BytesMut::new();
        let connection = {
            let mut topic = self.topic.lock().expect("the topic");
            topic.owner = other.url.to_owned();
            let (consumer_id, connection) = topic.consumer.take().expect("a consumer");
            let command = BaseCommand {
                r#type: Type::CloseConsumer as i32,
                close_consumer: Some(pb::CommandCloseConsumer {
                    consumer_id,
                    ..Default::default()
                }),
                ..Default::default()
            };
            encode_command(&mut out, &command).expect("to encode a command");
            connection
        };
        let mut connection = connection.lock().await;
        connection.write_all(&out).await.expect("to send a command");
    }

    fn sent(&self) -> usize {
        self.topic.lock().expect("the topic").sent
    }

    fn acknowledged(&self) -> Vec<u64> {
        let topic = self.topic.lock().expect("the topic");
        topic.acknowledged.iter().copied().collect()
    }

    /// Add a message to the topic, and send it to the consumer.
    async fn publish(&self, message: Vec<u8>) {
        let mut out = BytesMut::new();
        let connection = {
            let mut topic = self.topic.lock().expect("the topic");
            let (consumer_id, connection) = topic.consumer.to_owned().expect("a consumer");
            topic.messages.push(message);
            let entry_id = topic.messages.len() as u64 - 1;
            topic.send(entry_id, consumer_id, &mut out);
            connection
        };
        let mut connection = connection.lock().await;
        connection.write_all(&out).await.expect("to send a message");
    }

    /// Answer the commands of one connection until the client closes it, or the
    /// broker stops.
    async fn serve(&self, stream: TcpStream) {
        if self.gone.load(Ordering::SeqCst) {
            if self.silent.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            return;
        }
        let (mut reader, writer) = stream.into_split();
        let writer = Arc::new(AsyncMutex::new(writer));
        self.connections
            .lock()
            .expect("the connections")
            .push(writer.to_owned());
        while let Some(command) = read_command(&mut reader).await {
            // What a broker had not read yet when it stopped is lost.
            let connections = self.connections.lock().expect("the connections").to_owned();
            if !connections.iter().any(|open| Arc::ptr_eq(open, &writer)) {
                return;
            }
            let answer = self.answer(command, &writer);
            if writer.lock().await.write_all(&answer).await.is_err() {
                return;
            }
        }
    }

    fn answer(
        &self,
        command: BaseCommand,
        connection: &Arc<AsyncMutex<OwnedWriteHalf>>,
    ) -> BytesMut {
        let owner = self.topic.lock().expect("the topic").owner.to_owned();
        let mut out = BytesMut::new();
        let mut reply = |kind: Type, fill: &dyn Fn(&mut BaseCommand)| {
            let mut reply = BaseCommand {
                r#type: kind as i32,
                ..Default::default()
            };
            fill(&mut reply);
            encode_command(&mut out, &reply).expect("to encode an answer");
        };

        if command.connect.is_some() {
            reply(Type::Connected, &|reply| {
                reply.connected = Some(pb::CommandConnected {
                    server_version: String::from("fake-broker"),
                    protocol_version: Some(19),
                    ..Default::default()
                });
            });
        } else if let Some(request) = command.partition_metadata {
            reply(Type::PartitionedMetadataResponse, &|reply| {
                use pb::command_partitioned_topic_metadata_response::LookupType;
                reply.partition_metadata_response =
                    Some(pb::CommandPartitionedTopicMetadataResponse {
                        partitions: Some(0),
                        request_id: request.request_id,
                        response: Some(LookupType::Success as i32),
                        ..Default::default()
                    });
            });
        } else if let Some(request) = command.lookup_topic {
            reply(Type::LookupResponse, &|reply| {
                use pb::command_lookup_topic_response::LookupType;
                reply.lookup_topic_response = Some(pb::CommandLookupTopicResponse {
                    broker_service_url: Some(owner.to_owned()),
                    response: Some(LookupType::Connect as i32),
                    request_id: request.request_id,
                    authoritative: Some(true),
                    ..Default::default()
                });
            });
        } else if let Some(request) = &command.subscribe
            && owner != self.url
        {
            reply(Type::Error, &|reply| {
                reply.error = Some(pb::CommandError {
                    request_id: request.request_id,
                    error: pb::ServerError::ServiceNotReady as i32,
                    message: String::from("the topic is served by another broker"),
                });
            });
        } else if let Some(request) = command.subscribe {
            reply(Type::Success, &|reply| {
                reply.success = Some(pb::CommandSuccess {
                    request_id: request.request_id,
                    ..Default::default()
                });
            });
            self.deliver(request.consumer_id, connection, &mut out);
        } else if let Some(ack) = command.ack {
            self.acknowledge(&ack);
            reply(Type::AckResponse, &|reply| {
                reply.ack_response = Some(pb::CommandAckResponse {
                    consumer_id: ack.consumer_id,
                    request_id: ack.request_id,
                    ..Default::default()
                });
            });
        } else if let Some(request) = command.close_consumer {
            reply(Type::Success, &|reply| {
                reply.success = Some(pb::CommandSuccess {
                    request_id: request.request_id,
                    ..Default::default()
                });
            });
        } else if command.ping.is_some() {
            reply(Type::Pong, &|reply| {
                reply.pong = Some(pb::CommandPong {});
            });
        }

        out
    }

    /// Send every message that is not acknowledged, which is what a broker does
    /// for a new consumer. The tests hold fewer of them than the permits a
    /// consumer grants at first, so they are sent without waiting for these.
    fn deliver(
        &self,
        consumer_id: u64,
        connection: &Arc<AsyncMutex<OwnedWriteHalf>>,
        out: &mut BytesMut,
    ) {
        let mut topic = self.topic.lock().expect("the topic");
        topic.consumer = Some((consumer_id, connection.to_owned()));
        for entry_id in 0..topic.messages.len() as u64 {
            if !topic.acknowledged.contains(&entry_id) {
                topic.send(entry_id, consumer_id, out);
            }
        }
    }

    fn acknowledge(&self, ack: &pb::CommandAck) {
        if self.forgetful.load(Ordering::SeqCst) {
            return;
        }
        let mut topic = self.topic.lock().expect("the topic");
        for id in &ack.message_id {
            if ack.ack_type == AckType::Cumulative as i32 {
                topic.acknowledged.extend(0..=id.entry_id);
            } else {
                topic.acknowledged.insert(id.entry_id);
            }
        }
    }
}

/// Read one Pulsar command, or nothing once the client is gone.
async fn read_command(stream: &mut OwnedReadHalf) -> Option<BaseCommand> {
    let _total_size = stream.read_u32().await.ok()?;
    let command_size = stream.read_u32().await.ok()?;
    let mut command = vec![0u8; command_size as usize];
    stream.read_exact(&mut command).await.ok()?;
    Some(BaseCommand::decode(command.as_slice()).expect("the client to send a command"))
}

// -----------------------------------------------------------------------------
// Sōzu

/// What Sōzu does with a batch.
#[derive(Clone, Copy)]
enum Outcome {
    /// Read it and answer
    Answer(ResponseStatus, &'static str),
    /// Close the connection without an answer, as a Sōzu that stops does
    HangUp,
}

const LOADED: Outcome = Outcome::Answer(ResponseStatus::Ok, "Successfully loaded state");

struct FakeSozu {
    directory: TempDir,
    /// The requests of each batch received, as [`read_batch`] writes them
    batches: Arc<Mutex<Vec<Vec<String>>>>,
    /// The file of each batch received
    files: Arc<Mutex<Vec<PathBuf>>>,
    connections: Arc<Mutex<Vec<UnixStream>>>,
}

impl FakeSozu {
    /// Listen on a command socket, and give `outcomes` to the batches in turn.
    /// The batches after the last outcome are loaded.
    fn start(outcomes: &[Outcome]) -> Self {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let socket = directory.path().join("sozu.sock");
        fs::write(
            directory.path().join("sozu.toml"),
            format!(
                "command_socket = \"{}\"\nmax_connections = 10\n",
                socket.display()
            ),
        )
        .expect("to write the configuration of Sōzu");

        let listener = UnixListener::bind(&socket).expect("to bind the command socket");
        let outcomes = Arc::new(Mutex::new(VecDeque::from(outcomes.to_owned())));
        let batches = Arc::new(Mutex::new(vec![]));
        let files = Arc::new(Mutex::new(vec![]));
        let connections = Arc::new(Mutex::new(vec![]));

        let (received, read, accepted) =
            (batches.to_owned(), files.to_owned(), connections.to_owned());
        thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                let (outcomes, received) = (outcomes.to_owned(), received.to_owned());
                let read = read.to_owned();
                let connection = stream.try_clone().expect("to clone a connection");
                accepted.lock().expect("the connections").push(connection);
                thread::spawn(move || {
                    let connection = stream.try_clone().expect("to clone a connection");
                    stream.set_nonblocking(true).expect("a non-blocking socket");
                    let stream = mio::net::UnixStream::from_std(stream);
                    let mut channel = Channel::<Response, Request>::new(stream, 16_384, 163_840);
                    channel.blocking().expect("a blocking channel");

                    while let Ok(request) = channel.read_message() {
                        let Some(RequestType::LoadState(path)) = request.request_type else {
                            panic!("the connector must only load batches");
                        };
                        let outcome = outcomes.lock().expect("the outcomes").pop_front();
                        let Outcome::Answer(status, message) = outcome.unwrap_or(LOADED) else {
                            let _ = connection.shutdown(Shutdown::Both);
                            return;
                        };
                        received
                            .lock()
                            .expect("the batches")
                            .push(read_batch(Path::new(&path)));
                        read.lock().expect("the files").push(PathBuf::from(path));
                        let answer = Response {
                            status: status as i32,
                            message: message.to_owned(),
                            ..Response::default()
                        };
                        channel.write_message(&answer).expect("to answer");
                    }
                });
            }
        });

        Self {
            directory,
            batches,
            files,
            connections,
        }
    }

    /// Close the connections, as the kernel does for a Sōzu that stops, and go on as the
    /// next one.
    fn restart(&self) {
        for connection in self.connections.lock().expect("the connections").drain(..) {
            let _ = connection.shutdown(Shutdown::Both);
        }
    }

    /// The batch files received that are still there.
    fn files_left(&self) -> usize {
        let files = self.files.lock().expect("the files");
        files.iter().filter(|file| file.exists()).count()
    }

    fn configuration(&self) -> PathBuf {
        self.directory.path().join("sozu.toml")
    }

    fn batches(&self) -> Vec<Vec<String>> {
        self.batches.lock().expect("the batches").to_owned()
    }
}

/// The identifiers of the clusters that a batch file adds, and what it does to backends
/// and frontends.
fn read_batch(path: &Path) -> Vec<String> {
    let batch = fs::read_to_string(path).expect("the batch file");
    batch
        .split_terminator("\n\0")
        .map(|record| {
            let record: WorkerRequest = serde_json::from_str(record).expect("a record");
            match record.content.request_type {
                Some(RequestType::AddCluster(cluster)) => cluster.cluster_id,
                Some(RequestType::AddBackend(add)) => format!("+backend {}", add.backend_id),
                Some(RequestType::RemoveBackend(remove)) => {
                    format!("-backend {}", remove.backend_id)
                }
                Some(RequestType::AddTcpFrontend(front)) => format!("+front {}", front.cluster_id),
                other => panic!("the tests only publish clusters, got {other:?}"),
            }
        })
        .collect()
}

// -----------------------------------------------------------------------------
// Connector

fn add_cluster(cluster_id: &str) -> Vec<u8> {
    Request::from(RequestType::AddCluster(Cluster {
        cluster_id: cluster_id.to_owned(),
        ..Default::default()
    }))
    .encode_to_vec()
}

/// Consume the topic until the connector stops, as one run of the program does.
///
/// A batch is sent after `max_requests` messages and the arrival of the next
/// one, or once `max_wait_time` seconds have passed.
async fn run(
    broker: &Broker,
    sozu: &FakeSozu,
    max_requests: u64,
    max_wait_time: u64,
) -> Result<(), messaging::Error> {
    run_with_retries(broker, sozu, max_requests, max_wait_time, 1).await
}

/// [`run`], trying a broker `max_retries` times again.
async fn run_with_retries(
    broker: &Broker,
    sozu: &FakeSozu,
    max_requests: u64,
    max_wait_time: u64,
    max_retries: u32,
) -> Result<(), messaging::Error> {
    run_as(
        broker,
        sozu,
        max_requests,
        max_wait_time,
        max_retries,
        false,
    )
    .await
}

/// Consume the topic with `deduplicate = true` while `scenario` goes on.
async fn run_deduplicating(broker: &Broker, sozu: &FakeSozu, scenario: impl Future<Output = ()>) {
    tokio::select! {
        outcome = run_as(broker, sozu, 100, 1, 1, true) => {
            panic!("the connector must keep consuming, it ended with {outcome:?}")
        }
        () = scenario => {}
    }
}

async fn run_as(
    broker: &Broker,
    sozu: &FakeSozu,
    max_requests: u64,
    max_wait_time: u64,
    max_retries: u32,
    deduplicate: bool,
) -> Result<(), messaging::Error> {
    let sozu_config: Config =
        sozu_client::config::try_from(&sozu.configuration()).expect("a configuration of Sōzu");
    let config = ConnectorConfiguration {
        listening_address: "127.0.0.1:0".parse().expect("an address"),
        pulsar: Pulsar {
            url: broker.url.to_owned(),
            token: String::from("token"),
            topic: String::from("persistent://public/default/sozu"),
            retry: Retry {
                timeout: 5_000,
                keep_alive: 60_000,
                min_backoff_duration: 10,
                max_backoff_duration: 100,
                max_retries,
            },
            tls_trust_certs: None,
            tls_allow_insecure_connection: false,
        },
        sozu: Sozu {
            batch: Batch {
                max_requests,
                max_size: 1_000_000,
                max_wait_time,
            },
            configuration: sozu.configuration(),
            deduplicate,
        },
        sentry: None,
    };

    messaging::consume(Arc::new(config), Arc::new(sozu_config)).await
}

/// [`run`], stopped as SIGTERM stops the program once `done` holds.
async fn run_until(
    broker: &Broker,
    sozu: &FakeSozu,
    max_requests: u64,
    max_wait_time: u64,
    done: impl Fn() -> bool,
) {
    let wait = wait_for(done);

    tokio::select! {
        outcome = run(broker, sozu, max_requests, max_wait_time) => {
            panic!("the connector must keep consuming, it ended with {outcome:?}")
        }
        () = wait => {}
    }
}

async fn wait_for(done: impl Fn() -> bool) {
    let wait = async {
        while !done() {
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(DEADLINE, wait)
        .await
        .expect("the connector to get there in time");
}

/// [`run`], for a connector that stops on its own because of a batch.
async fn run_until_refused(broker: &Broker, sozu: &FakeSozu) {
    let outcome = timeout(DEADLINE, run(broker, sozu, 100, 1))
        .await
        .expect("the connector to stop in time");

    assert!(
        matches!(
            outcome,
            Err(messaging::Error::Connect(ConnectorError::Send(_)))
        ),
        "the connector must stop on the batch, got {outcome:?}"
    );
}

fn assert_lost(outcome: &Result<(), messaging::Error>) {
    assert!(
        matches!(
            outcome,
            Err(messaging::Error::Connect(ConnectorError::Consume(
                ClientError::Closed
            )))
        ),
        "the connector must report the lost broker, got {outcome:?}"
    );
}

thread_local! {
    /// What the connector of the running test logs: each test has its thread.
    static LOG: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

struct Log;

impl io::Write for Log {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        LOG.with_borrow_mut(|log| log.extend(buffer));
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Keep the errors logged by every test from now on.
///
/// `tracing` remembers for the whole process whether a line is wanted, so that
/// a subscriber of one test would miss the lines that another test, which has
/// none, reaches first.
fn capture_errors() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::ERROR)
                .with_writer(|| Log)
                .finish(),
        )
        .expect("no other subscriber in this process");
    });
}

fn count_lines(text: &str) -> usize {
    LOG.with_borrow(|log| {
        String::from_utf8_lossy(log)
            .lines()
            .filter(|line| line.contains(text))
            .count()
    })
}

// -----------------------------------------------------------------------------
// Tests

#[tokio::test]
async fn a_batch_that_did_not_reach_sozu_is_consumed_again() {
    let broker = Broker::start(["a", "b", "c"].map(add_cluster).to_vec()).await;
    let sozu = FakeSozu::start(&[Outcome::HangUp]);

    run_until_refused(&broker, &sozu).await;
    assert_eq!(sozu.batches(), Vec::<Vec<String>>::new());
    assert_eq!(broker.acknowledged(), Vec::<u64>::new());

    run_until(&broker, &sozu, 100, 1, || broker.acknowledged().len() == 3).await;
    assert_eq!(sozu.batches(), [["a", "b", "c"]]);
}

#[tokio::test]
async fn a_batch_cut_short_by_a_stop_is_consumed_again() {
    let broker = Broker::start(["a", "b"].map(add_cluster).to_vec()).await;
    let sozu = FakeSozu::start(&[]);

    // Leave the connector the time to handle the messages it was sent, and to
    // acknowledge them if it does so too early.
    let start = Instant::now();
    run_until(&broker, &sozu, 100, 3_600, || {
        broker.sent() == 2 && start.elapsed() > Duration::from_secs(1)
    })
    .await;
    assert_eq!(sozu.batches(), Vec::<Vec<String>>::new());
    assert_eq!(broker.acknowledged(), Vec::<u64>::new());

    run_until(&broker, &sozu, 100, 1, || broker.acknowledged().len() == 2).await;
    assert_eq!(sozu.batches(), [["a", "b"]]);
}

#[tokio::test]
async fn a_batch_that_sozu_may_not_have_applied_is_consumed_again() {
    let broker = Broker::start(["a", "b"].map(add_cluster).to_vec()).await;
    let sozu = FakeSozu::start(&[
        Outcome::Answer(
            ResponseStatus::Failure,
            "loading state: 1 ok messages, 0 errors, timed out: true, reverted entries: 1",
        ),
        Outcome::Answer(
            ResponseStatus::Failure,
            "Cannot open file at path /tmp/requests-0.json: Permission denied (os error 13)",
        ),
    ]);

    for _ in 0..2 {
        run_until_refused(&broker, &sozu).await;
        assert_eq!(broker.acknowledged(), Vec::<u64>::new());
    }

    run_until(&broker, &sozu, 100, 1, || broker.acknowledged().len() == 2).await;
    assert_eq!(sozu.batches(), [["a", "b"]; 3]);
}

/// Sōzu would refuse the same request each time: a connector that kept the
/// batch would never get past it.
#[tokio::test]
async fn a_batch_loaded_with_refused_requests_is_not_consumed_again() {
    let broker = Broker::start(["a", "b"].map(add_cluster).to_vec()).await;
    let sozu = FakeSozu::start(&[Outcome::Answer(
        ResponseStatus::Failure,
        "loading state: 1 ok messages, 1 errors, timed out: false, reverted entries: 1",
    )]);

    run_until_refused(&broker, &sozu).await;

    assert_eq!(sozu.batches(), [["a", "b"]]);
    assert_eq!(broker.acknowledged(), [0, 1]);
}

#[tokio::test]
async fn each_batch_is_acknowledged_once_loaded() {
    let broker = Broker::start(["a", "b", "c", "d", "e"].map(add_cluster).to_vec()).await;
    let sozu = FakeSozu::start(&[LOADED, Outcome::HangUp]);

    let outcome = timeout(DEADLINE, run(&broker, &sozu, 2, 3_600))
        .await
        .expect("the connector to stop in time");
    assert!(outcome.is_err(), "the second batch must stop the connector");
    assert_eq!(sozu.batches(), [["a", "b"]]);
    assert_eq!(broker.acknowledged(), [0, 1]);

    run_until(&broker, &sozu, 2, 1, || broker.acknowledged().len() == 5).await;
    assert_eq!(
        sozu.batches(),
        [vec!["a", "b"], vec!["c", "d"], vec!["e"]],
        "only what was not acknowledged must come again, in order"
    );
}

/// A batch file may hold private keys, and the connector left each one in its directory
/// until it stopped.
///
/// TO SEE THIS RED: remove no file in `PulsarConnector::recreate_batch_file`
/// (`crates/connectors/pulsar/src/svc/messaging/connector.rs`).
#[tokio::test]
async fn a_batch_file_goes_once_it_is_loaded() {
    let broker = Broker::start(["a", "b", "c"].map(add_cluster).to_vec()).await;
    let sozu = FakeSozu::start(&[]);

    run_until(&broker, &sozu, 1, 1, || {
        broker.acknowledged().len() == 3 && sozu.files_left() == 0
    })
    .await;
    assert_eq!(sozu.batches(), [["a"], ["b"], ["c"]]);
}

fn add_front(cluster_id: &str) -> Vec<u8> {
    Request::from(RequestType::AddTcpFrontend(RequestTcpFrontend {
        cluster_id: cluster_id.to_owned(),
        address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
        ..Default::default()
    }))
    .encode_to_vec()
}

/// What Sōzu received before the connector started: the state that deduplicates knows
/// nothing of it. A backend removed or added there was left out of the batch, and Sōzu
/// kept sending requests to a machine that was gone.
///
/// TO SEE THIS RED: in `PulsarConnector::is_redundant`, take any error of the state for a
/// redundant request.
#[tokio::test]
async fn a_change_to_what_an_earlier_run_sent_reaches_sozu() {
    let address = SocketAddress::new_v4(127, 0, 0, 1, 1026);
    let changes = [
        RequestType::RemoveBackend(RemoveBackend {
            cluster_id: String::from("a"),
            backend_id: String::from("old"),
            address,
        }),
        RequestType::AddBackend(AddBackend {
            cluster_id: String::from("a"),
            backend_id: String::from("new"),
            address,
            ..Default::default()
        }),
    ];
    let mut messages: Vec<_> = changes
        .map(|change| Request::from(change).encode_to_vec())
        .into();
    messages.extend([add_front("a"), add_front("a")]);
    let broker = Broker::start(messages).await;
    let sozu = FakeSozu::start(&[]);

    run_deduplicating(
        &broker,
        &sozu,
        wait_for(|| broker.acknowledged().len() == 4),
    )
    .await;

    assert_eq!(
        sozu.batches(),
        [["-backend old", "+backend new", "+front a"]],
        "only the second frontend is redundant"
    );
}

/// Sōzu starts again without a saved state, and the publisher sends its configuration
/// again. The connector left it out, since the Sōzu before had it.
///
/// TO SEE THIS RED: in `PulsarConnector::is_redundant`, leave the lifeline out.
#[tokio::test]
async fn a_restarted_sozu_receives_again_what_the_previous_one_had() {
    let broker = Broker::start(vec![add_front("a")]).await;
    let sozu = FakeSozu::start(&[]);

    run_deduplicating(&broker, &sozu, async {
        wait_for(|| broker.acknowledged().len() == 1).await;
        sozu.restart();
        // The second is redundant for the Sōzu that received the first.
        for acknowledged in 2..=3 {
            broker.publish(add_front("a")).await;
            wait_for(|| broker.acknowledged().len() == acknowledged).await;
        }
    })
    .await;

    assert_eq!(sozu.batches(), [["+front a"], ["+front a"]]);
}

/// Neither message goes to Sōzu, and neither may stay at the head of the topic.
#[tokio::test]
async fn messages_left_out_of_a_batch_are_acknowledged() {
    let order = Request::from(RequestType::HardStop(HardStop {})).encode_to_vec();
    let broker = Broker::start(vec![b"not a request".to_vec(), order]).await;
    let sozu = FakeSozu::start(&[]);

    run_until(&broker, &sozu, 100, 1, || broker.acknowledged().len() == 2).await;

    assert_eq!(sozu.batches(), Vec::<Vec<String>>::new());
}

/// Such a message is lost for good, and the packaged unit logs errors only.
#[tokio::test]
async fn each_message_left_out_of_a_batch_is_an_error_in_the_log() {
    capture_errors();
    let order = Request::from(RequestType::HardStop(HardStop {})).encode_to_vec();
    // The second is a request of a kind that this version does not know.
    let broker = Broker::start(vec![b"not a request".to_vec(), Vec::new(), order]).await;
    let sozu = FakeSozu::start(&[]);

    run_until(&broker, &sozu, 100, 1, || broker.acknowledged().len() == 3).await;

    assert_eq!(count_lines("skipping"), 3);
}

/// Sōzu reads a batch file through a buffer and stops at a record that does not
/// fit in it, on every attempt.
#[tokio::test]
async fn a_request_larger_than_sozu_reads_is_left_out() {
    let too_large = "x".repeat(2_000_000);
    let broker = Broker::start(["a", &too_large, "b"].map(add_cluster).to_vec()).await;
    let sozu = FakeSozu::start(&[]);

    run_until(&broker, &sozu, 100, 1, || broker.acknowledged().len() == 3).await;

    // The lengths alone, or a failure would print the whole request.
    let lengths: Vec<_> = sozu.batches().concat().iter().map(String::len).collect();
    assert_eq!(lengths, [1, 1]);
}

/// Once its first deadline had passed, the connector sent the requests one by
/// one as they came, and kept a processor busy, until the next deadline.
#[tokio::test]
async fn requests_wait_for_each_deadline() {
    let broker = Broker::start(vec![add_cluster("a")]).await;
    let sozu = FakeSozu::start(&[]);

    let publish = async {
        while broker.acknowledged().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
        for cluster_id in ["b", "c"] {
            broker.publish(add_cluster(cluster_id)).await;
            sleep(Duration::from_millis(100)).await;
        }
        // Until the test ends with the connector.
        std::future::pending::<()>().await
    };
    tokio::select! {
        () = run_until(&broker, &sozu, 100, 2, || broker.acknowledged().len() == 3) => {}
        () = publish => {}
    }

    assert_eq!(sozu.batches(), [vec!["a"], vec!["b", "c"]]);
}

/// The connector ended as if it had nothing left to do, with an exit code that
/// a service manager takes for a success. Sōzu then received nothing any more.
#[tokio::test]
async fn a_lost_broker_ends_the_connector_with_an_error() {
    let broker = Broker::start(["a", "b"].map(add_cluster).to_vec()).await;
    let sozu = FakeSozu::start(&[]);

    let (outcome, ()) = tokio::join!(
        timeout(DEADLINE, run_with_retries(&broker, &sozu, 100, 3_600, 0)),
        async {
            wait_for(|| broker.sent() == 2).await;
            broker.stop().await;
        }
    );

    assert_lost(&outcome.expect("the connector to stop in time"));
    assert_eq!(
        sozu.batches(),
        [["a", "b"]],
        "Sōzu must get what the connector had received"
    );
}

#[tokio::test]
async fn a_broker_that_comes_back_is_consumed_again() {
    let broker = Broker::start(["a", "b"].map(add_cluster).to_vec()).await;
    let sozu = FakeSozu::start(&[]);

    tokio::select! {
        outcome = run_with_retries(&broker, &sozu, 100, 1, 1_000) => {
            panic!("the connector must keep consuming, it ended with {outcome:?}")
        }
        () = async {
            wait_for(|| broker.acknowledged().len() == 2).await;
            // The broker stops before it stored the acknowledgement of "c", and
            // sends it again.
            broker.forgetful.store(true, Ordering::SeqCst);
            broker.publish(add_cluster("c")).await;
            wait_for(|| sozu.batches().concat().contains(&String::from("c"))).await;
            broker.stop().await;
            broker.store(add_cluster("d"));
            broker.restart();
            wait_for(|| broker.acknowledged().len() == 4).await;
        } => {}
    }

    assert_eq!(
        sozu.batches().concat(),
        ["a", "b", "c", "c", "d"],
        "the connector must go on from the last message acknowledged"
    );
}

#[tokio::test]
async fn a_broker_that_stays_lost_ends_the_connector_with_an_error() {
    let broker = Broker::start(vec![add_cluster("a")]).await;
    let sozu = FakeSozu::start(&[]);
    capture_errors();

    // More than two seconds of attempts, that is at least two deadlines.
    let (outcome, ()) = tokio::join!(
        timeout(DEADLINE, run_with_retries(&broker, &sozu, 100, 1, 30)),
        async {
            wait_for(|| broker.acknowledged().len() == 1).await;
            broker.stop().await;
        }
    );

    assert_lost(&outcome.expect("the connector to stop in time"));
    assert_eq!(
        count_lines("Lost the connection to the pulsar broker"),
        1,
        "an operator must be told, once"
    );
}

/// A cluster moves a topic from one of its brokers to another, to balance their
/// load for instance, and the first one keeps the connection open.
#[tokio::test]
async fn a_topic_that_moves_to_another_broker_is_followed() {
    let first = Broker::start(vec![add_cluster("a")]).await;
    let second = Broker::start_serving(first.topic.to_owned()).await;
    let sozu = FakeSozu::start(&[]);

    tokio::select! {
        outcome = run_with_retries(&first, &sozu, 100, 1, 1_000) => {
            panic!("the connector must keep consuming, it ended with {outcome:?}")
        }
        () = async {
            wait_for(|| first.acknowledged().len() == 1).await;
            first.hand_over(&second).await;
            first.store(add_cluster("b"));
            wait_for(|| first.acknowledged().len() == 2).await;
        } => {}
    }

    assert_eq!(sozu.batches(), [["a"], ["b"]]);
}

/// A cluster gives the topics of a broker that is gone to the others.
/// `magnetar` only opens the lost connection to the same address again, so that
/// the connector waited for this broker until its attempts were used up.
#[tokio::test]
async fn a_topic_whose_broker_is_gone_for_good_is_followed() {
    let first = Broker::start(vec![add_cluster("a")]).await;
    let second = Broker::start_serving(first.topic.to_owned()).await;
    first.topic.lock().expect("the topic").owner = second.url.to_owned();
    let sozu = FakeSozu::start(&[]);

    tokio::select! {
        outcome = run_with_retries(&first, &sozu, 100, 1, 1_000) => {
            panic!("the connector must keep consuming, it ended with {outcome:?}")
        }
        () = async {
            wait_for(|| first.acknowledged().len() == 1).await;
            second.stop().await;
            first.topic.lock().expect("the topic").owner = first.url.to_owned();
            first.store(add_cluster("b"));
            wait_for(|| first.acknowledged().len() == 2).await;
        } => {}
    }

    assert_eq!(sozu.batches(), [["a"], ["b"]]);
}

/// The connector looks the topic up through the broker of `url`, even while
/// another one serves it. With that connection given up, the connector waited
/// for ever once the topic had moved, without a line in the log.
#[tokio::test]
async fn a_topic_that_moves_after_the_broker_of_the_url_was_lost_is_followed() {
    let first = Broker::start(vec![add_cluster("a")]).await;
    let second = Broker::start_serving(first.topic.to_owned()).await;
    first.topic.lock().expect("the topic").owner = second.url.to_owned();
    let sozu = FakeSozu::start(&[]);

    tokio::select! {
        outcome = run_with_retries(&first, &sozu, 100, 1, 1) => {
            panic!("the connector must keep consuming, it ended with {outcome:?}")
        }
        () = async {
            wait_for(|| first.acknowledged().len() == 1).await;
            first.stop().await;
            // More than the one attempt that the connector may make.
            sleep(Duration::from_secs(1)).await;
            first.restart();
            second.hand_over(&first).await;
            first.store(add_cluster("b"));
            wait_for(|| first.acknowledged().len() == 2).await;
        } => {}
    }

    assert_eq!(sozu.batches(), [["a"], ["b"]]);
}

/// The broker of `url` is out of reach and the topic has another one: to look
/// for the first must not keep the connector from reading the second.
#[tokio::test]
async fn a_topic_is_read_while_the_broker_of_the_url_is_looked_for() {
    let first = Broker::start(vec![add_cluster("0")]).await;
    let second = Broker::start_serving(first.topic.to_owned()).await;
    first.topic.lock().expect("the topic").owner = second.url.to_owned();
    let sozu = FakeSozu::start(&[]);

    tokio::select! {
        outcome = run_with_retries(&first, &sozu, 100, 1, 1) => {
            panic!("the connector must keep consuming, it ended with {outcome:?}")
        }
        () = async {
            wait_for(|| first.acknowledged().len() == 1).await;
            first.stop_answering().await;
            // One second for each, and five if an attempt has to end before.
            let each_in_turn = async {
                for received in 1..=6 {
                    second.publish(add_cluster(&received.to_string())).await;
                    wait_for(|| first.acknowledged().len() == received + 1).await;
                }
            };
            timeout(DEADLINE, each_in_turn).await.expect("no wait for the first broker");
        } => {}
    }

    assert_eq!(sozu.batches().concat(), ["0", "1", "2", "3", "4", "5", "6"]);
}
