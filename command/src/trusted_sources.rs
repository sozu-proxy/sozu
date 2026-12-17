//! The peers a listener accepts a PROXY protocol header from.
//!
//! A listener configured with `expect_proxy` replaces the address of the peer
//! that connected with the one a PROXY protocol header carries: in the access
//! log, in `X-Forwarded-For` and `Forwarded`, in the per-address limits and
//! towards the backend. The header is not authenticated, so whoever may send
//! one chooses the client address Sōzu reports. The PROXY protocol
//! specification leaves the control to the receiver: "The receiver SHOULD
//! ensure proper access filtering so that only trusted proxies are allowed
//! to use this protocol".
//!
//! The `proxy_protocol_trusted_sources` listener key names those sources, as
//! IP addresses and networks in CIDR notation. This module parses the key
//! ([`TrustedSources::parse`]) and answers the one question the accept path
//! asks ([`TrustedSources::trusts`]). The main process parses the list to
//! refuse a bad one when a configuration is loaded or a command received;
//! each worker parses it again when it builds or patches the listener.
//!
//! The syntax is strict on purpose, since a typo in an allow-list fails
//! open or closed without a word:
//!
//! - a network must be written with its host bits at zero: `10.1.2.3/8` is
//!   refused, with `10.0.0.0/8` suggested, instead of being read as either;
//! - an IPv4-mapped IPv6 entry (`::ffff:10.0.0.0/104`) is refused: an IPv4
//!   peer of a dual-stack socket is matched as IPv4, so such an entry would
//!   never match anything;
//! - the prefix is plain decimal digits, and nothing is trimmed.

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    str::FromStr,
};

/// Most entries one list may hold. A connection is matched against the list
/// when it is accepted, by a linear scan, so the list is bounded like every
/// other per-connection cost.
pub const MAX_TRUSTED_SOURCES: usize = 1024;

/// Why an entry of `proxy_protocol_trusted_sources`, or the list, was refused.
#[derive(thiserror::Error, Debug, PartialEq, Eq, Clone)]
pub enum TrustedSourceError {
    #[error(
        "`{0}` is neither an IP address nor a network in CIDR notation (`192.0.2.7`, `10.0.0.0/8`, `fd00::/8`)"
    )]
    Syntax(String),
    #[error("`{entry}`: a /{prefix} prefix is longer than the {max} bits of the address")]
    PrefixTooLong { entry: String, prefix: u16, max: u8 },
    #[error("`{entry}` has bits set past its /{prefix} prefix: write `{network}/{prefix}`")]
    HostBitsSet {
        entry: String,
        prefix: u8,
        network: IpAddr,
    },
    #[error(
        "`{entry}` is an IPv4-mapped IPv6 network: an IPv4 peer is matched as IPv4, write the IPv4 form"
    )]
    MappedIpv4 { entry: String },
    #[error("{count} entries: at most {MAX_TRUSTED_SOURCES} are accepted")]
    TooMany { count: usize },
}

/// An IP network: an address and the number of its leading bits that count.
///
/// Invariant, established by [`IpNetwork::from_str`]: the bits of `address`
/// past `prefix` are zero, `prefix` is at most the width of the address
/// family, and an IPv6 `address` is not IPv4-mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IpNetwork {
    address: IpAddr,
    prefix: u8,
}

/// `address` with every bit past the first `prefix` cleared.
fn mask_v4(address: Ipv4Addr, prefix: u8) -> u32 {
    debug_assert!(prefix <= 32, "an IPv4 prefix is at most 32 bits");
    // `checked_shl` answers `None` for a shift by the full width, which is
    // the /0 network: every bit is a host bit.
    let mask = u32::MAX
        .checked_shl(32 - u32::from(prefix))
        .unwrap_or_default();
    u32::from(address) & mask
}

/// `address` with every bit past the first `prefix` cleared.
fn mask_v6(address: Ipv6Addr, prefix: u8) -> u128 {
    debug_assert!(prefix <= 128, "an IPv6 prefix is at most 128 bits");
    let mask = u128::MAX
        .checked_shl(128 - u32::from(prefix))
        .unwrap_or_default();
    u128::from(address) & mask
}

