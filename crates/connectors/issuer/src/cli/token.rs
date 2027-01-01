//! # Token commands module
//!
//! What the holder of a token does with it: read what it allows, and keep it to less before giving
//! it to somebody else. Neither needs a key of the issuer, nor its directory.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use clap::{ArgGroup, Subcommand};
use serde_json::{Value, json};
use sozu_connector_contract::{
    actions::{Operation, Service, operation_text},
    biscuit::{NotAttenuated, PublicKey, Token, token_limits},
    reduction::{Claims, NotReduced, Reduction, Scope, claims, is_signed_by, reduce},
    types::BackendClusterId,
};

use super::{
    Answer, Expiry, client_operation, clock, date, deliver, former_token, listed, of_no_use,
    over_a_token, print, quoted, read_given, read_token, texts,
};
use crate::issuer::{audience, keys, names::Name, sign::BEARER};

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("'{0}' holds no token that this version reads")]
    Unread(PathBuf),
    /// Sōzu takes them in the name of a backend cluster, and so does the issuer.
    #[error(
        "the token in '{0}' holds a name with a quote, a backslash or a control character, and this \
         command could not say where the name ends"
    )]
    Unprintable(PathBuf),
    #[error("only the token of a client is reduced, and this one is of type {0}")]
    NotAClient(String),
    /// The issuer signs no session from a token that was reduced, or the reduction would be lost.
    #[error(
        "the token of an account opens nothing once it is reduced. For an operator who has to do less, \
         renew the account with fewer operations"
    )]
    OfAnAccount,
    /// The holder would wait for a right that its token never had.
    #[error("the token does not hold {0}: `token show` says what it allows")]
    NotHeld(String),
    #[error("the token is over since {0}")]
    Over(String),
    #[error(
        "the token ends at {0}, before what `--expires` says. Without it, the end stays the same"
    )]
    EndsBefore(String),
    #[error("`--expires` gives an end that is past")]
    EndsNow,
    #[error("the token takes no more reduction: reduce the one that it was made from")]
    Full,
    #[error(
        "this is too much for one reduction: name fewer of them, or keep to the operations first, then \
         to the backend clusters in a second one. A token takes three"
    )]
    TooMuch,
    #[error("{0}")]
    NotReduced(NotReduced),
    /// It can be the token to reduce, or the one of an account, which nobody can make again.
    #[error(
        "the token in '{0}' would be lost, and the new one does not replace it: it is not of the same \
         client, or has fewer reductions. Give another file to `--out`"
    )]
    WouldBeLost(PathBuf),
    #[error("'{0}' is not a public root key: give the `.pub` file that the issuer wrote")]
    NotARootKey(PathBuf),
    #[error("the token is not signed with this root key, so nobody knows who wrote what it says")]
    NotSigned,
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum TokenCmd {
    /// Make a token that does less from the token of a client, for a script for example.
    ///
    /// It needs no key, and the issuer does not know of it. The first token stays as it is, and
    /// whoever gets the new one cannot go back to it. To revoke one revokes the other.
    #[clap(
        name = "attenuate",
        about = "make a token that does less from the token of a client"
    )]
    #[command(group(
        ArgGroup::new("less")
            .args(["members", "allow", "backend_clusters", "expires"])
            .required(true)
            .multiple(true)
    ))]
    Attenuate {
        /// File that holds the token of a client
        #[clap(long = "token-file")]
        token_file: PathBuf,
        /// Keep it to this instance. Repeat it for each
        #[clap(long = "member")]
        members: Vec<Name>,
        /// Keep it to this operation, `config:read:backend` for example. Repeat it for each
        #[clap(long = "allow", value_parser = client_operation)]
        allow: Vec<Operation>,
        /// Keep it to this backend cluster, the `cluster_id` of Sōzu. Repeat it for each
        #[clap(long = "backend-cluster")]
        backend_clusters: Vec<BackendClusterId>,
        /// When it ends: a duration (`10m`) or a time (`2027-02-28T18:00:00Z`), before the end of the
        /// first token
        #[clap(long = "expires")]
        expires: Option<Expiry>,
        /// File where the new token goes. It takes the place of a former one, but not of a token with
        /// fewer reductions
        #[clap(long = "out")]
        out: PathBuf,
    },
    /// Show what a token says of itself: who can show it, where, and what it allows until when.
    ///
    /// Whoever holds a token can read it. Nobody knows whether it is true without the public root
    /// key, and this command does not know whether the token is revoked.
    #[clap(name = "show", about = "show what a token allows")]
    Show {
        /// File that holds the token
        #[clap(long = "token-file")]
        token_file: PathBuf,
        /// Public root key to check the signature with: the `.pub` file of an instance
        #[clap(long = "root-key")]
        root_key: Option<PathBuf>,
    },
}

