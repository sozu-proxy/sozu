//! The peers of a conversation over datagrams. Each one has a socket of its own.

use std::{cell::RefCell, collections::BTreeMap, net::SocketAddr};

use moonpool_core::{LocalProviders, LocalTimeProvider};

use super::{Failure, World};
use crate::{
    conversation::{Does, Step, Who},
    flows,
    play::{Datagrams, Udp, proxy_datagram},
};

/// How many bytes the header of a client over IPv4 has.
const HEADER: usize = 28;

/// Whoever has a socket.
pub(super) struct Sockets<'a, P: LocalProviders, U: Udp> {
    world: &'a World<P>,
    udp: &'a U,
    peers: RefCell<BTreeMap<Who, Peer<U::Socket>>>,
    /// Which sockets of the worker the backends heard, in the order they did.
    lines: RefCell<Vec<(Who, SocketAddr)>>,
}

struct Peer<S> {
    socket: S,
    /// What no step read of the last datagram that came.
    held: Vec<u8>,
    /// Who sent it.
    from: Option<SocketAddr>,
}

impl<'a, P: LocalProviders, U: Udp> Sockets<'a, P, U> {
    /// Open the sockets of the backends that `steps` speak of.
    pub(super) fn open(world: &'a World<P>, udp: &'a U, steps: &[Step]) -> Self {
        let sockets = Sockets {
            world,
            udp,
            peers: RefCell::default(),
            lines: RefCell::default(),
        };
        let mut named = Vec::new();
        steps.iter().for_each(|step| step.names(&mut named));
        let backends = named
            .into_iter()
            .filter(|its| matches!(its, Who::Backend(_)));
        backends.for_each(|its| sockets.opens(its));
        sockets
    }

    fn opens(&self, who: Who) {
        let mut peers = self.peers.borrow_mut();
        let places = &self.world.places;
        peers.entry(who).or_insert_with(|| {
            let at = match who {
                Who::Client(number) => places.of(flows::Who::Client(number)),
                Who::Backend(number) => places.sites.backends[number],
                Who::Probe(_) => unreachable!("a probe over TCP has a connection"),
            };
            Peer {
                socket: self.udp.open(at),
                held: Vec::new(),
                from: None,
            }
        });
    }

    /// `who` does something, which this puts in words.
    pub(super) async fn step(&self, who: Who, does: &Does) -> Result<String, Failure> {
        if matches!(does, Does::Ends) {
            // What it did not read is lost.
            let peer = self.peers.borrow_mut().remove(&who);
            let held = peer.map(|its| its.held).unwrap_or_default();
            return match held.is_empty() {
                true => Ok("leaves".to_owned()),
                false => Err(format!("leaves with {held:?}")),
            };
        }
        self.opens(who);
        let peer = self.peers.borrow_mut().remove(&who);
        let mut peer = peer.expect("it has a socket");
        let done = self.act(who, &mut peer, does).await;
        self.peers.borrow_mut().insert(who, peer);
        done
    }

    async fn act(
        &self,
        who: Who,
        peer: &mut Peer<U::Socket>,
        does: &Does,
    ) -> Result<String, Failure> {
        match does {
            Does::Connects => Ok("is there".to_owned()),
            Does::Sends(payload, _) => {
                let to = match who {
                    Who::Client(_) => self.front(),
                    _ => peer.from.ok_or("has nobody to answer")?,
                };
                peer.socket.send(payload, to);
                Ok(format!("sends {} bytes", payload.len()))
            }
            Does::Hears(wanted) => {
                let line = match peer.held.is_empty() {
                    true => self.next(who, peer).await?,
                    false => String::new(),
                };
                let heard = std::mem::take(&mut peer.held);
                match heard == *wanted {
                    true => Ok(format!("{} bytes{line}", wanted.len())),
                    false => Err(format!("hears {heard:?}")),
                }
            }
            Does::HearsAProxyHeader => {
                let line = self.next(who, peer).await?;
                let clients = self.peers.borrow();
                let mut clients = clients.keys().filter_map(|its| match its {
                    Who::Client(number) => Some(*number),
                    _ => None,
                });
                let is_from = |number: &usize| {
                    let client = self.world.places.of(flows::Who::Client(*number));
                    peer.held.starts_with(&proxy_datagram(client, self.front()))
                };
                let client = clients.find(is_from);
                let client = client.ok_or_else(|| format!("hears no header: {:?}", peer.held))?;
                peer.held.drain(..HEADER);
                Ok(format!("the header of client {client}{line}"))
            }
            Does::HearsNothingFor(time) => {
                let clock = self.world.providers.time();
                match clock.timeout(*time, peer.socket.hear_the_next()).await {
                    Err(_) => Ok(format!("nothing for {time:?}")),
                    Ok(heard) => Err(format!("hears {:?}", heard.payload)),
                }
            }
            _ => unreachable!("nobody does {does:?} with datagrams"),
        }
    }

    /// Hold the next datagram that comes to `who`, and say which flow it is of.
    async fn next(&self, who: Who, peer: &mut Peer<U::Socket>) -> Result<String, Failure> {
        let heard = peer.socket.hear_the_next().await;
        peer.held = heard.payload;
        peer.from = Some(heard.from);
        if matches!(who, Who::Client(_)) {
            return match heard.from == self.front() {
                true => Ok(String::new()),
                false => Err(format!("hears {}, not who it asked", heard.from)),
            };
        }
        let mut lines = self.lines.borrow_mut();
        let line = (who, heard.from);
        let known = lines.iter().position(|its| *its == line);
        let number = known.unwrap_or_else(|| {
            lines.push(line);
            lines.len() - 1
        });
        Ok(format!(" on the line {number}"))
    }

    fn front(&self) -> SocketAddr {
        self.world.places.sites.fronts[0]
    }

    /// Nothing came that no step speaks of.
    pub(super) fn finish(&self) -> Result<(), Failure> {
        for (who, peer) in &*self.peers.borrow() {
            let left = match peer.held.is_empty() {
                true => peer.socket.hear().map(|its| its.payload),
                false => Some(peer.held.clone()),
            };
            if let Some(left) = left {
                return Err(format!("{} hears {left:?} too", who.name()));
            }
        }
        Ok(())
    }
}
