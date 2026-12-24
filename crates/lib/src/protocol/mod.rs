//! Protocol-state surface area.
//!
//! Defines the [`SessionState`] trait that every front-end protocol
//! implementation (`h2c`, `mux`, `pipe`, `proxy_protocol`, `rustls`, `tcp_preread`)
//! plugs into the mio worker loop. `kawa_h1` is no longer one of them: it
//! keeps the H1 vocabulary (`DefaultAnswer`, `HttpContext`, `Method`) that
//! `mux` builds on, and its own session state machine was removed on
//! 2026-09-20 (sozu#1346). State implementations decide how to
//! react to readiness events, manage timeouts, render their internal state
//! for debugging, and signal whether the session can be torn down.

pub mod h2c;
pub mod kawa_h1;
pub mod mux;
pub mod pipe;
pub mod proxy_protocol;
pub mod rustls;
pub mod tcp_preread;
pub mod udp;

use std::{cell::RefCell, rc::Rc};

use mio::Token;
use sozu_command::ready::Ready;

pub use crate::protocol::{
    kawa_h1 as http, pipe::Pipe, proxy_protocol::send::SendProxyProtocol, rustls::TlsHandshake,
};
use crate::{
    L7Proxy, ProxySession, SessionIsToBeClosed, SessionMetrics, SessionResult, StateResult,
    socket::SessionTcpStream,
};

/// All States should satisfy this trait in order to receive and handle Session events
///
/// `S` is a connection to a backend, see [`L7Proxy`].
pub trait SessionState<S = SessionTcpStream> {
    /// if a session received an event or can still execute, the event loop will
    /// call this method. Its result indicates if it can still execute or if the
    /// session can be closed
    fn ready(
        &mut self,
        session: Rc<RefCell<dyn ProxySession>>,
        proxy: Rc<RefCell<dyn L7Proxy<S>>>,
        metrics: &mut SessionMetrics,
    ) -> SessionResult;
    /// if the event loop got an event for a token associated with the session,
    /// it will call this method
    fn update_readiness(&mut self, token: Token, events: Ready);
    /// close the state
    fn close(&mut self, _proxy: Rc<RefCell<dyn L7Proxy<S>>>, _metrics: &mut SessionMetrics) {}
    /// if a timeout associated with the session triggers, the event loop will
    /// call this method with the timeout's token
    fn timeout(&mut self, token: Token, metrics: &mut SessionMetrics) -> StateResult;
    /// cancel frontend timeout (and backend timeout if present)
    fn cancel_timeouts(&mut self);
    /// display the session's internal state (for debugging purpose),
    /// ```plain
    /// <context> Session(<State name>):
    ///     Frontend:
    ///         - Token(...) Readiness(...)
    ///     Backends:
    ///         - Token(...) Readiness(...)
    ///         - Token(...) Readiness(...)
    /// ```
    fn print_state(&self, context: &str);
    /// tell the session it has to shut down if possible
    ///
    /// if the session handles HTTP requests, it will not close until the response
    /// is completely sent back to the client
    fn shutting_down(&mut self) -> SessionIsToBeClosed {
        true
    }
    /// Whether this state holds a backend connection `target` names; see
    /// `ProxySession::targets` (`crates/lib/src/lib.rs`).
    fn targets(&self, _target: &crate::SessionTarget) -> bool {
        false
    }
    /// The buffers of the worker's pool this state holds; see
    /// `ProxySession::pool_buffers` (`crates/lib/src/lib.rs`). None by default:
    /// a stage that runs before the first stream (a PROXY header, a TLS
    /// handshake, an h2c preface) takes no buffer until it ends.
    fn pool_buffers(&self) -> usize {
        0
    }
    /// The most buffers that the next request of the client, sent and not read
    /// yet, may take from the worker's pool; see `ProxySession::buffers_to_serve`
    /// (`crates/lib/src/lib.rs`). By default those of a stage that runs before
    /// the first stream, when it ends: an HTTP/2 connection's own buffer, the
    /// two of its first stream, and the own one of an HTTP/2 backend
    /// connection.
    fn buffers_to_serve(&self, http2_backends: bool) -> usize {
        3 + usize::from(http2_backends)
    }
}
