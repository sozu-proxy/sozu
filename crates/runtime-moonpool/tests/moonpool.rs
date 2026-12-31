//! What a socket of Linux cannot show of a [`MoonpoolNetwork`]: when its wait ends, what
//! arrives while the worker works, how a crowd is held back. And what Moonpool 0.9 does
//! otherwise than Linux, for the comparison of `linux.rs` plays it itself or leaves it
//! out.

mod machines;

use std::{
    future::Future,
    io::ErrorKind,
    net::Shutdown,
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll, Waker},
    time::Duration,
};

use moonpool_core::TcpListenerTrait;
use moonpool_sim::set_sim_seed;
use sozu_command_lib::ready::Ready;
use sozu_proto::{
    Interest, Token,
    socket::SocketResult,
    transport::{Network, Transport},
};
use sozu_runtime_moonpool::net::{Ending, Phase, SimStream};

use machines::{Bell, Machines, PEER, PeerStream, WORKER, poll_once};

const BOTH: Interest = Interest::READABLE.add(Interest::WRITABLE);

/// A connection that a client opened and the worker accepted.
fn accepted(machines: &Machines) -> (PeerStream, SimStream) {
    let listener = machines.network.listen(WORKER, None).expect("a listener");
    machines.settle();
    let peer = machines.connect(WORKER).expect("the client connects");
    machines.settle();
    let accepted = Network::accept(&machines.network, &listener);
    (peer, accepted.expect("a client waits").0)
}

/// The proof that forgotten wake-ups are found stands on this: the worker sleeps through
/// everything that its epoll does not tell it, however much the network rings.
///
/// To SEE THIS RED: in `MoonpoolNetwork::epoll_wait`, return when the alarm rang.
#[test]
fn a_wait_ends_with_an_event_or_its_deadline_and_nothing_else() {
    let machines = Machines::new(4096, 4096);
    let (mut peer, mut stream) = accepted(&machines);
    let mut wait = pin!(machines.network.epoll_wait(None));
    assert!(poll_once(wait.as_mut()).is_pending());
    Machines::write(&mut peer, b"for nobody").expect("some room");
    while machines.step() {
        assert!(poll_once(wait.as_mut()).is_pending(), "nobody watches");
    }
    let unread = |stream: &SimStream| machines.network.kernel().connection(stream.id()).unread;
    assert_eq!(unread(&stream), 10, "the bytes arrived all the same");

    let network = machines.network.clone();
    network
        .register(&mut stream, Token(1), Interest::READABLE)
        .expect("a registration");
    let Poll::Ready(events) = poll_once(wait) else {
        panic!("epoll looks at once at what it is asked to watch");
    };
    assert_eq!(events, [(Token(1), Ready::READABLE)]);

    // What is left unread is no event, and the bytes of another connection are none
    // either.
    let before = machines.now();
    let timeout = Duration::from_millis(250);
    let events = machines.worker_waits(Some(timeout));
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(machines.now() - before, timeout);
}

/// On a real machine bytes also arrive between two calls that the worker makes in one
/// turn. A read that found less than the buffer, and the next one something again, is a
/// story that a network which only moves while the worker waits never tells.
///
/// To SEE THIS RED: in `Wire::while_the_worker_works`, never show what is held.
#[test]
fn part_of_what_arrives_shows_while_the_worker_works() {
    let mut in_the_same_turn = 0;
    for seed in 0..50 {
        set_sim_seed(seed);
        let machines = Machines::new(4096, 4096);
        machines.network.arrive_in_two_parts(1.0);
        let (mut peer, mut stream) = accepted(&machines);
        machines
            .network
            .register(&mut stream, Token(1), Interest::READABLE)
            .expect("a registration");
        let sent: Vec<u8> = (0..100).collect();
        Machines::write(&mut peer, &sent).expect("some room");

        let events = machines.worker_waits(None);
        assert_eq!(events, [(Token(1), Ready::READABLE)]);
        let mut received: Vec<u8> = Vec::new();
        for _ in 0..8 {
            let mut buf = [0; 200];
            let (size, result) = stream.socket_read(&mut buf);
            assert_eq!(result, SocketResult::WouldBlock);
            in_the_same_turn += usize::from(size > 0 && !received.is_empty());
            received.extend(&buf[..size]);
        }
        assert_eq!(received, sent, "seed {seed}");
        // The second part woke the socket, as every part does. It is read by now.
        assert!(machines.events().is_empty(), "nothing is left to tell");
    }
    assert_eq!(
        in_the_same_turn, 50,
        "each second part came during the turn"
    );
}

