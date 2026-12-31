//! How a cluster checks its backends, and what it learns of them.

use std::time::Duration;

use moonpool_walk::Rng;

/// The health check of a cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Check {
    /// No other check has it, and the requests say it.
    pub number: usize,
    /// A probe asks for a page. It only connects otherwise.
    pub asks: bool,
    /// For the head of the page only.
    pub is_brief: bool,
    /// Where the backends have a second listener, beside the one of the clients.
    pub beside: bool,
    /// What it wants of TLS, which the backends only speak beside.
    pub secrecy: Secrecy,
    /// The only status that will do. Any `2xx` does when it is 0.
    pub status: u16,
    /// In seconds.
    pub interval: u32,
    pub timeout: u32,
    /// How many probes in a row have to pass before a backend that is out comes back.
    pub rises: u32,
    /// How many have to fail before one is out.
    pub falls: u32,
}

/// How a probe goes to a backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Secrecy {
    None,
    /// Over TLS, whoever is there.
    FromAnybody,
    /// Over TLS, with the backend itself, which has to prove it.
    FromItself,
}

/// What a backend does with the probes. It serves the clients all the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mood {
    /// It answers with this status.
    Says(u16),
    /// It says nothing once it was asked, and keeps the connection.
    IsSilent,
    /// It closes the connection on the first bytes that come.
    HangsUp,
    /// The same, with a reset.
    Resets,
    /// It closes in the middle of a head.
    Stops,
    /// Over TLS it shows the certificate of another. All goes well otherwise.
    IsAnother,
    /// Nobody listens beside, and where the clients come all goes well.
    IsShut,
}

impl Default for Mood {
    fn default() -> Self {
        Mood::Says(200)
    }
}

/// What a worker says of a backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Verdict {
    pub cluster: usize,
    pub backend: usize,
    pub is_up: bool,
}

impl Check {
    pub(super) fn draw(rng: &mut Rng, number: usize) -> Self {
        let asks = rng.chance(3, 4);
        let beside = rng.chance(2, 3);
        Check {
            number,
            asks,
            is_brief: asks && rng.chance(1, 4),
            beside,
            secrecy: match rng.below(4) {
                0 if beside => Secrecy::FromAnybody,
                1 if beside => Secrecy::FromItself,
                _ => Secrecy::None,
            },
            status: match asks {
                true => [0, 0, 204, 503][rng.below(4) as usize],
                false => 0,
            },
            interval: 1 + rng.below(2) as u32,
            // Shorter, it would pass while a busy machine lets nobody answer.
            timeout: 3,
            rises: 1 + rng.below(2) as u32,
            falls: 1 + rng.below(2) as u32,
        }
    }

    /// Whether a probe passes at a backend in this `mood`.
    pub fn passes(&self, mood: Mood) -> bool {
        match mood {
            Mood::IsShut if self.beside => false,
            Mood::IsShut => self.accepts(200),
            Mood::IsAnother if self.secrecy == Secrecy::FromItself => false,
            Mood::IsAnother => self.accepts(200),
            Mood::Says(status) => self.accepts(status),
            Mood::IsSilent | Mood::Stops => !self.asks,
            // It takes more than a connection to begin with TLS.
            Mood::HangsUp | Mood::Resets => !self.asks && self.secrecy == Secrecy::None,
        }
    }

    /// Whether a backend in this `mood` hears what a probe asks for.
    pub fn is_heard(&self, mood: Mood) -> bool {
        self.asks
            && match mood {
                Mood::IsShut => !self.beside,
                Mood::HangsUp | Mood::Resets => self.secrecy == Secrecy::None,
                Mood::IsAnother => self.secrecy != Secrecy::FromItself,
                Mood::Says(_) | Mood::IsSilent | Mood::Stops => true,
            }
    }

    fn accepts(&self, status: u16) -> bool {
        match self.status {
            _ if !self.asks => true,
            0 => status / 100 == 2,
            only => status == only,
        }
    }

    /// How long a worker may take to know. The probe in flight says nothing of what comes
    /// next.
    pub fn patience(&self) -> Duration {
        let cycle = self.longest_rest() + Duration::from_secs(self.timeout.into());
        cycle * (1 + self.rises.max(self.falls))
    }

    /// How much time there is between two probes of a backend at the most. Two cycles start
    /// an interval and a fifth of it apart, and a worker that has nothing to do looks at them
    /// once a second.
    pub fn longest_rest(&self) -> Duration {
        Duration::from_millis(1_200 * u64::from(self.interval) + 1_000)
    }
}

impl Mood {
    pub(super) fn draw(rng: &mut Rng) -> Self {
        match rng.below(12) {
            0..3 => Mood::Says(200),
            3 => Mood::Says(204),
            4 => Mood::Says(503),
            5 => Mood::IsSilent,
            6 => Mood::HangsUp,
            7 => Mood::Resets,
            8 => Mood::Stops,
            9..11 => Mood::IsAnother,
            _ => Mood::IsShut,
        }
    }
}
