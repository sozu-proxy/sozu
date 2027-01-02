//! A worker, its loop, and its main process.

use std::{
    future,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    marker::PhantomData,
    mem,
    sync::Arc,
    task::{Poll, Wake, Waker},
    time::{Duration, Instant, SystemTime},
};

use moonpool_core::{LocalProviders, LocalTimeProvider};
use moonpool_walk::Rng;
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        Event, InitialState, ResponseStatus, ServerConfig, WorkerRequest, WorkerResponse,
        request::RequestType, response_content::ContentType,
    },
    ready::Ready,
    scm_socket::{Listeners, ScmSocketError},
};
use sozu_proto::{
    Token,
    clock::GivenClock,
    runtime::{Handoff, Runtime},
    server::{ServerError, Worker},
    turn::AfterTurn,
};

use crate::{
    MoonpoolNetwork,
    alarm::Alarm,
    socket::{Kernel, Socket},
};

/// The room of each direction of the channel, as Linux gives it to a Unix socket.
const CHANNEL_ROOM: usize = 212_992;

/// The date at which every worker starts: the first day of 2027.
const START: Duration = Duration::from_secs(1_798_761_600);

/// The runtime of a [`MoonpoolWorker`], as `sozu-lib` names the parts of one.
pub struct Moonpool<P>(PhantomData<P>);

impl<P: LocalProviders> Runtime for Moonpool<P> {
    type Network = MoonpoolNetwork<P>;
    type Channel = Socket;
    type Handoff = Nothing;

    /// The simulator has one thread. No time passes on its clock meanwhile.
    fn run_aside(_name: &'static str, work: fn()) -> io::Result<()> {
        work();
        Ok(())
    }
}

/// The handoff of a worker that replaces nobody, and that nobody replaces.
#[derive(Debug)]
pub struct Nothing;

impl Handoff for Nothing {
    fn set_blocking(&mut self, _blocking: bool) -> Result<(), ScmSocketError> {
        Ok(())
    }

    fn send_listeners(&self, _listeners: &Listeners) -> Result<(), ScmSocketError> {
        Ok(())
    }

    fn receive_listeners(&self) -> Result<Listeners, ScmSocketError> {
        Ok(Listeners::default())
    }

    fn receive_listener_batches(&self) -> Result<Listeners, ScmSocketError> {
        Ok(Listeners::default())
    }
}

/// A whole worker, the one that `Server` runs on mio in production, over a
/// [`MoonpoolNetwork`] and the clock of its providers.
///
/// It takes the clock of its thread (`sozu_proto::clock`) for as long as it lives. The
/// timers and the metrics of a worker belong to its thread too, so give each worker a
/// thread of its own: what one leaves behind would show in the next.
pub struct MoonpoolWorker<P: LocalProviders> {
    worker: Worker<Moonpool<P>>,
    network: MoonpoolNetwork<P>,
    clock: GivenClock,
    /// What the time of the providers was when `clock` was last set.
    told: Duration,
    main: Arc<Alarm>,
}

impl<P: LocalProviders> MoonpoolWorker<P> {
    /// A worker that has what `config` and `state` say, and its main process.
    pub fn new(
        network: MoonpoolNetwork<P>,
        config: ServerConfig,
        state: InitialState,
    ) -> Result<(Self, MainProcess), ServerError> {
        let clock = GivenClock::new(Instant::now(), SystemTime::UNIX_EPOCH + START);
        let told = network.time().now();
        let kernel = Kernel {
            sizes: [CHANNEL_ROOM; 2],
            cuts: false,
            only_changes: false,
        };
        let (its, main) = Socket::pair(kernel, Rng::new(0));
        network.watch_channel(its.duplicate());
        main.watch();
        let sizes = (config.command_buffer_size, config.max_command_buffer_size);
        let channel = Channel::with_stream(its, sizes.0, sizes.1);
        let worker =
            Worker::try_new_from_config(network.clone(), channel, Nothing, config, state, false)?;
        let main = MainProcess {
            channel: Channel::with_stream(main, sizes.0, sizes.1),
            worker: Waker::from(network.alarm()),
            alarm: Arc::default(),
            asked: 0,
            news: Vec::new(),
        };
        let worker = MoonpoolWorker {
            worker,
            network,
            clock,
            told,
            main: Arc::clone(&main.alarm),
        };
        Ok((worker, main))
    }