/// A worker that makes no call in its turn hears of the second part by the next wait.
#[test]
fn a_worker_that_makes_no_call_waits_for_nothing_that_is_held() {
    let machines = Machines::new(4096, 4096);
    machines.network.arrive_in_two_parts(1.0);
    let (mut peer, mut stream) = accepted(&machines);
    machines
        .network
        .register(&mut stream, Token(1), Interest::READABLE)
        .expect("a registration");
    Machines::write(&mut peer, &[1; 100]).expect("some room");
    Machines::end(&mut peer).expect("an open connection");
    // All of it is there before the worker waits.
    while machines.step() {}
    let told = [machines.worker_waits(None), machines.worker_waits(None)];
    assert_eq!(told[0], [(Token(1), Ready::READABLE)], "the first part");
    let last = told[1][0].1;
    assert!(last.is_readable() && last.is_hup(), "the rest: {told:?}");
    let mut buf = [0; 200];
    let reads = [stream.socket_read(&mut buf), stream.socket_read(&mut buf)];
    assert_eq!(
        reads,
        [(100, SocketResult::WouldBlock), (0, SocketResult::Closed)]
    );
}

/// The network holds the second part of what came, and nobody is told of the first one.
/// It has to go on listening to the peer: a reset is told whatever is watched.
///
/// To SEE THIS RED: in `MoonpoolNetwork::poll_events`, go to sleep on what is held.
#[test]
fn what_is_held_does_not_hide_what_comes_behind() {
    let machines = Machines::new(4096, 4096);
    machines.network.arrive_in_two_parts(1.0);
    let (mut peer, mut stream) = accepted(&machines);
    machines
        .network
        .register(&mut stream, Token(1), Interest::WRITABLE)
        .expect("a registration");
    assert_eq!(machines.events(), [(Token(1), Ready::WRITABLE)]);
    let bell = Arc::new(Bell::default());
    let waker = Waker::from(Arc::clone(&bell));
    let mut wait = pin!(machines.network.epoll_wait(None));
    let mut look = || {
        let mut cx = Context::from_waker(&waker);
        wait.as_mut().poll(&mut cx)
    };
    assert!(look().is_pending());

    Machines::write(&mut peer, &[1; 100]).expect("some room");
    while machines.step() {
        if bell.take() {
            assert!(look().is_pending(), "nobody watches for bytes");
        }
    }
    machines.reset(&peer);
    while machines.step() {}
    assert!(bell.take(), "nobody listens to the peer any more");
    let Poll::Ready(events) = look() else {
        panic!("a reset is an event for whatever is watched");
    };
    assert!(events[0].1.is_error(), "{events:?}");
}