/// Runs a command, and prints its answer on the standard output: text, or JSON with `json`.
pub fn run(cmd: TokenCmd, json: bool) -> Result<(), super::Error> {
    print(&execute(cmd, clock()?)?, json)
}

fn execute(cmd: TokenCmd, now: u64) -> Result<Answer, super::Error> {
    match cmd {
        TokenCmd::Attenuate {
            token_file,
            members,
            allow,
            backend_clusters,
            expires,
            out,
        } => {
            let token = read_token(&token_file)?;
            let asked = Reduction {
                audiences: some(members.iter().map(|name| audience(Service::Http, name))),
                operations: some(allow.into_iter()),
                backend_clusters: some(backend_clusters.iter().map(|id| id.as_str().to_owned())),
                until: expires.map(|expires| expires.at(now)),
            };
            let held = said_by(&token, &token_file)?;
            check(&held, &asked, now)?;
            let delivery = over_a_token(&out)?;
            if former_token(&out).is_some_and(|former| !is_made_again(&former, &held)) {
                return Err(Error::WouldBeLost(out).into());
            }
            let reduced = reduce(&token, &asked, &keys::of_a_block()).map_err(Error::from)?;
            let described = describe(&said_by(&reduced, &out)?, Signature::NotChecked, now);
            deliver(delivery, &reduced.to_base64(), "Run this command again")?;
            Ok(Answer {
                json: json!({"token": described.json, "file": out}),
                text: format!(
                    "Wrote a token that does less in {}. The first one stays as it was.\n{}",
                    out.display(),
                    described.text
                ),
            })
        }
        TokenCmd::Show {
            token_file,
            root_key,
        } => {
            let token = read_token(&token_file)?;
            let claims = said_by(&token, &token_file)?;
            let signature = match root_key {
                None => Signature::NotChecked,
                Some(path) if is_signed_by(&token, &read_root_key(&path)?) => Signature::Good,
                Some(_) => return Err(Error::NotSigned.into()),
            };
            Ok(describe(&claims, signature, now))
        }
    }
}

impl From<NotReduced> for Error {
    fn from(error: NotReduced) -> Self {
        match error {
            NotReduced::Attenuation(NotAttenuated::BeyondLimits) => Self::TooMuch,
            NotReduced::Attenuation(NotAttenuated::Closed) => Self::Full,
            error => Self::NotReduced(error),
        }
    }
}

/// An option that nobody gave says nothing, which is not the same as an empty list.
fn some<T: Ord>(values: impl Iterator<Item = T>) -> Option<BTreeSet<T>> {
    Some(values.collect()).filter(|values: &BTreeSet<T>| !values.is_empty())
}

fn said_by(token: &Token, path: &Path) -> Result<Claims, Error> {
    claims(token).map_err(|error| match error {
        NotReduced::Unprintable => Error::Unprintable(path.to_owned()),
        _ => Error::Unread(path.to_owned()),
    })
}

