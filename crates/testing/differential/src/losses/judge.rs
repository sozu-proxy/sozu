//! Whether a worker may do what it did with the datagrams that came.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    net::SocketAddr,
    ops::RangeInclusive,
    time::Duration,
};

use sozu_lib::metrics::names::udp as names;
use sozu_runtime_moonpool::{Crossing, net::Arrival};

use super::{LARGEST, LASTS, Losses};
use crate::{Counters, flows::Header, play::proxy_datagram};

/// How late a flow may end: the timers of a worker have a coarse grain, and a datagram may
/// wait for room before it leaves.
const LATE: Duration = Duration::from_millis(600);

/// How long a datagram stays in the worker at the most. The turns of a worker take no time on
/// a virtual clock, so it only waits for those before it.
const PASSES: Duration = Duration::from_millis(10);

/// A datagram that came to the worker.
struct Came {
    from: SocketAddr,
    payload: Vec<u8>,
    /// When each copy that was not passed on yet came, and which crossing that was.
    left: VecDeque<(Duration, u64)>,
}

impl Came {
    /// The worker passes one on at `now`, soon after it came. What the worker dropped stays
    /// here, so the last copies count. The answer is the first crossing that brought a copy
    /// that may be this one.
    fn passes(&mut self, now: Duration) -> Result<u64, String> {
        let first = self.left.front().map(|(_, nth)| *nth);
        match (first, self.left.pop_back()) {
            (Some(first), Some((came, _))) if now <= came + PASSES => Ok(first),
            (_, came) => Err(format!("what came at {came:?} leaves at {now:?}")),
        }
    }
}

/// A flow, by the port of the worker that it has. No port comes back in one run.
#[derive(Debug)]
struct Flow {
    client: SocketAddr,
    backend: SocketAddr,
    requests: u32,
    replies: u32,
    /// How many answers came for it.
    answers: u32,
    /// How many datagrams of its client had come before it began.
    before: u32,
    used: Duration,
    /// Its client spoke last.
    waits_for_its_backend: bool,
    /// The crossing that brought its first answer to its client.
    answered: Option<u64>,
    /// Its client spoke behind an answer.
    is_conversation: bool,
}

/// What came from a client.
#[derive(Default)]
struct Heard {
    count: u32,
    last: Duration,
}

/// What a worker did so far.
pub struct Judge<'a> {
    losses: &'a Losses,
    front: SocketAddr,
    backends: BTreeSet<SocketAddr>,
    /// What clients sent, and what backends did, by the first bytes, which say which one it
    /// is. The answers are those that came to a flow.
    words: BTreeMap<Vec<u8>, Came>,
    answers: BTreeMap<(u16, Vec<u8>), Came>,
    flows: BTreeMap<u16, Flow>,
    /// The last flow of each client.
    current: BTreeMap<SocketAddr, u16>,
    /// The datagrams of each client that the listener takes.
    heard: BTreeMap<SocketAddr, Heard>,
    /// How many came to the listener, and to the flows.
    came: [i64; 2],
    /// How many left it for a backend, and for a client.
    left: [i64; 2],
    /// How many crossed.
    crossings: u64,
}

/// The bytes that say which datagram it is.
fn name(payload: &[u8]) -> Vec<u8> {
    payload[..payload.len().min(5)].to_vec()
}

impl<'a> Judge<'a> {
    pub fn new(losses: &'a Losses, front: SocketAddr, backends: &[SocketAddr]) -> Self {
        Judge {
            losses,
            front,
            backends: backends.iter().copied().collect(),
            words: BTreeMap::new(),
            answers: BTreeMap::new(),
            flows: BTreeMap::new(),
            current: BTreeMap::new(),
            heard: BTreeMap::new(),
            came: [0; 2],
            left: [0; 2],
            crossings: 0,
        }
    }

    /// How many datagrams of clients the worker passed on.
    pub fn passed_on(&self) -> i64 {
        self.left[0]
    }

