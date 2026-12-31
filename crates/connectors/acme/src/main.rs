//! # Sōzu acme connector
//!
//! This application obtains certificates from an ACME server and loads them into
//! Sōzu.
//!
//! The work itself lives in the library target ([`sozu_acme_connector::run`]).
//! This file is argument parsing and nothing else.

use std::path::PathBuf;

use clap::{ArgAction, Parser};
use sozu_acme_connector::{Error, svc::logging::Output};

// -----------------------------------------------------------------------------
// Args

/// A connector that obtains certificates from an ACME server, renews them and loads
/// them into Sōzu.
#[derive(Parser, PartialEq, Eq, Clone, Debug)]
#[command(author, version, about, long_about = None)]
pub struct Args {
    /// Increase verbosity
    #[clap(short = 'v', global = true, action = ArgAction::Count)]
    pub verbosity: u8,
    /// Path to the configuration file of the acme connector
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
    sozu_acme_connector::run(args.config, Output::Stdout(args.verbosity.into()))
}