    /// Serve until the main process has the worker stop, or goes away. What the worker
    /// wrote before that still leaves.
    ///
    /// # Panics
    ///
    /// When a wait ends with neither an event nor its deadline.
    pub async fn run(mut self) -> Story {
        let mut story = Story::default();
        self.worker.start();
        loop {
            self.tell_the_time();
            let timeout = self.worker.before_wait();
            let events = self.network.epoll_wait(timeout).await;
            let waited = self.tell_the_time();
            assert!(
                !events.is_empty() || timeout.is_some_and(|timeout| waited >= timeout),
                "nothing woke the worker {waited:?} into a wait of {timeout:?}"
            );
            story.tell(self.told, timeout, &events);
            let after = self.worker.turn(events);
            // It may have answered.
            self.main.wake_by_ref();
            match after {
                AfterTurn::Wait => {}
                AfterTurn::Stop => break,
            }
        }
        drop(self.worker);
        self.network.close_channel();
        self.main.wake();
        self.network.drain().await;
        story
    }

    /// Set the clock of the thread, and answer how much time passed since the last time.
    fn tell_the_time(&mut self) -> Duration {
        let now = self.network.time().now();
        let passed = now - self.told;
        self.clock.advance(passed);
        self.told = now;
        passed
    }
}

/// What the runtime told a worker, from its first turn to its last. Two runs of one seed
/// have the same.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Story {
    /// How many turns there were.
    pub turns: u64,
    /// A digest of when each one came, how long the worker was ready to wait for it, and
    /// its events, in their order.
    pub digest: u64,
}

impl Story {
    fn tell(&mut self, now: Duration, timeout: Option<Duration>, events: &[(Token, Ready)]) {
        self.turns += 1;
        // Its keys are always the same.
        let mut hasher = DefaultHasher::new();
        (self.digest, now, timeout).hash(&mut hasher);
        for (Token(token), ready) in events {
            (token, ready.0).hash(&mut hasher);
        }
        self.digest = hasher.finish();
    }
}

/// The other end of the channel of a [`MoonpoolWorker`]. The worker stops when this is
/// dropped, as when its main process dies.
pub struct MainProcess {
    channel: Channel<WorkerRequest, WorkerResponse, Socket>,
    worker: Waker,
    alarm: Arc<Alarm>,
    asked: usize,
    news: Vec<Event>,
}

impl MainProcess {
    /// Give an order to the worker, and wait for the end of it. `None` when the worker
    /// stopped without an answer.
    pub async fn ask(&mut self, order: RequestType) -> Option<WorkerResponse> {
        self.asked += 1;
        let id = self.asked.to_string();
        let request = WorkerRequest::new(id.clone(), order.into());
        self.channel.write_message(&request).ok()?;
        future::poll_fn(|cx| {
            self.alarm.set_sleeper(cx.waker());
            let is_open = self.exchange();
            while let Some(answer) = self.next_answer() {
                if answer.id == id {
                    return Poll::Ready(Some(answer));
                }
            }
            if !is_open && !self.channel.readiness().is_readable() {
                return Poll::Ready(None);
            }
            Poll::Pending
        })
        .await
    }

    /// The events that the worker told since the last call. It does not know that somebody
    /// looks.
    pub fn news(&mut self) -> Vec<Event> {
        self.exchange();
        while self.next_answer().is_some() {}
        mem::take(&mut self.news)
    }

    /// Move what waits in the channel. `false` when the worker is not there any more.
    fn exchange(&mut self) -> bool {
        let events = self.channel.sock.poll();
        self.channel.handle_events(events);
        let moved = self.channel.run();
        self.worker.wake_by_ref();
        moved.is_ok()
    }

    /// The end of an order among what came, and the events before it go to the news.
    fn next_answer(&mut self) -> Option<WorkerResponse> {
        loop {
            let answer = self.channel.read_message().ok()?;
            if answer.status() != ResponseStatus::Processing {
                return Some(answer);
            }
            let content = answer.content.and_then(|content| content.content_type);
            if let Some(ContentType::Event(event)) = content {
                self.news.push(event);
            }
        }
    }
}