/// Refuses what would make a token that opens less than its holder thinks.
fn check(claims: &Claims, asked: &Reduction, now: u64) -> Result<(), Error> {
    match claims.token_type.as_str() {
        "client" => {}
        "account" => return Err(Error::OfAnAccount),
        other => return Err(Error::NotAClient(quoted([other]))),
    }
    let held = claims.allowed();
    if held.until <= now {
        return Err(Error::Over(date(held.until)));
    }
    let (most, added) = (token_limits().max_blocks, claims.added.len());
    if added + 1 >= most {
        return Err(Error::Full);
    }
    let absent = (asked.audiences.iter().flatten()).find(|name| !held.audiences.contains(*name));
    if let Some(name) = absent {
        return Err(Error::NotHeld(format!("the instance `{name}`")));
    }
    let absent = asked.operations.iter().flatten();
    if let Some(operation) = (absent.copied()).find(|one| !held.operations.contains(one)) {
        return Err(Error::NotHeld(operation_text(&operation)));
    }
    if let Some(clusters) = &held.backend_clusters {
        let absent = asked.backend_clusters.iter().flatten();
        if let Some(id) = absent.into_iter().find(|id| !clusters.contains(*id)) {
            let id = quoted([id.as_str()]);
            return Err(Error::NotHeld(format!("the backend cluster {id}")));
        }
    }
    match asked.until {
        Some(until) if until <= now => Err(Error::EndsNow),
        Some(until) if until > held.until => Err(Error::EndsBefore(date(held.until))),
        _ => Ok(()),
    }
}

/// Whether a reduction of the token that is `held` takes the place of another one. That one is of the
/// same client and took more reductions than `held`, so it is not `held`, nor one of those that `held`
/// was made from.
fn is_made_again(former: &Token, held: &Claims) -> bool {
    claims(former)
        .is_ok_and(|former| former.subject == held.subject && former.added.len() > held.added.len())
}

fn read_root_key(path: &Path) -> Result<PublicKey, super::Error> {
    let key = read_given(path)?.trim().parse();
    Ok(key.map_err(|_| Error::NotARootKey(path.to_owned()))?)
}

// -----------------------------------------------------------------------------
// Answers

#[derive(Clone, Copy, PartialEq, Eq)]
enum Signature {
    Good,
    NotChecked,
}

fn describe(claims: &Claims, signature: Signature, now: u64) -> Answer {
    let Scope {
        audiences,
        operations,
        backend_clusters,
        until,
    } = claims.allowed();
    let unread = claims.added.iter().filter(|added| added.is_none()).count();
    let (bearer, over) = (claims.holders.contains(BEARER), until <= now);
    let names = |names: &BTreeSet<String>| quoted(names.iter().map(String::as_str));
    let clusters = match &backend_clusters {
        None => "no limit".to_owned(),
        Some(clusters) => names(clusters),
    };
    let number = (claims.root_key).map_or_else(String::new, |number| format!(" {number}"));
    let mut text = format!(
        "Token {} of {}, of type {}\n  \
           Signature: {}\n  \
           Shown by: {}\n  \
           Clusters of load balancers: {}\n  \
           Services: {}\n  \
           Operations: {}\n  \
           Backend clusters: {clusters}\n  \
           {}: {}\n",
        claims.token_ref,
        quoted([claims.subject.as_str()]),
        quoted([claims.token_type.as_str()]),
        match signature {
            Signature::Good => "good".to_owned(),
            Signature::NotChecked =>
                format!("not checked. It needs the public root key{number}, with `--root-key`"),
        },
        if bearer {
            "anyone who has it".to_owned()
        } else {
            format!("the certificate of {}", names(&claims.holders))
        },
        names(&claims.lb_clusters),
        names(&audiences),
        listed(&operations),
        if over { "Over since" } else { "Until" },
        date(until),
    );
    if !claims.added.is_empty() {
        text += &format!("  Reductions: {}\n", claims.added.len());
    }
    if unread > 0 {
        text += &format!(
            "  {unread} of its restrictions are not known to this command: it allows less than what \
             is above\n"
        );
    }
    text += &of_no_use(&operations, backend_clusters.is_some());
    text += "This command does not know whether the token is revoked.\n";
    Answer {
        json: json!({
            "token_ref": claims.token_ref,
            "token_type": claims.token_type,
            "subject": claims.subject,
            "root_key": claims.root_key,
            "signature": match signature {
                Signature::Good => "good",
                Signature::NotChecked => "not_checked",
            },
            "holders": claims.holders,
            "lb_clusters": claims.lb_clusters,
            "audiences": audiences,
            "operations": texts(&operations),
            "only_backend_clusters": backend_clusters.map_or(Value::Null, |ids| json!(ids)),
            "expires_at": date(until),
            "over": over,
            "reductions": claims.added.len(),
            "unknown_restrictions": unread,
        }),
        text,
    }
}
