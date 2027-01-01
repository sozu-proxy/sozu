//! # Sōzu connector issuer
//!
//! The work itself lives in the library target ([`sozu_connector_issuer::cli::run`]). This file is
//! argument parsing and nothing else.

use std::process::ExitCode;

use clap::Parser;
use sozu_connector_issuer::cli::{IssuerArgs, run};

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
    #[clap(flatten)]
    pub issuer: IssuerArgs,
}

fn main() -> ExitCode {
    let args = Args::parse();
    if let Err(error) = harden() {
        eprintln!("could not keep the memory of this process to itself: {error}");
        return ExitCode::FAILURE;
    }
    match run(args.issuer, args.json) {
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
