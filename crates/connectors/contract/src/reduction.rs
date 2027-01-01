//! What the holder of a client token does with it, without a key of the issuer: read what it allows,
//! and keep it to less before giving it to somebody else.
//!
//! Nothing here decides on a request. [`claims`] reads a token that nobody verified, for its holder:
//! a service calls [`verify`](crate::biscuit::verify).
//!
//! A reduction is for a client token only. The issuer makes no token from one that was reduced, so the
//! reduced token of an account opens nothing. A session or a mandate never comes to an instance as it
//! is: the admin keeps it to one request with [`attenuate`](crate::biscuit::attenuate).

use std::{collections::BTreeSet, sync::LazyLock};

use biscuit_auth::{
    Biscuit, UnverifiedBiscuit,
    builder::{BlockBuilder, Check, Fact, Op, Term},
};

use crate::{
    actions::{Operation, operation_text, parse_operation},
    biscuit::{
        AUTHORITY, NotAttenuated, ONLY_BACKEND_CLUSTER, PrivateKey, PublicKey, Token, append,
        checks_of, token_limits, token_ref,
    },
};

/// The only type of token that takes a reduction.
pub(crate) const REDUCED_TYPE: &str = "client";

/// The statements of the block. A service makes them again for each block of each token.
static STATEMENTS: LazyLock<Vec<(String, Check)>> = LazyLock::new(|| {
    let source = include_str!("../attenuations/reduction.datalog");
    checks_of("reduction.datalog", source).collect()
});

/// What a holder keeps a token to. `None` leaves it as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reduction {
    /// The services that the token reaches: `http:lb-03`.
    pub audiences: Option<BTreeSet<String>>,
    pub operations: Option<BTreeSet<Operation>>,
    /// The backend clusters that it acts on, as a limit of the issuer would.
    pub backend_clusters: Option<BTreeSet<String>>,
    /// In seconds since the Unix epoch. The token is good before it, and no longer at it.
    pub until: Option<u64>,
}

/// What a token is good for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    pub audiences: BTreeSet<String>,
    pub operations: BTreeSet<Operation>,
    /// `None` is every backend cluster, and an empty set is none of them.
    pub backend_clusters: Option<BTreeSet<String>>,
    pub until: u64,
}

/// What a token says of itself. Nobody verified it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claims {
    /// How the audit of a service names it, as [`Identity`](crate::biscuit::Identity) says. A
    /// reduction keeps it.
    pub token_ref: String,
    /// The number of the root key that should verify it.
    pub root_key: Option<u32>,
    pub token_type: String,
    pub subject: String,
    /// Who can show it: the identity of a certificate, or `bearer` for anybody.
    pub holders: BTreeSet<String>,
    pub lb_clusters: BTreeSet<String>,
    /// What the issuer gave.
    pub signed: Scope,
    /// What was added since, one for each block. Each says the most that its block allows: the library
    /// does not show all of a block, and one that somebody made by hand can take more. `None` is a block
    /// that says something else, or that nobody can read for sure: it takes something away too, and this
    /// does not say what.
    pub added: Vec<Option<Reduction>>,
}

/// Why a token was not reduced. It says nothing of the token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotReduced {
    #[error("the token is not one that this version reads")]
    Unread,
    /// The library prints a name as it is, so nobody could tell where this one ends.
    #[error("a name in the token holds a quote, a backslash or a control character")]
    Unprintable,
    #[error("only the token of a client is reduced")]
    NotAClient,
    #[error("there is nothing to keep the token to")]
    Nothing,
    /// Nobody could read for sure what the block says.
    #[error(
        "a name is not made of words of letters, digits and `_ - . : @ /`, or has two slashes in a row, \
         or the end is after the year 9999"
    )]
    Unwritable,
    #[error(transparent)]
    Attenuation(#[from] NotAttenuated),
}

impl Reduction {
    /// The block, made of the statements that this reduction asks for. The values are terms, never the
    /// text of a program.
    fn block(&self) -> BlockBuilder {
        let set = |texts: Vec<String>| Term::Set(texts.into_iter().map(Term::Str).collect());
        let names = |names: &BTreeSet<String>| set(names.iter().cloned().collect());
        let operations =
            |operations: &BTreeSet<Operation>| set(operations.iter().map(operation_text).collect());
        let asked = STATEMENTS.iter().filter_map(|(id, check)| {
            let value = match id.as_str() {
                "audiences" => self.audiences.as_ref().map(names),
                "operations" => self.operations.as_ref().map(operations),
                "backend-clusters" => self.backend_clusters.as_ref().map(names),
                "until" => self.until.map(Term::Date),
                _ => None,
            };
            value.map(|value| filled(check.to_owned(), &value))
        });
        let mut block = BlockBuilder::new();
        block.checks = asked.collect();
        block
    }

