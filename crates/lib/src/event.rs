//! How a worker names a socket, and what it asks to be told about it.
//!
//! Whatever watches the sockets, mio or a simulation, translates these two for
//! itself. The events come back as a [`Token`] and a
//! [`Ready`](sozu_command::ready::Ready).

use std::{fmt, ops::BitOr};

/// The name of a socket for as long as it is watched: its events come under it.
///
/// It is the key of the session of that socket in the slab of the worker, so a
/// token is given again once its session is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Token(pub usize);

impl From<Token> for usize {
    fn from(token: Token) -> usize {
        token.0
    }
}

/// Which events of a socket are reported: those that say it can be read, those that
/// say it can be written, or both. There is no interest in nothing. An error and the
/// end of the connection are reported whatever the interest.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Interest {
    readable: bool,
    writable: bool,
}

impl Interest {
    pub const READABLE: Interest = Interest {
        readable: true,
        writable: false,
    };
    pub const WRITABLE: Interest = Interest {
        readable: false,
        writable: true,
    };

    /// Both interests. `|` does the same outside of a constant.
    #[must_use]
    pub const fn add(self, other: Interest) -> Interest {
        Interest {
            readable: self.readable || other.readable,
            writable: self.writable || other.writable,
        }
    }

    pub const fn is_readable(self) -> bool {
        self.readable
    }

    pub const fn is_writable(self) -> bool {
        self.writable
    }
}

impl BitOr for Interest {
    type Output = Interest;

    fn bitor(self, other: Interest) -> Interest {
        self.add(other)
    }
}

impl fmt::Debug for Interest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match (self.readable, self.writable) {
            (true, true) => "READABLE | WRITABLE",
            (true, false) => "READABLE",
            _ => "WRITABLE",
        })
    }
}