    /// Something came to the worker, or left it.
    pub fn sees(&mut self, crossing: Crossing) -> Result<(), String> {
        let Crossing {
            at,
            datagram,
            arrival,
        } = crossing;
        let (from, to, payload) = (datagram.from, datagram.to, datagram.payload);
        self.crossings += 1;
        let nth = self.crossings;
        match arrival {
            Some(Arrival::Queued) if to == self.front => {
                self.came[0] += 1;
                if (1..=LARGEST).contains(&payload.len()) {
                    let heard = self.heard.entry(from).or_default();
                    (heard.count, heard.last) = (heard.count + 1, at);
                }
                keep(&mut self.words, name(&payload), (at, nth), from, payload);
                Ok(())
            }
            Some(Arrival::Queued) => {
                self.came[1] += 1;
                let flow = self.flows.get_mut(&to.port());
                let Some(flow) = flow.filter(|its| its.backend == from) else {
                    return Err(format!("{to} takes what {from} says"));
                };
                flow.answers += 1;
                let key = (to.port(), name(&payload));
                keep(&mut self.answers, key, (at, nth), from, payload);
                Ok(())
            }
            Some(_) => Ok(()),
            None if from == self.front => self.answers(at, to, &payload),
            None => self.forwards(at, from.port(), to, &payload),
        }
    }

    /// `flow` is over at `now`, or may be.
    fn may_be_over(&self, flow: &Flow, now: Duration) -> bool {
        let contract = &self.losses.contract;
        let is_reached = |most: u32, count: u32| most > 0 && count >= most;
        // A flow counts what it could not send as well, and what waits.
        let (requests, replies) = match self.losses.may_lose() {
            true => (self.heard[&flow.client].count - flow.before, flow.answers),
            false => (flow.requests, flow.replies),
        };
        is_reached(contract.requests, requests)
            || is_reached(contract.replies, replies)
            || now >= flow.used + *self.lasts(flow).start()
            || (self.losses.most.is_some() && !flow.is_conversation)
    }

    /// How long `flow` lasts once it was used, by who spoke last. Nobody knows who it was
    /// where the worker holds back what it cannot send yet, or loses it.
    fn lasts(&self, flow: &Flow) -> RangeInclusive<Duration> {
        let (front, back) = LASTS;
        let (first, last) = match flow.waits_for_its_backend {
            _ if self.losses.may_lose() => (front.min(back), front.max(back)),
            true => (front, front),
            false => (back, back),
        };
        Duration::from_secs(first.into())..=Duration::from_secs(last.into())
    }

    /// `flow` is over at `now` for sure.
    fn is_over(&self, flow: &Flow, now: Duration) -> bool {
        let most = self.losses.contract.replies;
        // What could not leave made it last as well.
        let used = match self.losses.may_lose() {
            true => flow.used.max(self.heard[&flow.client].last),
            false => flow.used,
        };
        (most > 0 && flow.replies >= most) || now > used + *self.lasts(flow).end() + LATE
    }

    /// The client of `flow` had said at `now` all that ends it.
    fn has_heard_all(&self, flow: &Flow, now: Duration) -> bool {
        let most = self.losses.contract.requests;
        most > 0 && flow.requests >= most && now >= flow.used
    }

    /// The worker sends `payload` to a backend from its `port`.
    fn forwards(
        &mut self,
        at: Duration,
        port: u16,
        to: SocketAddr,
        payload: &[u8],
    ) -> Result<(), String> {
        self.left[0] += 1;
        let (header, said) = match payload.strip_prefix(b"\r\n\r\n\0\r\nQUIT\n") {
            Some(_) => payload.split_at(28),
            None => payload.split_at(0),
        };
        let word = self.words.get_mut(&name(said));
        let Some(word) = word.filter(|its| !its.left.is_empty() && its.payload == said) else {
            return Err(format!("{to} gets what nobody said: {payload:?}"));
        };
        let came = word.passes(at)?;
        let client = word.from;
        if said.len() > LARGEST {
            return Err(format!("{} bytes pass", said.len()));
        }
        if !self.flows.contains_key(&port) {
            self.opens(at, port, client, to)?;
        }
        let flow = &self.flows[&port];
        if (flow.client, flow.backend) != (client, to) {
            return Err(format!("{client} speaks to {to} in {flow:?}"));
        }
        if self.is_over(flow, at) || self.has_heard_all(flow, at) {
            return Err(format!("{flow:?} goes on at {at:?}"));
        }
        let is_presented = match self.losses.contract.header {
            Header::None => false,
            Header::First => flow.requests == 0,
            Header::Every => true,
        };
        let wanted = match is_presented {
            true => proxy_datagram(client, self.front),
            false => Vec::new(),
        };
        if header != wanted {
            return Err(format!("the header {header:?} comes in {flow:?}"));
        }
        let may_wait = self.losses.may_lose();
        let flow = self.flows.get_mut(&port).expect("it is there");
        flow.requests += 1;
        // What waited for room leaves behind the answers that the worker read meanwhile: it
        // has to have come behind one.
        flow.is_conversation |= flow.answered.is_some_and(|its| !may_wait || its < came);
        flow.used = at;
        flow.waits_for_its_backend = true;
        Ok(())
    }

