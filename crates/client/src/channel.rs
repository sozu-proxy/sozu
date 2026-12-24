//! # Channel module
//!
//! This module provides a connection manager over Sōzu channel

use std::{
    io::{ErrorKind, Read},
    path::PathBuf,
};

use bb8::ManageConnection;
use sozu_command_lib::{
    channel::{Channel, ChannelError},
    config::Config,
    proto::command::{Request, Response},
    ready::Ready,
};
use tokio::io::Interest;
use tracing::{debug, error};

use crate::{
    socket,
    transport::{AsyncChannel, Transport, UnixTransport},
};

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to load configuration, {0}")]
    Load(Box<crate::config::Error>),
    #[error("failed to connect to socket, {0}")]
    Connect(socket::Error),
    #[error("socket is unhealthy, {0}")]
    SocketError(std::io::Error),
    #[error("failed to set the socket non-blocking, {0}")]
    NonBlocking(ChannelError),
    #[error("failed to register the socket with Tokio, {0}")]
    Register(std::io::Error),
}

// -----------------------------------------------------------------------------
// ConnectionManagerOpts

#[derive(PartialEq, Eq, Clone, Debug)]
pub struct ConnectionProperties {
    pub socket: PathBuf,
    pub buffer_size: u64,
    pub max_buffer_size: u64,
}

impl From<&Config> for ConnectionProperties {
    #[tracing::instrument(skip_all)]
    fn from(config: &Config) -> Self {
        Self {
            socket: PathBuf::from(&config.command_socket),
            buffer_size: config.command_buffer_size,
            max_buffer_size: config.max_command_buffer_size,
        }
    }
}

impl TryFrom<&PathBuf> for ConnectionProperties {
    type Error = Error;

    #[tracing::instrument]
    fn try_from(path: &PathBuf) -> Result<Self, Self::Error> {
        let config = crate::config::try_from(path).map_err(|error| Error::Load(Box::new(error)))?;
        let socket = crate::config::canonicalize_command_socket(path, &config)
            .map_err(|error| Error::Load(Box::new(error)))?;

        Ok(Self {
            socket,
            ..Self::from(&config)
        })
    }
}

// -----------------------------------------------------------------------------
// ConnectionManager

/// A Sōzu channel that Tokio watches.
///
/// The inner channel is intentionally private: replacing it while its stream is
/// registered would violate the safety contract of [`Transport::register`].
#[derive(Debug)]
pub struct Connection<T: Transport = UnixTransport> {
    io: T::Channel,
    reusable: bool,
}

impl<T: Transport> Connection<T> {
    pub(crate) fn new(mut channel: Channel<Request, Response, T::Stream>) -> Result<Self, Error> {
        channel.nonblocking().map_err(Error::NonBlocking)?;

        // SAFETY: `io` is private to this module, which replaces neither the
        // channel nor its stream.
        let io = unsafe { T::register(channel) }.map_err(Error::Register)?;

        Ok(Self { io, reusable: true })
    }

    pub(crate) async fn write_message(&mut self, request: &Request) -> Result<(), ChannelError> {
        self.reusable = false;
        self.io.channel_mut().write_message(request)?;

        while self.io.channel().back_buf.available_data() > 0 {
            self.io
                .when_ready(Interest::WRITABLE, |channel| {
                    channel.handle_events(Ready::WRITABLE);
                    let written = channel.writable();
                    (written, channel.back_buf.available_data() == 0)
                })
                .await
                .map_err(ChannelError::Write)??;
        }

        Ok(())
    }

