//! # Sōzu pki connector
//!
//! This application retrieves the certificates of a directory and loads them
//! into Sōzu.
//!
//! The work itself lives in the library target ([`sozu_pki_connector::run`]).
//! This file is argument parsing and nothing else.

use std::path::PathBuf;

use clap::{ArgAction, Parser};
use sozu_pki_connector::{Error, svc::logging::Output};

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
/// `crates/bin/` also calls from a context that must stay free of `async fn`.
#[paw::main]
pub fn main(args: Args) -> Result<(), Error> {
    sozu_pki_connector::run(args.config, Output::Stdout(args.verbosity.into()))
}
