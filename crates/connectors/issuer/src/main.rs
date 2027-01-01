//! # Sōzu connector issuer
//!
//! The work itself lives in the library target ([`sozu_connector_issuer::cli`]). This file is
//! argument parsing and nothing else.

use std::{path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand};
use sozu_connector_issuer::cli::{
    self, IssuerArgs, IssuerCmd, STATE,
    token::{self, TokenCmd},
};

/// Sign the tokens and the certificates that the connectors of Sōzu accept, and revoke the tokens.
///
/// The issuer alone holds the private root key. Run it on a machine, or at least under an account,
/// that no connector uses.
#[derive(Parser, PartialEq, Eq, Clone, Debug)]
#[command(author, version, about)]
pub struct Args {
    /// Print the answer in JSON
    #[clap(short = 'j', long = "json", global = true)]
    pub json: bool,
    /// Directory of the keys and of the journal. No other account may have a right on it. `token`
    /// does not read it.
    #[clap(long = "state", global = true, default_value = STATE)]
    pub state: PathBuf,
    #[clap(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum Cmd {
    #[clap(flatten)]
    Issuer(IssuerCmd),
    /// Read a token, or make one that does less. The holder of a token can do it: it needs no key.
    #[clap(name = "token", about = "read a token, or make one that does less")]
    Token {
        #[clap(subcommand)]
        cmd: TokenCmd,
    },
}

fn main() -> ExitCode {
    let args = Args::parse();
    if let Err(error) = harden() {
        eprintln!("could not keep the memory of this process to itself: {error}");
        return ExitCode::FAILURE;
    }
    let done = match args.cmd {
        Cmd::Issuer(cmd) => {
            let state = args.state;
            cli::run(IssuerArgs { state, cmd }, args.json)
        }
        Cmd::Token { cmd } => token::run(cmd, args.json),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Writes no core dump, and lets no other process of the account read the memory: it holds the root
/// key while it signs. `sozu` does the same when it starts (`harden_process`, in
/// `crates/bin/src/util.rs`).
fn harden() -> nix::Result<()> {
    nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    nix::sys::prctl::set_dumpable(false)?;
    Ok(())
}
