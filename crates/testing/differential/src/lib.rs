//! The same traffic through a worker on mio and through a worker on Moonpool.
//!
//! A [`Scenario`] says what clients and backends do, and a seed draws one. Its peers are
//! written once, over the traits of `moonpool-core`, and play it twice:
//!
//! - [`mio::run`]: a worker as in production, on real sockets, with peers on tokio;
//! - [`moonpool::run`]: a worker over `sozu-runtime-moonpool`, on a simulated network with
//!   the delays and the small pieces that the seed draws, in virtual time.
//!
//! Each run gives a [`Record`]: every answer and every body that a client received, what
//! each backend was asked, how each connection ended, and the counters of the worker. A
//! scenario leaves nothing to chance, so whatever the network does the two are equal.
//!
//! What a scenario can hold is what makes this comparison worth something, so [`Scenario`]
//! says in which cases two right workers could answer differently, and draws none of them.
//!
//! A [`Conversation`] is a scenario that is written instead of drawn, for a case that
//! matters by itself: `tests/conversations/` holds those that the parity matrix names.

mod calls;
mod campaign;
mod certificates;
mod changes;
pub mod conversation;
mod flows;
mod logs;
mod losses;
pub mod mio;
pub mod moonpool;
mod orders;
mod play;
mod record;
mod scenario;

pub use calls::{Call, Caller, Calls, Content, Habits, Mishap, Parts, Reply, Speaks};
pub use campaign::{Campaign, play_conversations};
pub use certificates::{Certificate, OTHER, SERVED};
pub use changes::Changes;
pub use conversation::Conversation;
pub use flows::Flows;
pub use losses::Losses;
use play::{Places, World};
pub use record::{Counters, Record};
pub use scenario::{
    Answer, Body, Client, End, Exchange, Expects, Fault, Framing, Goodbye, Host, Leave, Nap, Pace,
    Paces, Proxied, Scenario, Talk, Timeouts, Tls, Traffic,
};