    /// A flow begins for `client`.
    fn opens(
        &mut self,
        at: Duration,
        port: u16,
        client: SocketAddr,
        backend: SocketAddr,
    ) -> Result<(), String> {
        if !self.backends.contains(&backend) {
            return Err(format!("{backend} is no backend"));
        }
        let before = self.current.get(&client);
        let before = before.map(|port| &self.flows[port]);
        if let Some(flow) = before.filter(|its| !self.may_be_over(its, at)) {
            return Err(format!("{client} loses {flow:?} at {at:?}"));
        }
        // Those that have to be there still.
        let live = self
            .flows
            .values()
            .filter(|its| !self.may_be_over(its, at))
            .collect::<Vec<_>>();
        let contract = &self.losses.contract;
        let is_beyond = |most: Option<u64>, is_one: &dyn Fn(&Flow) -> bool| {
            let count = live.iter().filter(|its| is_one(its)).count() as u64;
            most.is_some_and(|most| most > 0 && count >= most)
        };
        let network = |its: SocketAddr| match its {
            SocketAddr::V4(its) => u32::from(*its.ip()) >> (32 - crate::flows::PREFIX),
            SocketAddr::V6(_) => unreachable!("the addresses of a run are of IPv4"),
        };
        if is_beyond(contract.per_source, &|its| its.client.ip() == client.ip())
            || is_beyond(contract.per_network, &|its| {
                network(its.client) == network(client)
            })
            || is_beyond(self.losses.most.map(|most| most as u64), &|_| true)
        {
            return Err(format!("{client} has a flow too many, beside {live:?}"));
        }
        let waiting = self.words.values().filter(|its| its.from == client);
        let waiting: usize = waiting.map(|its| its.left.len()).sum();
        let flow = Flow {
            client,
            backend,
            requests: 0,
            replies: 0,
            answers: 0,
            before: self.heard[&client].count.saturating_sub(waiting as u32 + 1),
            used: at,
            waits_for_its_backend: true,
            answered: None,
            is_conversation: false,
        };
        self.flows.insert(port, flow);
        self.current.insert(client, port);
        Ok(())
    }

    /// The worker sends `payload` to a client.
    fn answers(&mut self, at: Duration, to: SocketAddr, payload: &[u8]) -> Result<(), String> {
        self.left[1] += 1;
        let its = |(port, _): &(&(u16, Vec<u8>), &mut Came)| self.flows[&port.0].client == to;
        let is_it = |(key, came): &(&(u16, Vec<u8>), &mut Came)| {
            key.1 == name(payload) && !came.left.is_empty() && came.payload == payload
        };
        let answers = self.answers.iter_mut().filter(is_it).filter(its);
        // Empty ones look the same in every flow. What came last is what leaves.
        let last = answers.max_by_key(|(_, came)| came.left.back().copied());
        let Some(((port, _), came)) = last else {
            return Err(format!("{to} hears what no backend told it: {payload:?}"));
        };
        came.passes(at)?;
        let port = *port;
        if payload.len() > LARGEST {
            return Err(format!("{} bytes come back", payload.len()));
        }
        let flow = &self.flows[&port];
        // An answer may still wait for room while its client says the last word.
        let waited = at.saturating_sub(PASSES);
        if self.is_over(flow, at) || self.has_heard_all(flow, waited) {
            return Err(format!("{flow:?} goes on at {at:?}"));
        }
        let flow = self.flows.get_mut(&port).expect("it is there");
        flow.answered.get_or_insert(self.crossings);
        flow.replies += 1;
        flow.used = at;
        flow.waits_for_its_backend = false;
        Ok(())
    }

