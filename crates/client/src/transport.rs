//! # Transport module
//!
//! This module provides what the client needs of the system to talk to Sōzu: a
//! stream, and to be told when that stream is ready.
//!
//! A transport decides nothing. When to try to connect again, when a stream is no
//! longer ready and which connection may serve another request are up to the
//! client, so a simulation that brings its own transport runs all of that.
//!
//! Time is not here either. The client and its pool both wait on Tokio's clock,
//! which a simulation can pause (`tokio::time::pause`).

use std::{
    fmt::Debug,
    future::Future,
    io,
    os::fd::{AsRawFd, RawFd},
    path::Path,
};

use mio::net::UnixStream;
use sozu_command_lib::{
    channel::{Channel, ChannelStream},
    proto::command::{Request, Response},
};
use tokio::io::{Interest, unix::AsyncFd};

// -----------------------------------------------------------------------------
// Transport

/// The way to Sōzu. It is [`UnixTransport`] everywhere but in a simulation.
pub trait Transport: Clone + Debug + Send + Sync + 'static {
    /// The stream to Sōzu.
    type Stream: ChannelStream + Send;

    /// A channel over that stream, which the executor watches.
    type Channel: AsyncChannel<Self::Stream>;

    /// Try once to connect to `socket`, and do not wait for Sōzu.
    ///
    /// The client tries again after [`io::ErrorKind::NotFound`] and
    /// [`io::ErrorKind::ConnectionRefused`]: Sōzu does not listen yet.
    fn connect(&self, socket: &Path) -> io::Result<Self::Stream>;

    /// Have the executor watch the stream of `channel`, which is non-blocking.
    ///
    /// # Safety
    ///
    /// The caller must replace neither the channel that
    /// [`AsyncChannel::channel_mut`] gives, nor the stream in it. The executor
    /// would watch a descriptor that is closed, or that is now another file.
    unsafe fn register(
        channel: Channel<Request, Response, Self::Stream>,
    ) -> io::Result<Self::Channel>;
}

/// A [`Channel`] to Sōzu whose stream `S` the executor watches.
pub trait AsyncChannel<S>: Debug + Send {
    fn channel(&self) -> &Channel<Request, Response, S>;

    fn channel_mut(&mut self) -> &mut Channel<Request, Response, S>;

    /// Wait until the stream may be ready for `interest`, then call `io` once.
    ///
    /// `io` returns its result, and whether the stream is still ready. When it is
    /// not, the next call waits for the stream to become ready again. That may
    /// have happened while `io` ran, and then the next call does not wait.
    fn when_ready<R, F>(
        &mut self,
        interest: Interest,
        io: F,
    ) -> impl Future<Output = io::Result<R>> + Send
    where
        R: Send,
        F: FnOnce(&mut Channel<Request, Response, S>) -> (R, bool) + Send;
}

// -----------------------------------------------------------------------------
// UnixTransport

/// The command socket of Sōzu, watched by Tokio's I/O driver.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnixTransport;

impl Transport for UnixTransport {
    type Stream = UnixStream;
    type Channel = UnixChannel;

    fn connect(&self, socket: &Path) -> io::Result<UnixStream> {
        UnixStream::connect(socket)
    }

    unsafe fn register(channel: Channel<Request, Response>) -> io::Result<UnixChannel> {
        let io = ChannelIo { channel };

        // SAFETY: `io` owns the channel and therefore its open socket. Its
        // `AsRawFd` implementation always returns that socket's descriptor. The
        // caller of this function replaces neither the channel nor its socket,
        // and nothing else reaches them while `AsyncFd` owns them. `AsyncFd`
        // deregisters the descriptor before dropping `io`.
        let io = unsafe {
            AsyncFd::register_with_interest(io, Interest::READABLE | Interest::WRITABLE)
        }?;

        Ok(UnixChannel { io })
    }
}

#[derive(Debug)]
struct ChannelIo {
    channel: Channel<Request, Response>,
}

impl AsRawFd for ChannelIo {
    fn as_raw_fd(&self) -> RawFd {
        self.channel.fd()
    }
}

/// A Sōzu channel registered with Tokio's I/O driver.
#[derive(Debug)]
pub struct UnixChannel {
    io: AsyncFd<ChannelIo>,
}

impl AsyncChannel<UnixStream> for UnixChannel {
    fn channel(&self) -> &Channel<Request, Response> {
        &self.io.get_ref().channel
    }

    fn channel_mut(&mut self) -> &mut Channel<Request, Response> {
        &mut self.io.get_mut().channel
    }

    async fn when_ready<R, F>(&mut self, interest: Interest, io: F) -> io::Result<R>
    where
        R: Send,
        F: FnOnce(&mut Channel<Request, Response>) -> (R, bool) + Send,
    {
        let mut ready = self.io.ready_mut(interest).await?;
        let (result, still_ready) = io(&mut ready.get_inner_mut().channel);
        if still_ready {
            ready.retain_ready();
        } else {
            // Only the readiness that ended the wait above: one that came since
            // then stays.
            ready.clear_ready();
        }
        Ok(result)
    }
}
