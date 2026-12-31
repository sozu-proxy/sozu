//! The UDP pond: the flows of a listener, held by the manager of `sozu-proto`.

use std::{
    cell::RefCell,
    fmt::Write,
    net::SocketAddr,
    time::{Duration, Instant},
};

use crate::{
    clearing::Clearing,
    protocol::udp::{
        BackendId, BackendSource, ClusterConfig, ManagerInput, Output, UdpManager,
        flow::CloseReason,
    },
};

/// The most flows that the garden shows at once.
const MOST: usize = 16;
/// The clients share one address, as behind a router. Their port tells them
/// apart: 50000, 50001, and so on.
const CLIENTS: u16 = 50_000;

struct Pond {
    manager: UdpManager,
    backends: Clearing,
    start: Instant,
}

/// The backends that are lit, as the worker shows them to the manager.
struct Lit<'a> {
    backends: &'a mut Clearing,
    lit: u32,
}

impl BackendSource for Lit<'_> {
    fn select(&mut self, _: &str, key: Option<u64>, _: Instant) -> Option<(BackendId, SocketAddr)> {
        let lit = self.lit;
        let i = self.backends.pick(|i| lit >> i & 1 == 1, key)?;
        Some((
            i.to_string(),
            SocketAddr::from(([192, 0, 2, 11 + i as u8], 53)),
        ))
    }
}

fn client(address: SocketAddr) -> u16 {
    address.port() - CLIENTS
}

impl Pond {
    fn at(&self, ms: f64) -> Instant {
        self.start + Duration::from_secs_f64(ms.max(0.0) / 1000.0)
    }

    /// What the manager asks for, then the flows it holds, as JSON.
    fn tell(&mut self, now: Instant) -> usize {
        let mut events: Vec<String> = Vec::new();
        while let Some(output) = self.manager.poll_output() {
            match output {
                Output::OpenUpstream { flow, .. } => events.push(format!(r#"["open",{flow}]"#)),
                Output::SendToBackend(_) => events.push(r#"["sent"]"#.to_owned()),
                Output::SendToClient(t) => events.push(format!(r#"["back",{}]"#, client(t.dst))),
                Output::CloseFlow(flow) => {
                    let why = match self.manager.last_close_reason() {
                        Some(CloseReason::ResponsesReached) => "responses",
                        Some(CloseReason::Displaced) => "displaced",
                        Some(CloseReason::Idle) => "idle",
                        _ => "other",
                    };
                    events.push(format!(r#"["close",{flow},"{why}"]"#));
                }
                Output::Drop(why) => events.push(format!(r#"["drop","{why:?}"]"#)),
                Output::ArmTimer(_) | Output::Metric(_) => {}
            }
        }
        let mut out = format!(r#"{{"events":[{}],"flows":["#, events.join(","));
        let flows = (0..MOST).filter_map(|id| Some((id, self.manager.flow(id)?)));
        for (n, (id, flow)) in flows.enumerate() {
            let comma = if n > 0 { "," } else { "" };
            let backend = flow.backend_id.as_deref().unwrap_or("null");
            let left = flow
                .idle_deadline
                .saturating_duration_since(now)
                .as_millis();
            let _ = write!(
                out,
                r#"{comma}{{"id":{id},"client":{},"backend":{backend},"left":{left},"talk":{}}}"#,
                client(flow.client),
                flow.is_conversation(),
            );
        }
        out.push_str("]}");
        crate::answer(&out)
    }
}

thread_local! {
    static POND: RefCell<Option<Pond>> = const { RefCell::new(None) };
}

fn with(act: impl FnOnce(&mut Pond) -> usize) -> usize {
    POND.with_borrow_mut(|pond| pond.as_mut().map_or(0, act))
}

/// A listener that holds `flows` flows, over `backends` backends taken in turn.
/// A flow ends after `idle` seconds without a datagram, or after `responses`
/// answers when that is not 0.
#[unsafe(no_mangle)]
pub extern "C" fn pond_new(flows: usize, backends: usize, idle: u32, responses: u32) {
    let idle = Duration::from_secs(u64::from(idle));
    let cluster = ClusterConfig {
        cluster: "garden".to_owned(),
        front_timeout: idle,
        back_timeout: idle,
        responses,
        ..ClusterConfig::default()
    };
    POND.set(Some(Pond {
        manager: UdpManager::new(cluster, flows.min(MOST), 1500, 1),
        backends: Clearing::new(0, &vec![100; backends], 1),
        start: Instant::now(),
    }));
}

/// A datagram of a client, `ms` milliseconds after the start.
#[unsafe(no_mangle)]
pub extern "C" fn pond_send(client: u32, lit: u32, ms: f64) -> usize {
    with(|pond| {
        let now = pond.at(ms);
        let mut backends = Lit {
            backends: &mut pond.backends,
            lit,
        };
        let input = ManagerInput::ClientDatagram {
            src: SocketAddr::from(([198, 51, 100, 7], CLIENTS + client as u16)),
            dst: SocketAddr::from(([192, 0, 2, 1], 53)),
            payload: b"?",
            backends: &mut backends,
        };
        pond.manager.handle_input(input, now);
        pond.tell(now)
    })
}

/// The answer of the backend of `flow`.
#[unsafe(no_mangle)]
pub extern "C" fn pond_reply(flow: usize, ms: f64) -> usize {
    with(|pond| {
        let now = pond.at(ms);
        let payload = b"!";
        pond.manager
            .handle_input(ManagerInput::BackendDatagram { flow, payload }, now);
        pond.tell(now)
    })
}

/// The time goes by: the flows that are over end.
#[unsafe(no_mangle)]
pub extern "C" fn pond_tick(ms: f64) -> usize {
    with(|pond| {
        let now = pond.at(ms);
        while pond.manager.poll_timeout().is_some_and(|at| at <= now) {
            pond.manager.handle_timeout(now);
        }
        pond.tell(now)
    })
}