    /// What the worker counts, once nothing is on its way and every flow had the time to end,
    /// is what it did.
    pub fn counts(&self, counters: &Counters) -> Result<(), String> {
        let of = |name: &str| counters.get(name).copied().unwrap_or(0);
        let sum = |names: &[&str]| -> i64 { names.iter().map(|name| of(name)).sum() };
        let opened = self.flows.len() as i64;
        let [to_backends, to_clients] = self.left;
        // These were counted before they were lost.
        let lost = sum(&[
            names::DROPPED_WQ_FULL,
            names::DROPPED_SEND_ERROR,
            names::DROPPED_UNKNOWN_FLOW,
        ]);
        let refused = sum(&[
            names::DROPPED_INVALID,
            names::DROPPED_TRUNCATED,
            names::DROPPED_NO_BACKEND,
            names::DROPPED_SHED,
        ]);
        let came: i64 = self.came.iter().sum();
        // What waits in the socket of a flow that ends is lost with it, and nobody counts it.
        // Nothing waits where nothing happens.
        let least = if self.losses.ends_at_rest() {
            came
        } else {
            self.came[0]
        };
        let counted = sum(&[names::DATAGRAMS_IN, names::DATAGRAMS_OUT]) + refused;
        let is_right = [
            of(names::FLOWS_CREATED) == opened,
            of(names::FLOWS_EVICTED) == opened,
            of(names::ACTIVE_FLOWS) == 0,
            (to_backends..=to_backends + lost).contains(&of(names::DATAGRAMS_IN)),
            (to_clients..=to_clients + lost).contains(&of(names::DATAGRAMS_OUT)),
            // Each one that came is counted once: passed on, or dropped for a reason.
            (least..=came).contains(&counted),
            // The queues of the worker hold more than ever waits, and those that wait leave as
            // soon as there is room: long before their flow ends, when only rest ends it.
            of(names::DROPPED_WQ_FULL) == 0,
            !self.losses.ends_at_rest() || of(names::DROPPED_UNKNOWN_FLOW) == 0,
            self.losses.is_shaky || of(names::DROPPED_SEND_ERROR) == 0,
        ];
        if is_right.iter().all(|is_right| *is_right) {
            return Ok(());
        }
        let counters = counters.iter().filter(|(name, _)| name.starts_with("udp."));
        Err(format!(
            "{:?} came and {:?} left, in {opened} flows, and the worker counts {:?}: \
             {is_right:?}",
            self.came,
            self.left,
            counters.collect::<Vec<_>>()
        ))
    }
}

/// One more copy of a datagram came.
fn keep<K: Ord>(
    them: &mut BTreeMap<K, Came>,
    key: K,
    came: (Duration, u64),
    from: SocketAddr,
    payload: Vec<u8>,
) {
    let them = them.entry(key).or_insert(Came {
        from,
        payload,
        left: VecDeque::new(),
    });
    them.left.push_back(came);
}

#[cfg(test)]
mod tests {
    use sozu_runtime_moonpool::net::Datagram;

    use super::*;
    use crate::flows::{Contract, Policy};

    /// A worker with room for one flow, whose sockets hold one datagram, takes a second client.
    /// The first one said two things. The second of them came behind the answer to the first,
    /// or waited for room while that answer passed.
    fn takes_another(is_behind: bool) -> Result<(), String> {
        let losses = Losses {
            clients: 2,
            words: 2,
            pauses: 0..=0,
            contract: Contract {
                policy: Policy::RoundRobin,
                by_port: true,
                replies: 0,
                requests: 0,
                header: Header::None,
                per_source: None,
                per_network: None,
            },
            most: Some(1),
            received: 1,
            sent: 1,
            is_shaky: false,
            weathers: Vec::new(),
        };
        let at = |its: &str| its.parse::<SocketAddr>().expect("an address");
        let (front, backend) = (at("192.0.2.1:53"), at("192.0.2.2:53"));
        let (client, another) = (at("192.0.2.3:1000"), at("192.0.2.4:1000"));
        let (flow, next) = (at("192.0.2.1:1001"), at("192.0.2.1:1002"));
        let comes = |from, to, said| (from, to, said, Some(Arrival::Queued));
        let leaves = |from, to, said| (from, to, said, None);
        let mut story = vec![
            comes(client, front, "first"),
            leaves(flow, backend, "first"),
            comes(backend, flow, "answer"),
            leaves(front, client, "answer"),
            leaves(flow, backend, "second"),
            comes(another, front, "third"),
            leaves(next, backend, "third"),
        ];
        let when = if is_behind { 4 } else { 2 };
        story.insert(when, comes(client, front, "second"));
        let mut judge = Judge::new(&losses, front, &[backend]);
        story.into_iter().try_for_each(|(from, to, said, arrival)| {
            let payload = said.as_bytes().to_vec();
            judge.sees(Crossing {
                at: Duration::from_secs(1),
                datagram: Datagram { from, to, payload },
                arrival,
            })
        })
    }

    /// Only a client that spoke behind an answer keeps its place in a full table.
    ///
    /// TO SEE THIS RED: in `Judge::forwards`, take every flow that has an answer for a
    /// conversation, as where nothing waits.
    #[test]
    fn what_waited_for_room_makes_no_conversation() {
        assert_eq!(takes_another(false), Ok(()));
        let why = takes_another(true).expect_err("the first client keeps its place");
        assert!(why.contains("has a flow too many"), "{why}");
    }
}
