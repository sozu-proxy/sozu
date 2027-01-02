//! The datagrams between the machines of a simulation.
//!
//! `moonpool-core` 0.9 has streams and no UDP, and neither has its simulator. A
//! [`DatagramNetwork`] carries the datagrams instead, on the clock and with the random
//! source of the providers, so a seed gives the same run here as well.
//!
//! Every machine has the UDP sockets of a [`SimNetwork`], the peers of the worker as the
//! worker does: a backend loses what its queue has no room for, and a client is refused
//! where nobody listens, as on Linux. What lies between two of these kernels is only this:
//! a datagram takes some time, can be lost, and can come twice. Two of them cross when the
//! first takes longer.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    fmt, future,
    io::{self, ErrorKind},
    net::{IpAddr, SocketAddr},
    ops::RangeInclusive,
    pin::pin,
    rc::Rc,
    sync::Arc,
    task::{Poll, Wake, Waker},
    time::Duration,
};

use futures::future::select;
use moonpool_core::{LocalProviders, LocalTimeProvider, RandomProvider};
use sozu_proto::udp::{UdpNetwork, UdpProbeNetwork};

use crate::{
    alarm::Alarm,
    net::{Arrival, Datagram, SimNetwork, SimUdp},
};

/// What a network does to the datagrams. The answer of a machine where nobody listens
/// travels in the same way.
#[derive(Clone, Debug)]
pub struct Quality {
    /// How long one takes, in microseconds.
    pub micros: RangeInclusive<u64>,
    /// How often one is lost, and how often it comes twice, from 0 to 1.
    pub lost: f64,
    pub doubled: f64,
    /// They come together: at the end of each stretch of this many microseconds, all those
    /// that came during it. 1 lets each come when it wants.
    pub grain: u64,
}

impl Quality {
    /// Nothing is lost nor doubled, and all come in the order they left.
    pub fn perfect(micros: u64) -> Self {
        Quality {
            micros: micros..=micros,
            lost: 0.0,
            doubled: 0.0,
            grain: 1,
        }
    }
}

/// A datagram that came to the machine of a worker, or that left it.
#[derive(Clone, Debug)]
pub struct Crossing {
    pub at: Duration,
    pub datagram: Datagram,
    /// What became of one that came. `None` for one that left.
    pub arrival: Option<Arrival>,
}

impl fmt::Display for Crossing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Datagram { from, to, payload } = &self.datagram;
        write!(f, "{:?}, {from} to {to}: {} bytes", self.at, payload.len())?;
        match self.arrival {
            Some(arrival) => write!(f, ", {arrival:?}"),
            None => Ok(()),
        }
    }
}

/// The network that carries the datagrams, over the providers `P`. A clone is the same
/// network. Something has to run [`Self::carry`].
pub struct DatagramNetwork<P: LocalProviders> {
    shared: Rc<Shared<P>>,
}

struct Shared<P> {
    providers: P,
    quality: RefCell<Quality>,
    machines: RefCell<BTreeMap<IpAddr, Machine>>,
    /// What crossed the edge of the machine of a worker, once somebody wants to know.
    crossings: RefCell<Option<Vec<Crossing>>>,
    /// What is on its way, by when it comes, and then in the order it left.
    on_the_way: RefCell<BTreeMap<(Duration, u64), Parcel>>,
    /// How many left since the start.
    left: Cell<u64>,
    /// What tells [`DatagramNetwork::carry`] that something left.
    alarm: Arc<Alarm>,
    has_news: Cell<bool>,
}

/// What travels.
#[derive(Clone, Debug)]
enum Parcel {
    Datagram(Datagram),
    /// Nobody receives at `to` what `from` sent there.
    Refusal {
        from: SocketAddr,
        to: SocketAddr,
    },
}

struct Machine {
    kernel: SimNetwork,
    /// Whether the machine takes itself what came, when it wants to.
    is_worker: bool,
    /// What came, and the kernel of a worker does not know yet.
    came: VecDeque<Parcel>,
    /// Who waits for something to come.
    waiting: Vec<Waker>,
}

impl Parcel {
    /// The machine that it goes to.
    fn destination(&self) -> IpAddr {
        match self {
            Parcel::Datagram(datagram) => datagram.to.ip(),
            Parcel::Refusal { from, .. } => from.ip(),
        }
    }
}

impl<P: LocalProviders> DatagramNetwork<P> {
    pub fn new(providers: P, quality: Quality) -> Self {
        DatagramNetwork {
            shared: Rc::new(Shared {
                providers,
                quality: RefCell::new(quality),
                machines: RefCell::default(),
                crossings: RefCell::default(),
                on_the_way: RefCell::default(),
                left: Cell::new(0),
                alarm: Arc::default(),
                has_news: Cell::new(false),
            }),
        }
    }