impl IpNetwork {
    /// Whether `peer` belongs to this network.
    ///
    /// An IPv4-mapped IPv6 `peer` (`::ffff:a.b.c.d`, what a dual-stack socket
    /// reports for an IPv4 client) is matched as the IPv4 address it carries.
    /// The two families never match each other otherwise.
    pub fn contains(&self, peer: IpAddr) -> bool {
        let contained = match (self.address, peer.to_canonical()) {
            (IpAddr::V4(network), IpAddr::V4(peer)) => {
                mask_v4(peer, self.prefix) == u32::from(network)
            }
            (IpAddr::V6(network), IpAddr::V6(peer)) => {
                mask_v6(peer, self.prefix) == u128::from(network)
            }
            (IpAddr::V4(_), IpAddr::V6(_)) | (IpAddr::V6(_), IpAddr::V4(_)) => false,
        };
        // Pair: a network contains its own address, and never an address of
        // the other family.
        debug_assert!(
            contained || peer.to_canonical() != self.address,
            "a network must contain its own address"
        );
        debug_assert!(
            !contained || peer.to_canonical().is_ipv4() == self.address.is_ipv4(),
            "a network must not contain an address of the other family"
        );
        contained
    }

    /// The network address: its bits past [`Self::prefix`] are zero.
    pub fn address(&self) -> IpAddr {
        self.address
    }

    /// The number of leading bits an address must share with
    /// [`Self::address`] to belong to the network.
    pub fn prefix(&self) -> u8 {
        self.prefix
    }

    /// The width of the network's address family, in bits.
    fn width(&self) -> u8 {
        match self.address {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        }
    }
}

impl FromStr for IpNetwork {
    type Err = TrustedSourceError;

    fn from_str(entry: &str) -> Result<Self, Self::Err> {
        let syntax = || TrustedSourceError::Syntax(entry.to_owned());
        let (address, prefix) = match entry.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (entry, None),
        };
        // `IpAddr::from_str` takes no whitespace, no zone identifier and no
        // IPv4 octet with a leading zero, so none needs refusing here.
        let address = IpAddr::from_str(address).map_err(|_| syntax())?;
        let width: u8 = match address {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix = match prefix {
            None => width,
            Some(digits) => {
                // Plain digits only: `u16::from_str` would also take `+8`.
                if digits.is_empty()
                    || digits.len() > 3
                    || !digits.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return Err(syntax());
                }
                let prefix = digits.parse::<u16>().map_err(|_| syntax())?;
                if prefix > u16::from(width) {
                    return Err(TrustedSourceError::PrefixTooLong {
                        entry: entry.to_owned(),
                        prefix,
                        max: width,
                    });
                }
                // Checked just above: at most 128.
                prefix as u8
            }
        };
        if let IpAddr::V6(v6) = address
            && v6.to_ipv4_mapped().is_some()
        {
            return Err(TrustedSourceError::MappedIpv4 {
                entry: entry.to_owned(),
            });
        }
        let network = match address {
            IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from(mask_v4(v4, prefix))),
            IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(mask_v6(v6, prefix))),
        };
        if network != address {
            return Err(TrustedSourceError::HostBitsSet {
                entry: entry.to_owned(),
                prefix,
                network,
            });
        }
        let parsed = IpNetwork { address, prefix };
        // Post: the invariant of the type, and the network matches itself.
        debug_assert!(parsed.prefix <= parsed.width());
        debug_assert!(parsed.contains(parsed.address));
        Ok(parsed)
    }
}

impl fmt::Display for IpNetwork {
    /// The text [`IpNetwork::from_str`] reads back: a bare address for a
    /// single host, `address/prefix` otherwise.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.prefix == self.width() {
            write!(f, "{}", self.address)
        } else {
            write!(f, "{}/{}", self.address, self.prefix)
        }
    }
}