    /// The reduction that made this block, or nothing when none did.
    ///
    /// It takes the values from where they should be, then makes the block again: with another word
    /// anywhere, it is another block. The text says what the block holds when each name of the token is
    /// [made of words](is_made_of_words), but for the heads of the checks, which the library does not
    /// print. A head allows nothing, and can have the check fail.
    fn of_block(source: &str) -> Option<Self> {
        let block = BlockBuilder::new().code(source).ok()?;
        let mut reduction = Self::default();
        for check in &block.checks {
            let query = check.queries.first()?;
            let value = query
                .expressions
                .first()?
                .ops
                .iter()
                .find_map(|op| match op {
                    Op::Value(value @ (Term::Set(_) | Term::Date(_))) => Some(value),
                    _ => None,
                });
            match (query.body.first()?.name.as_str(), value?) {
                ("service_audience", Term::Set(set)) => reduction.audiences = Some(texts(set)?),
                ("right_due", Term::Set(set)) => {
                    let operations = texts(set)?.into_iter().map(|text| parse_operation(&text));
                    reduction.operations = Some(operations.collect::<Option<_>>()?);
                }
                ("backend_cluster", Term::Set(set)) => {
                    reduction.backend_clusters = Some(texts(set)?);
                }
                ("time", Term::Date(date)) => reduction.until = Some(*date),
                _ => return None,
            }
        }
        let same = reduction.block().to_string() == block.to_string();
        (same && reduction != Self::default()).then_some(reduction)
    }

    /// The names that the block would hold.
    fn names(&self) -> impl Iterator<Item = &String> {
        let sets = [&self.audiences, &self.backend_clusters];
        sets.into_iter().flatten().flatten()
    }
}

/// Puts a value in the place of the parameter of a check.
fn filled(mut check: Check, value: &Term) -> Check {
    for query in &mut check.queries {
        for op in query.expressions.iter_mut().flat_map(|e| &mut e.ops) {
            if matches!(op, Op::Value(Term::Parameter(_))) {
                *op = Op::Value(value.clone());
            }
        }
        query.parameters = None;
    }
    check
}

fn texts(set: &BTreeSet<Term>) -> Option<BTreeSet<String>> {
    let texts = set.iter().map(|term| match term {
        Term::Str(text) => Some(text.to_owned()),
        _ => None,
    });
    texts.collect()
}

/// Whether the library prints a name so that it cannot be taken for something else, even where it puts
/// no quote around it: a holder chooses the names of its facts and of its variables, and the library
/// takes any. This one holds nothing that ends a name or a statement, and begins no comment. A blank
/// at an end would not be seen.
fn is_made_of_words(name: &str) -> bool {
    let mark = |c: char| matches!(c, ' ' | '_' | '-' | '.' | ':' | '@' | '/');
    name.chars().all(|c| c.is_alphanumeric() || mark(c))
        && name.trim() == name
        && !name.contains("//")
}

/// Whether the library prints a value so that it can be read again. It puts quotes around it and
/// escapes nothing.
fn is_plain(name: &str) -> bool {
    !name
        .chars()
        .any(|c| matches!(c, '"' | '\\') || c.is_control())
}

/// Adds a block that keeps a client token to less. Any holder can do it, without a key of the issuer,
/// and as many times as [`token_limits`] leaves room for. The signatures are not checked here: the
/// service that receives the token does.
///
/// What the reduction names can be more than what the token holds: it gives nothing. `next_key` is as
/// for [`attenuate`](crate::biscuit::attenuate).
pub fn reduce(
    token: &Token,
    reduction: &Reduction,
    next_key: &PrivateKey,
) -> Result<Token, NotReduced> {
    if claims(token)?.token_type != REDUCED_TYPE {
        return Err(NotReduced::NotAClient);
    }
    if *reduction == Reduction::default() {
        return Err(NotReduced::Nothing);
    }
    let block = reduction.block();
    let words = reduction.names().all(|name| is_made_of_words(name));
    if !words || Reduction::of_block(&block.to_string()).as_ref() != Some(reduction) {
        return Err(NotReduced::Unwritable);
    }
    Ok(append(token, block, next_key)?)
}