/// Both ways: what the worker does not read fills its buffer, then the window of its
/// peer, and then the peer has to wait.
#[test]
fn whoever_does_not_read_holds_the_other_back() {
    let machines = Machines::new(4096, 4096);
    let (mut peer, mut stream) = accepted(&machines);
    let mut sent = 0;
    loop {
        let size = Machines::write(&mut peer, &[1; 1000]).expect("an open connection");
        sent += size;
        machines.settle();
        if size == 0 {
            break;
        }
    }
    assert_eq!(sent, 4096 + 64 * 1024, "the buffer and the window");
    let mut buf = [0; 1000];
    assert_eq!(stream.raw_read(&mut buf).expect("some bytes"), 1000);
    machines.settle();
    let more = Machines::write(&mut peer, &[1; 5000]).expect("an open connection");
    assert_eq!(more, 1000, "what the worker read made room for as much");

    let mut written = 0;
    while let Ok(size) = stream.raw_write(&[2; 1000]) {
        written += size;
        machines.settle();
    }
    assert_eq!(written, 4096 + 64 * 1024, "the window and the buffer");
    machines
        .network
        .register(&mut stream, Token(1), Interest::WRITABLE)
        .expect("a registration");
    assert!(machines.events().is_empty(), "there is no room");
    let (received, _) = Machines::read(&mut peer);
    assert_eq!(received.len(), 64 * 1024);
    let events = machines.worker_waits(None);
    assert_eq!(events, [(Token(1), Ready::WRITABLE)]);
}

/// The queue of the worker is full, then the one of Moonpool in front of it, and then a
/// client waits, as one of Linux whose `SYN` is dropped. None is lost, and each one that
/// comes in wakes the worker.
#[test]
fn a_full_queue_keeps_the_clients_waiting() {
    let machines = Machines::new(4096, 4096);
    machines.set_backlog(1);
    machines.network.kernel().set_backlog(0);
    let mut listener = machines.network.listen(WORKER, None).expect("a listener");
    machines
        .network
        .register_listener(&mut listener, Token(1))
        .expect("a registration");
    machines.settle();
    let mut clients: Vec<_> = (0..4).map(|_| machines.start_to_connect(WORKER)).collect();
    let mut connected = Vec::new();
    let mut served = 0;
    for turn in 0..5 {
        for _ in 0..3 {
            clients.retain_mut(|client| match poll_once(client.as_mut()) {
                Poll::Ready(stream) => {
                    connected.push(stream.expect("nobody is refused"));
                    false
                }
                Poll::Pending => true,
            });
            machines.settle();
        }
        let waiting = machines.network.kernel().listeners()[0].queue.len();
        assert_eq!(waiting, usize::from(turn < 4), "turn {turn}");
        assert_eq!(connected.len(), (served + 2).min(4), "turn {turn}");
        let told = machines.events();
        if turn < 4 {
            assert_eq!(told, [(Token(1), Ready::READABLE)], "turn {turn}");
            let accepted = Network::accept(&machines.network, &listener);
            drop(accepted.expect("a client waits"));
            served += 1;
        } else {
            assert!(told.is_empty());
        }
    }
}

#[test]
fn a_worker_gives_up_a_connect() {
    let machines = Machines::new(4096, 4096);
    let listener = machines.listen(PEER);
    let stream = machines.network.dial(PEER, None).expect("a connect");
    machines.network.carry();
    let id = stream.id();
    drop(stream);
    machines.settle();
    assert_eq!(
        machines.network.kernel().connection(id).phase,
        Phase::Closed
    );
    assert!(
        poll_once(pin!(listener.accept())).is_pending(),
        "nobody came"
    );
}

#[test]
fn there_is_no_unix_socket() {
    let machines = Machines::new(4096, 4096);
    let dialed = machines.network.dial(PEER, Some("/backend"));
    let error = dialed.map(|_| ()).map_err(|error| error.kind());
    assert_eq!(error, Err(ErrorKind::Unsupported));
}

/// Moonpool 0.9: a peer that closed its socket takes what comes and says nothing. Linux
/// answers with a reset, which `linux.rs` plays. A worker that writes to a backend that
/// is gone does not hear it here.
#[test]
fn moonpool_swallows_what_comes_for_a_closed_socket() {
    let machines = Machines::new(4096, 4096);
    let (peer, mut stream) = accepted(&machines);
    drop(peer);
    machines.settle();
    for _ in 0..3 {
        assert_eq!(stream.raw_write(b"hello?").expect("some room"), 6);
        machines.settle();
    }
    let view = machines.network.kernel().connection(stream.id());
    assert_eq!((view.phase, view.error), (Phase::Established, None));
}