/// The parsed `proxy_protocol_trusted_sources` of one listener.
///
/// Empty means the key is unset: every peer may send a PROXY protocol
/// header, as before the key existed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedSources {
    networks: Vec<IpNetwork>,
}

impl TrustedSources {
    /// Parse the entries of the key, in order. A repeated entry is kept
    /// once. The first entry that does not parse refuses the whole list.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Self, TrustedSourceError> {
        if entries.len() > MAX_TRUSTED_SOURCES {
            return Err(TrustedSourceError::TooMany {
                count: entries.len(),
            });
        }
        let mut networks: Vec<IpNetwork> = Vec::with_capacity(entries.len());
        for entry in entries {
            let network = IpNetwork::from_str(entry.as_ref())?;
            if !networks.contains(&network) {
                networks.push(network);
            }
        }
        // Post: nothing was invented, and an empty key stays empty.
        debug_assert!(networks.len() <= entries.len());
        debug_assert_eq!(networks.is_empty(), entries.is_empty());
        Ok(TrustedSources { networks })
    }

    /// Whether the key is unset, which trusts every peer.
    pub fn is_empty(&self) -> bool {
        self.networks.is_empty()
    }

    /// The networks of the list, in the order they were written.
    pub fn networks(&self) -> &[IpNetwork] {
        &self.networks
    }

    /// Whether `peer` may send this listener a PROXY protocol header: any
    /// peer when the list is empty, a peer inside one of its networks
    /// otherwise.
    pub fn trusts(&self, peer: IpAddr) -> bool {
        self.networks.is_empty() || self.networks.iter().any(|network| network.contains(peer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("a test address must parse")
    }

    fn network(text: &str) -> IpNetwork {
        text.parse()
            .unwrap_or_else(|e| panic!("`{text}` must parse as a network: {e}"))
    }

    /// Every accepted spelling, with the prefix it was read with and the
    /// text it prints back as.
    #[test]
    fn addresses_and_networks_are_read_and_printed_back() {
        for (entry, prefix, printed) in [
            ("192.0.2.7", 32, "192.0.2.7"),
            ("192.0.2.7/32", 32, "192.0.2.7"),
            ("10.0.0.0/8", 8, "10.0.0.0/8"),
            ("172.16.0.0/12", 12, "172.16.0.0/12"),
            ("192.168.1.128/25", 25, "192.168.1.128/25"),
            ("0.0.0.0/0", 0, "0.0.0.0/0"),
            ("127.0.0.1", 32, "127.0.0.1"),
            ("2001:db8::7", 128, "2001:db8::7"),
            ("2001:db8::7/128", 128, "2001:db8::7"),
            ("fd00::/8", 8, "fd00::/8"),
            ("2001:db8::/32", 32, "2001:db8::/32"),
            ("::/0", 0, "::/0"),
            ("::1", 128, "::1"),
            ("2001:DB8::/32", 32, "2001:db8::/32"),
        ] {
            let parsed = network(entry);
            assert_eq!(parsed.prefix(), prefix, "{entry}");
            assert_eq!(parsed.to_string(), printed, "{entry}");
            assert_eq!(
                network(&parsed.to_string()),
                parsed,
                "{entry}: the printed form must read back as the same network"
            );
        }
    }

    /// Everything else is refused, each for its own reason. The entries a
    /// lenient parser would accept are the point: each would make the list
    /// mean something other than what its author read.
    ///
    /// TO SEE THIS RED: drop the `network != address` check of
    /// `IpNetwork::from_str`. `10.1.2.3/8` is then accepted as written.
    #[test]
    fn a_misspelt_entry_is_refused_with_its_reason() {
        let syntax = |entry: &str| TrustedSourceError::Syntax(entry.to_owned());
        for (entry, expected) in [
            ("", syntax("")),
            ("localhost", syntax("localhost")),
            ("10.0.0.0/", syntax("10.0.0.0/")),
            ("/8", syntax("/8")),
            ("10.0.0.0/+8", syntax("10.0.0.0/+8")),
            ("10.0.0.0/-1", syntax("10.0.0.0/-1")),
            ("10.0.0.0/ 8", syntax("10.0.0.0/ 8")),
            (" 10.0.0.0/8", syntax(" 10.0.0.0/8")),
            ("10.0.0.0/8 ", syntax("10.0.0.0/8 ")),
            ("10.0.0.0/8/8", syntax("10.0.0.0/8/8")),
            ("10.0.0.0/0008", syntax("10.0.0.0/0008")),
            ("10.0.0.0/255.0.0.0", syntax("10.0.0.0/255.0.0.0")),
            ("10.0.0/8", syntax("10.0.0/8")),
            ("010.0.0.0/8", syntax("010.0.0.0/8")),
            ("10.0.0.0-10.0.0.9", syntax("10.0.0.0-10.0.0.9")),
            ("fe80::1%eth0", syntax("fe80::1%eth0")),
            ("[2001:db8::1]", syntax("[2001:db8::1]")),
            ("192.0.2.7:443", syntax("192.0.2.7:443")),
            (
                "10.0.0.0/33",
                TrustedSourceError::PrefixTooLong {
                    entry: "10.0.0.0/33".to_owned(),
                    prefix: 33,
                    max: 32,
                },
            ),
            (
                "fd00::/129",
                TrustedSourceError::PrefixTooLong {
                    entry: "fd00::/129".to_owned(),
                    prefix: 129,
                    max: 128,
                },
            ),
            (
                "10.0.0.0/999",
                TrustedSourceError::PrefixTooLong {
                    entry: "10.0.0.0/999".to_owned(),
                    prefix: 999,
                    max: 32,
                },
            ),
            (
                "10.1.2.3/8",
                TrustedSourceError::HostBitsSet {
                    entry: "10.1.2.3/8".to_owned(),
                    prefix: 8,
                    network: ip("10.0.0.0"),
                },
            ),
            (
                "192.0.2.7/0",
                TrustedSourceError::HostBitsSet {
                    entry: "192.0.2.7/0".to_owned(),
                    prefix: 0,
                    network: ip("0.0.0.0"),
                },
            ),
            (
                "2001:db8::1/32",
                TrustedSourceError::HostBitsSet {
                    entry: "2001:db8::1/32".to_owned(),
                    prefix: 32,
                    network: ip("2001:db8::"),
                },
            ),
            (
                "::ffff:10.0.0.0/104",
                TrustedSourceError::MappedIpv4 {
                    entry: "::ffff:10.0.0.0/104".to_owned(),
                },
            ),
            (
                "::ffff:192.0.2.7",
                TrustedSourceError::MappedIpv4 {
                    entry: "::ffff:192.0.2.7".to_owned(),
                },
            ),
        ] {
            assert_eq!(IpNetwork::from_str(entry), Err(expected), "{entry:?}");
        }
    }

    /// Membership at the edges of each prefix: the first and last address of
    /// a network are inside it, and the addresses just outside are not.
    ///
    /// TO SEE THIS RED: build the mask of `mask_v4` with
    /// `u32::MAX << (32 - prefix)` wrapped (`wrapping_shl`). A /0 network
    /// then keeps every bit and contains only `0.0.0.0`.
    #[test]
    fn a_network_contains_its_addresses_and_no_other() {
        for (entry, peer, expected) in [
            ("10.0.0.0/8", "10.0.0.0", true),
            ("10.0.0.0/8", "10.255.255.255", true),
            ("10.0.0.0/8", "9.255.255.255", false),
            ("10.0.0.0/8", "11.0.0.0", false),
            ("192.168.1.128/25", "192.168.1.128", true),
            ("192.168.1.128/25", "192.168.1.255", true),
            ("192.168.1.128/25", "192.168.1.127", false),
            ("192.168.1.128/25", "192.168.2.128", false),
            ("192.0.2.7", "192.0.2.7", true),
            ("192.0.2.7", "192.0.2.6", false),
            ("192.0.2.7", "192.0.2.8", false),
            ("0.0.0.0/0", "0.0.0.0", true),
            ("0.0.0.0/0", "255.255.255.255", true),
            ("0.0.0.0/0", "203.0.113.9", true),
            ("fd00::/8", "fd00::", true),
            ("fd00::/8", "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", true),
            ("fd00::/8", "fc00::1", false),
            ("fd00::/8", "fe00::", false),
            ("2001:db8::7", "2001:db8::7", true),
            ("2001:db8::7", "2001:db8::8", false),
            ("::/0", "::", true),
            ("::/0", "2001:db8::1", true),
            ("::/0", "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", true),
            // The two families never match each other.
            ("0.0.0.0/0", "2001:db8::1", false),
            ("0.0.0.0/0", "::1", false),
            ("::/0", "203.0.113.9", false),
            ("127.0.0.1", "::1", false),
            ("::1", "127.0.0.1", false),
            // An IPv4 client of a dual-stack socket is an IPv4 peer.
            ("10.0.0.0/8", "::ffff:10.1.2.3", true),
            ("10.0.0.0/8", "::ffff:11.1.2.3", false),
            ("192.0.2.7", "::ffff:192.0.2.7", true),
            ("::/0", "::ffff:10.1.2.3", false),
            ("0.0.0.0/0", "::ffff:10.1.2.3", true),
        ] {
            assert_eq!(
                network(entry).contains(ip(peer)),
                expected,
                "{entry} contains {peer}"
            );
        }
    }

    /// An empty list is the unset key and trusts everyone; a list trusts
    /// exactly the union of its networks.
    #[test]
    fn a_list_trusts_the_union_of_its_networks_and_everyone_when_empty() {
        let unset = TrustedSources::parse::<&str>(&[]).expect("an empty list parses");
        assert!(unset.is_empty());
        for peer in ["203.0.113.9", "127.0.0.1", "2001:db8::1", "::ffff:10.1.2.3"] {
            assert!(unset.trusts(ip(peer)), "an unset key trusts {peer}");
        }

        let list = TrustedSources::parse(&["10.0.0.0/8", "192.0.2.7", "fd00::/8", "10.0.0.0/8"])
            .expect("the list parses");
        assert!(!list.is_empty());
        assert_eq!(
            list.networks().len(),
            3,
            "a repeated entry is kept once: {:?}",
            list.networks()
        );
        for (peer, expected) in [
            ("10.9.8.7", true),
            ("192.0.2.7", true),
            ("fd12::1", true),
            ("::ffff:10.9.8.7", true),
            ("192.0.2.8", false),
            ("203.0.113.9", false),
            ("127.0.0.1", false),
            ("2001:db8::1", false),
            ("::1", false),
        ] {
            assert_eq!(list.trusts(ip(peer)), expected, "{peer}");
        }
    }

    /// One bad entry refuses the whole list, and so does a list past the
    /// bound: a list is never applied in part.
    #[test]
    fn one_bad_entry_or_too_many_refuses_the_whole_list() {
        assert_eq!(
            TrustedSources::parse(&["10.0.0.0/8", "10.1.2.3/8"]),
            Err(TrustedSourceError::HostBitsSet {
                entry: "10.1.2.3/8".to_owned(),
                prefix: 8,
                network: ip("10.0.0.0"),
            })
        );

        let at_the_bound: Vec<String> = (0..MAX_TRUSTED_SOURCES)
            .map(|i| format!("10.{}.{}.0/24", i / 256, i % 256))
            .collect();
        let parsed = TrustedSources::parse(&at_the_bound).expect("a list at the bound parses");
        assert_eq!(parsed.networks().len(), MAX_TRUSTED_SOURCES);

        let mut past_the_bound = at_the_bound;
        past_the_bound.push("192.0.2.7".to_owned());
        assert_eq!(
            TrustedSources::parse(&past_the_bound),
            Err(TrustedSourceError::TooMany {
                count: MAX_TRUSTED_SOURCES + 1
            })
        );
    }
}