/// Reads what a token says of itself, without a root key: nobody knows whether it is true.
pub fn claims(token: &Token) -> Result<Claims, NotReduced> {
    let token = UnverifiedBiscuit::from_with_limits(token.as_bytes(), &token_limits())
        .map_err(|_| NotReduced::Unread)?;
    let names = token.block_symbols(0).map_err(|_| NotReduced::Unread)?;
    // The issuer names its facts itself, so what somebody else chose is between quotes.
    if !names.iter().all(|name| is_plain(name)) {
        return Err(NotReduced::Unprintable);
    }
    let authority = (token.print_block_source(0).ok())
        .and_then(|source| BlockBuilder::new().code(source).ok())
        .and_then(|block| authority_claims(&block.facts))
        .ok_or(NotReduced::Unread)?;
    Ok(Claims {
        token_ref: token_ref(&token.revocation_identifiers()),
        root_key: token.root_key_id(),
        added: added(
            token.block_count(),
            |block| token.block_symbols(block).ok(),
            |block| token.print_block_source(block).ok(),
        ),
        ..authority
    })
}

/// Whether every block of a token is signed, and the first one with this root key. It says neither
/// that the token is still good, nor that nobody revoked it.
pub fn is_signed_by(token: &Token, root_key: &PublicKey) -> bool {
    Biscuit::from_with_limits(token.as_bytes(), *root_key, &token_limits()).is_ok()
}

/// What the first block says, when it says it as the issuer does.
fn authority_claims(facts: &[Fact]) -> Option<Claims> {
    let understood = |fact: &Fact| AUTHORITY.contains(&fact.predicate.name.as_str());
    if !facts.iter().all(understood) {
        return None;
    }
    let all = |name| -> Vec<&[Term]> {
        let named = facts.iter().filter(|fact| fact.predicate.name == name);
        named.map(|fact| fact.predicate.terms.as_slice()).collect()
    };
    let names = |name| -> Option<BTreeSet<String>> {
        let names = all(name).into_iter().map(|terms| match terms {
            [Term::Str(text)] => Some(text.to_owned()),
            _ => None,
        });
        names.collect()
    };
    let one = |name| match all(name).as_slice() {
        [[Term::Str(text)]] => Some(text.to_owned()),
        _ => None,
    };
    let [[Term::Integer(1)]] = all("schema").as_slice() else {
        return None;
    };
    let until = match all("expires_at").as_slice() {
        [[Term::Date(date)]] => *date,
        _ => return None,
    };
    let operations = all("right").into_iter().map(|terms| match terms {
        [Term::Str(action), Term::Str(on)] => parse_operation(&format!("{action}:{on}")),
        _ => None,
    });
    let only = names(ONLY_BACKEND_CLUSTER)?;
    Some(Claims {
        token_ref: String::new(),
        root_key: None,
        token_type: one("token_type")?,
        subject: one("subject")?,
        holders: names("holder")?,
        lb_clusters: names("lb_cluster")?,
        signed: Scope {
            audiences: names("audience")?,
            operations: operations.collect::<Option<_>>()?,
            backend_clusters: Some(only).filter(|names| !names.is_empty()),
            until,
        },
        added: Vec::new(),
    })
}

/// What the blocks after the first one say, each alone.
///
/// A block takes the names of those before it by their number, so one that is not
/// [made of words](is_made_of_words) makes all that comes after unreadable.
pub(crate) fn added(
    blocks: usize,
    symbols: impl Fn(usize) -> Option<Vec<String>>,
    source: impl Fn(usize) -> Option<String>,
) -> Vec<Option<Reduction>> {
    let mut words = true;
    let added = (0..blocks).map(|block| {
        let names = symbols(block);
        words &= names.is_some_and(|names| names.iter().all(|name| is_made_of_words(name)));
        let source = (words && block > 0).then(|| source(block)).flatten();
        source.and_then(|source| Reduction::of_block(&source))
    });
    added.skip(1).collect()
}

impl Claims {
    /// The most that the token is good for, once each reduction took its part. A block that is not one
    /// takes more, so look for a `None` in [`Claims::added`].
    pub fn allowed(&self) -> Scope {
        let mut scope = self.signed.to_owned();
        for reduction in self.added.iter().flatten() {
            if let Some(kept) = &reduction.audiences {
                scope.audiences.retain(|name| kept.contains(name));
            }
            if let Some(kept) = &reduction.operations {
                scope
                    .operations
                    .retain(|operation| kept.contains(operation));
            }
            scope.backend_clusters = within(scope.backend_clusters, reduction);
            scope.until = scope.until.min(reduction.until.unwrap_or(u64::MAX));
        }
        scope
    }
}

/// The backend clusters that are left of some by a reduction.
pub(crate) fn within(
    clusters: Option<BTreeSet<String>>,
    reduction: &Reduction,
) -> Option<BTreeSet<String>> {
    match (clusters, &reduction.backend_clusters) {
        (Some(mut clusters), Some(kept)) => {
            clusters.retain(|id| kept.contains(id));
            Some(clusters)
        }
        (clusters, kept) => clusters.or_else(|| kept.to_owned()),
    }
}