/// Moonpool 0.9: a machine that resets a connection drops what it did not read, and its
/// window opens before the reset arrives. `Connection::differs` of `linux.rs` leaves that
/// out.
#[test]
fn moonpool_gives_a_window_back_before_a_reset() {
    let machines = Machines::new(4096, 4096);
    let (peer, mut stream) = accepted(&machines);
    while stream.raw_write(&[2; 1000]).is_ok() {
        machines.settle();
    }
    stream
        .shutdown(Shutdown::Write)
        .expect("an open connection");
    machines.settle();
    let view = machines.network.kernel().connection(stream.id());
    assert_eq!((view.unsent, view.ending), (4096, None));
    machines.reset(&peer);
    machines.settle();
    let view = machines.network.kernel().connection(stream.id());
    assert_eq!((view.unsent, view.ending), (0, Some(Ending::Fin)));
}

/// Moonpool 0.9: a reset takes back what arrived before it, and that nobody read yet.
/// Linux lets the application read it first. Here the peer is the one that loses it: the
/// worker's side takes what arrives as long as its buffer has room.
#[test]
fn moonpool_loses_what_came_before_a_reset() {
    let machines = Machines::new(4096, 4096);
    let (mut peer, mut stream) = accepted(&machines);
    Machines::write(&mut peer, b"unread").expect("some room");
    machines.settle();
    assert_eq!(stream.raw_write(b"an answer").expect("some room"), 9);
    machines.settle();
    // With bytes left to read, this is a reset.
    drop(stream);
    machines.settle();
    let (received, ending) = Machines::read(&mut peer);
    assert_eq!((received.len(), ending), (0, Some(Ending::Reset)));
}

/// Moonpool 0.9: no waker announces a reset to somebody who does not wait for a byte,
/// because the stream ended or because there is no room. The worker is told when anything
/// else rings, a timer for one.
#[test]
fn moonpool_only_rings_for_a_reset_when_a_read_waits() {
    for ends in [true, false] {
        let machines = Machines::new(4096, 4096);
        let (mut peer, mut stream) = accepted(&machines);
        machines
            .network
            .register(&mut stream, Token(1), BOTH)
            .expect("a registration");
        if ends {
            Machines::end(&mut peer).expect("an open connection");
        } else {
            Machines::write(&mut peer, &[1; 4096]).expect("some room");
        }
        machines.settle();
        assert_eq!(machines.events().len(), 1, "the end, or the bytes");

        let bell = Arc::new(Bell::default());
        let waker = Waker::from(Arc::clone(&bell));
        let mut wait = pin!(machines.network.epoll_wait(None));
        let look = |wait: Pin<&mut _>| {
            let mut cx = Context::from_waker(&waker);
            Future::poll(wait, &mut cx)
        };
        assert!(look(wait.as_mut()).is_pending());
        machines.reset(&peer);
        while machines.step() {}
        assert!(!bell.take(), "it rang, ends {ends}");
        let Poll::Ready(events) = look(wait) else {
            panic!("it is there for who looks, ends {ends}");
        };
        assert!(events[0].1.is_error(), "{events:?}, ends {ends}");
    }
}

/// Without [`MoonpoolNetwork::reset_with`] the peer of a connection that the worker
/// resets sees an end of stream, when Moonpool holds nothing that the worker did not
/// read.
///
/// [`MoonpoolNetwork::reset_with`]: sozu_runtime_moonpool::MoonpoolNetwork::reset_with
#[test]
fn moonpool_cannot_be_asked_for_a_reset() {
    let machines = Machines::new(4096, 4096);
    machines.network.reset_with(drop);
    let (mut peer, stream) = accepted(&machines);
    Machines::write(&mut peer, b"unread").expect("some room");
    machines.settle();
    drop(stream);
    machines.settle();
    assert_eq!(Machines::read(&mut peer), (Vec::new(), Some(Ending::Fin)));
}