    /// What becomes of the datagrams that leave from now on.
    pub fn set_quality(&self, quality: Quality) {
        *self.shared.quality.borrow_mut() = quality;
    }

    /// How many datagrams the queues of each socket hold at `machine`, as
    /// [`SimNetwork::set_udp_queues`] says.
    pub fn set_queues(&self, machine: IpAddr, receive: usize, send: usize) {
        let set = |its: &mut Machine| its.kernel.set_udp_queues(receive, send);
        self.shared.with(machine, set);
    }

    /// What came to a worker and what left it since the last call, in this order. The first
    /// call has this network keep it from then on.
    pub fn take_crossings(&self) -> Vec<Crossing> {
        let mut crossings = self.shared.crossings.borrow_mut();
        crossings.replace(Vec::new()).unwrap_or_default()
    }

    /// Bring the datagrams where they go, each when it is time. It never ends.
    pub async fn carry(&self) {
        let shared = &*self.shared;
        loop {
            let next = shared.hand_over();
            let comes = pin!(async {
                match next {
                    Some(delay) => drop(shared.providers.time().sleep(delay).await),
                    None => future::pending().await,
                }
            });
            let news = future::poll_fn(|cx| {
                shared.alarm.set_sleeper(cx.waker());
                match shared.has_news.take() {
                    true => Poll::Ready(()),
                    false => Poll::Pending,
                }
            });
            select(comes, news).await;
        }
    }

    /// Open a socket of a peer at `address`, whose port may be 0. The machine there appears
    /// with its first one.
    pub fn bind(&self, address: SocketAddr) -> io::Result<DatagramSocket<P>> {
        let ip = address.ip();
        let mut machines = self.shared.machines.borrow_mut();
        let machine = machines.entry(ip).or_insert_with(|| {
            let kernel = SimNetwork::new(0, 0);
            kernel.set_machine_address(ip);
            Machine::new(kernel, false)
        });
        assert!(!machine.is_worker, "a peer has its own machine");
        let kernel = machine.kernel.clone();
        let socket = kernel.bind_datagram(address, None);
        Ok(DatagramSocket {
            socket: socket.map_err(io::Error::other)?,
            kernel,
            machine: ip,
            shared: Rc::clone(&self.shared),
        })
    }

    /// A worker at `address` has the sockets of `kernel`. It takes what comes with
    /// [`Self::show`].
    pub(crate) fn add_worker(&self, address: IpAddr, kernel: &SimNetwork) {
        kernel.set_machine_address(address);
        let machine = Machine::new(kernel.clone(), true);
        let before = self.shared.machines.borrow_mut().insert(address, machine);
        assert!(before.is_none(), "{address} has a machine already");
    }

    /// The process of the worker is over. Its kernel goes on, and answers that nobody
    /// listens any more.
    pub(crate) fn remove_worker(&self, address: IpAddr) {
        self.show(address, usize::MAX);
        self.shared.with(address, |its| its.is_worker = false);
    }

    /// What the machine at `address` sent leaves, and `waker` wakes when something comes
    /// for it. How many came, and its kernel does not know yet.
    pub(crate) fn exchange(&self, address: IpAddr, waker: &Waker) -> usize {
        self.shared.send_from(address);
        self.shared.with(address, |its| {
            its.wake_later(waker);
            its.came.len()
        })
    }

    /// The first `count` that came reach the kernel of the worker.
    pub(crate) fn show(&self, address: IpAddr, count: usize) {
        let came: Vec<Parcel> = self.shared.with(address, |its| {
            let count = count.min(its.came.len());
            its.came.drain(..count).collect()
        });
        for parcel in came {
            self.shared.deliver(address, parcel);
        }
    }
}

impl<P: LocalProviders> Clone for DatagramNetwork<P> {
    fn clone(&self) -> Self {
        DatagramNetwork {
            shared: Rc::clone(&self.shared),
        }
    }
}

impl<P: LocalProviders> Shared<P> {
    fn with<T>(&self, address: IpAddr, does: impl FnOnce(&mut Machine) -> T) -> T {
        let mut machines = self.machines.borrow_mut();
        let its = machines.get_mut(&address);
        does(its.expect("the machine was added"))
    }

    /// Everything that is due reaches its machine. How long until the next.
    fn hand_over(&self) -> Option<Duration> {
        let now = self.providers.time().now();
        loop {
            let mut on_the_way = self.on_the_way.borrow_mut();
            let (&(at, _), _) = on_the_way.first_key_value()?;
            if at > now {
                return Some(at - now);
            }
            let (_, parcel) = on_the_way.pop_first()?;
            drop(on_the_way);
            self.reach(parcel);
        }
    }