    pub(crate) async fn read_message(&mut self) -> Result<Response, ChannelError> {
        loop {
            match self.io.channel_mut().read_message() {
                Ok(response) => return Ok(response),
                Err(ChannelError::NothingRead) => {}
                Err(error) => return Err(error),
            }

            let read = self
                .io
                .when_ready(Interest::READABLE, |channel| {
                    channel.handle_events(Ready::READABLE);
                    let read = channel.readable();
                    // `Channel::readable` also stops when its bounded front buffer
                    // is full. Preserve Tokio's readiness in that case so the
                    // buffered frames can be decoded before reading the socket
                    // again, even though no new edge may arrive.
                    (read, channel.readiness.is_readable())
                })
                .await
                .map_err(ChannelError::Read)?;

            match read {
                Ok(_) => {}
                // Sōzu may answer, then close: the answer is in the buffer.
                Err(ChannelError::NoByteToRead) => {
                    return match self.io.channel_mut().read_message() {
                        Ok(response) => Ok(response),
                        Err(ChannelError::NothingRead) => Err(ChannelError::NoByteToRead),
                        Err(error) => Err(error),
                    };
                }
                // A reset says that Sōzu closed before it had read the whole request,
                // and it answers none before that. So a message in the buffer is not
                // the answer.
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) fn mark_reusable(&mut self) -> bool {
        let readiness = self.io.channel().readiness;
        self.reusable =
            !(readiness.is_error() || readiness.is_hup() || readiness.is_write_closed());
        self.reusable
    }

    /// Check that the connection can serve a request: Sōzu keeps it open, and
    /// nothing is left on it. A connection that fails is never reusable again.
    ///
    /// A [`Response`] does not say which request it answers, so the client takes
    /// the next one that comes. One that is here before the request is sent answers
    /// something else. One that comes later cannot be told from the answer.
    pub(crate) fn check_idle(&mut self) -> Result<(), std::io::Error> {
        let channel = self.io.channel_mut();
        let left = match channel.front_buf.available_data() {
            // The socket does not block. An error that it holds comes out here too.
            0 => channel.sock.read(&mut [0]),
            unread => Ok(unread),
        };
        let error = match left {
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(error) => error,
            Ok(0) => {
                std::io::Error::new(ErrorKind::ConnectionAborted, "Sōzu closed the connection")
            }
            Ok(_) => std::io::Error::new(
                ErrorKind::InvalidData,
                "Sōzu sent a message that answers no request",
            ),
        };

        self.reusable = false;
        if error.kind() == ErrorKind::ConnectionAborted {
            debug!("Sōzu closed an idle connection");
        } else {
            error!(error = error.to_string(), "connexion to sōzu has errors");
        }
        Err(error)
    }
}

#[derive(Clone, Debug)]
pub struct ConnectionManager<T: Transport = UnixTransport> {
    opts: ConnectionProperties,
    transport: T,
}

impl<T: Transport> ManageConnection for ConnectionManager<T> {
    type Connection = Connection<T>;
    type Error = Error;

    #[tracing::instrument(skip_all)]
    async fn connect(&self) -> Result<Self::Connection, Self::Error> {
        debug!(
            path = self.opts.socket.display().to_string(),
            "Connect to Sōzu' socket"
        );
        let sock = socket::connect_over(&self.transport, &self.opts.socket)
            .await
            .map_err(Error::Connect)?;

        Connection::new(Channel::with_stream(
            sock,
            self.opts.buffer_size,
            self.opts.max_buffer_size,
        ))
    }

    #[tracing::instrument(skip_all)]
    async fn is_valid(&self, conn: &mut Self::Connection) -> Result<(), Self::Error> {
        // We do not perform a ping-pong message as we know that the unix socket
        // is working if it is present.
        conn.check_idle().map_err(Error::SocketError)
    }

    #[tracing::instrument(skip_all)]
    fn has_broken(&self, conn: &mut Self::Connection) -> bool {
        !conn.reusable || conn.check_idle().is_err()
    }
}

impl ConnectionManager {
    #[tracing::instrument(skip_all)]
    pub fn new(opts: ConnectionProperties) -> Self {
        Self::with_transport(opts, UnixTransport)
    }
}

impl<T: Transport> ConnectionManager<T> {
    /// Open the connections over `transport`.
    pub fn with_transport(opts: ConnectionProperties, transport: T) -> Self {
        Self { opts, transport }
    }
}
