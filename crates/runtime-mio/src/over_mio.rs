//! The types of `sozu-proto` over the sockets of the kernel. `sozu-lib` has them at the paths
//! that they have in `sozu-proto`.

use sozu_proto::{
    http, https,
    protocol::{self, mux},
    socket, tcp, udp,
};

use crate::{
    network::MioNetwork,
    socket::{MioStream, SessionTcpStream},
};

pub type HttpSession = http::HttpSession<MioNetwork>;
pub type HttpProxy = http::HttpProxy<MioNetwork>;
pub type HttpsSession = https::HttpsSession<MioNetwork>;
pub type HttpsProxy = https::HttpsProxy<MioNetwork>;
pub type TcpSession = tcp::TcpSession<MioNetwork>;
pub type TcpProxy = tcp::TcpProxy<MioNetwork>;
pub type UdpListener = udp::UdpListener<<MioNetwork as udp::UdpProbeNetwork>::Datagram>;
pub type UdpProxy = udp::UdpProxy<MioNetwork>;
pub type UdpListenerSession = udp::UdpListenerSession<MioNetwork>;

pub type FrontRustls = socket::FrontRustls<MioStream>;
pub type Pipe<Front, L> = protocol::Pipe<Front, L, MioStream>;
pub type Mux<Front, L> = mux::Mux<Front, L, SessionTcpStream>;
pub type MuxClear = mux::MuxClear<MioStream>;
pub type MuxTls = mux::MuxTls<MioStream>;
pub type Router = mux::Router<SessionTcpStream>;
pub type BackendConnections = mux::router::BackendConnections<SessionTcpStream>;
pub type BackendConnectionsIter<'a> = mux::router::BackendConnectionsIter<'a, SessionTcpStream>;
pub type BackendConnectionsIterMut<'a> =
    mux::router::BackendConnectionsIterMut<'a, SessionTcpStream>;