    /// A parcel reaches its machine. One that nobody has answers nothing.
    fn reach(&self, parcel: Parcel) {
        let address = parcel.destination();
        let mut machines = self.machines.borrow_mut();
        let Some(machine) = machines.get_mut(&address) else {
            return;
        };
        let waiting = std::mem::take(&mut machine.waiting);
        if machine.is_worker {
            machine.came.push_back(parcel);
        } else {
            drop(machines);
            self.deliver(address, parcel);
        }
        waiting.into_iter().for_each(Waker::wake);
    }

    /// The kernel of the machine has the parcel.
    fn deliver(&self, address: IpAddr, parcel: Parcel) {
        let kernel = self.with(address, |its| its.kernel.clone());
        match parcel {
            Parcel::Datagram(datagram) => {
                let (from, to) = (datagram.from, datagram.to);
                let arrival = kernel.bring(datagram.clone());
                self.crosses(address, datagram, Some(arrival));
                if arrival == Arrival::Refused {
                    self.send(&Parcel::Refusal { from, to });
                }
            }
            Parcel::Refusal { from, to } => kernel.bring_refusal(from, to),
        }
    }

    /// What the sockets of the machine sent leaves.
    fn send_from(&self, address: IpAddr) {
        let kernel = self.with(address, |its| its.kernel.clone());
        for datagram in kernel.take_datagrams() {
            self.crosses(address, datagram.clone(), None);
            self.send(&Parcel::Datagram(datagram));
        }
    }

    /// Keep that `datagram` came to the machine at `address`, or left it, when it is the one
    /// of a worker.
    fn crosses(&self, address: IpAddr, datagram: Datagram, arrival: Option<Arrival>) {
        let mut crossings = self.crossings.borrow_mut();
        let Some(crossings) = crossings.as_mut() else {
            return;
        };
        if self.with(address, |its| its.is_worker) {
            crossings.push(Crossing {
                at: self.providers.time().now(),
                datagram,
                arrival,
            });
        }
    }

    /// `parcel` leaves: the network decides when it comes, and whether it does.
    fn send(&self, parcel: &Parcel) {
        let quality = self.quality.borrow();
        let random = self.providers.random();
        let happens = |often: f64| often > 0.0 && random.random_bool(often);
        if happens(quality.lost) {
            return;
        }
        let copies = 1 + usize::from(happens(quality.doubled));
        let now = self.providers.time().now();
        for _ in 0..copies {
            let (first, last) = (*quality.micros.start(), *quality.micros.end());
            let micros = match first == last {
                true => first,
                false => random.random_range(first..last + 1),
            };
            let nth = self.left.replace(self.left.get() + 1);
            let at = (now + Duration::from_micros(micros)).as_micros() as u64;
            let at = Duration::from_micros(at.next_multiple_of(quality.grain));
            self.on_the_way
                .borrow_mut()
                .insert((at, nth), parcel.clone());
        }
        self.has_news.set(true);
        self.alarm.wake_by_ref();
    }
}

impl Machine {
    fn new(kernel: SimNetwork, is_worker: bool) -> Self {
        Machine {
            kernel,
            is_worker,
            came: VecDeque::new(),
            waiting: Vec::new(),
        }
    }

    fn wake_later(&mut self, waker: &Waker) {
        if !self.waiting.iter().any(|its| its.will_wake(waker)) {
            self.waiting.push(waker.clone());
        }
    }
}

/// A UDP socket of a peer. Dropping it closes it.
pub struct DatagramSocket<P: LocalProviders> {
    kernel: SimNetwork,
    socket: SimUdp,
    machine: IpAddr,
    shared: Rc<Shared<P>>,
}

impl<P: LocalProviders> fmt::Debug for DatagramSocket<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} of {}", self.socket, self.machine)
    }
}

impl<P: LocalProviders> DatagramSocket<P> {
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.kernel.datagram_address(&self.socket)
    }

    /// Exchange datagrams with `peer` only. The socket then hears that nobody listens there.
    pub fn connect(&self, peer: SocketAddr) {
        self.kernel.connect_udp(&self.socket, peer);
    }

    pub fn send(&self, payload: &[u8]) -> io::Result<usize> {
        let sent = UdpProbeNetwork::send(&self.kernel, &self.socket, payload);
        self.shared.send_from(self.machine);
        sent
    }

    pub fn send_to(&self, payload: &[u8], to: SocketAddr) -> io::Result<usize> {
        let sent = self.kernel.send_to(&self.socket, payload, to);
        self.shared.send_from(self.machine);
        sent
    }

    /// The next datagram that is there, cut to the size of `buffer`, with who sent it.
    pub fn try_recv_from(&self, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.kernel.recv_from(&self.socket, buffer)
    }

    /// The same, once there is one.
    pub async fn recv_from(&self, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        future::poll_fn(|cx| match self.try_recv_from(buffer) {
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                let waker = cx.waker();
                self.shared.with(self.machine, |its| its.wake_later(waker));
                Poll::Pending
            }
            received => Poll::Ready(received),
        })
        .await
    }
}
