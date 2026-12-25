//! # Sōzu pulsar connector
//!
//! This application retrieves requests from a pulsar topic and forwards them
//! to Sōzu.
//!
//! The work itself lives in the library target
//! ([`sozu_pulsar_connector::run`]), so this binary and `sozu connector
//! pulsar` (#2002) run the same code rather than two copies that drift. This
//! file is argument parsing and nothing else.

use std::path::PathBuf;

use clap::{ArgAction, Parser};
use sozu_pulsar_connector::{Error, svc::logging::Output};

// -----------------------------------------------------------------------------
// Args

/// A connector to listen to pulsar topics for `RequestType`, it then forward
/// them to Sōzu using a batching method through the `RequestType::LoadState`
/// request.
#[derive(Parser, PartialEq, Eq, Clone, Debug)]
#[command(author, version, about, long_about = None)]
pub struct Args {
    /// Increase verbosity
    #[clap(short = 'v', global = true, action = ArgAction::Count)]
    pub verbosity: u8,
    /// Path to the configuration file of the pulsar connector
    #[clap(short = 'c', long = "config")]
    pub config: Option<PathBuf>,
}

impl paw::ParseArgs for Args {
    type Error = Error;

    fn parse_args() -> Result<Self, Self::Error> {
        Ok(Self::parse())
    }
}

// -----------------------------------------------------------------------------
// main

/// Not `#[tokio::main]`: the runtime belongs to the library entry point, which
/// `crates/bin/` also calls from a context that must stay free of `async fn`.
#[paw::main]
pub fn main(args: Args) -> Result<(), Error> {
    sozu_pulsar_connector::run(args.config, Output::Stdout(args.verbosity.into()))
}
