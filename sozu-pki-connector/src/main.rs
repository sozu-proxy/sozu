//! # Sōzu pki connector
//!
//! This application retrieves PKI material from a directory and loads it into
//! Sōzu.
//!
//! The work itself lives in the library target ([`sozu_pki_connector::run`]),
//! so this binary and `sozu connector pki` (#2002) run the same code rather
//! than two copies that drift. This file is argument parsing and nothing else.

use std::path::PathBuf;

use clap::{ArgAction, Parser};
use sozu_pki_connector::Error;

// -----------------------------------------------------------------------------
// Args

/// A connector that watch a directory at regular interval that contains pki to
/// load incoming certificates.
#[derive(Parser, PartialEq, Eq, Clone, Debug)]
#[command(author, version, about, long_about = None)]
pub struct Args {
    /// Increase verbosity
    #[clap(short = 'v', global = true, action = ArgAction::Count)]
    pub verbosity: u8,
    /// Path to the configuration file of the pki connector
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
/// `bin/` also calls from a context that must stay free of `async fn`.
#[paw::main]
pub fn main(args: Args) -> Result<(), Error> {
    sozu_pki_connector::run(args.config, args.verbosity as usize)
}
