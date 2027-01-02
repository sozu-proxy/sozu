//! # Command line module
//!
//! The commands of the issuer, for the `sozu` binary and for the standalone one. What they print
//! never holds a token: a token goes to the file of `--out`, which only its owner reads.

use std::{
    collections::BTreeSet,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

use clap::{ArgGroup, Args, Subcommand};
use data_encoding::BASE64URL_NOPAD;
use serde_json::{Value, json};
use sozu_connector_contract::{
    actions::{
        Operation, account_operations, operation_text, parse_operation,
        possible_within_backend_clusters,
    },
    biscuit::Token,
    types::{BackendClusterId, SignedList},
};
use time::{
    Date, OffsetDateTime, PrimitiveDateTime, Time, format_description::well_known::Rfc3339,
};

pub mod token;

use crate::issuer::{
    self, AccountRequest, ClientRequest, Issuer, Restoration, Target,
    accounts::{self, Role, Stops},
    ca::{self, Endpoint},
    client_operations,
    files::{self, Delivery},
    names::{Name, NotAName},
    public_keys,
    registry::{Account, Issued, Mandate, Registry},
};

/// Where the issuer keeps its keys and its journal.
pub const STATE: &str = "/var/lib/sozu-issuer";

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Issuer(#[from] issuer::Error),
    #[error(transparent)]
    Token(#[from] token::Error),
    #[error(transparent)]
    File(#[from] files::Error),
    #[error("the clock of this machine is before 1970")]
    Clock,
    #[error("{0} is not a token in base64url")]
    NotAToken(PathBuf),
    #[error("{0} is not a revocation list in base64url")]
    NotAList(PathBuf),
    #[error("give at least one operation, with `--role` or `--allow`")]
    NoOperation,
    /// What somebody gave is not in it: it could be a token.
    #[error("the value of `{0}` has not the right form: {1}")]
    NotAName(&'static str, NotAName),
    /// Nor is this one on the screen: a token opens something, and a list names what is revoked.
    #[error("expected the path of a file that holds the token or the list, and not what it holds")]
    NotAPath,
    #[error("'{0}' is there, and it is no token: this command writes over a former token only")]
    NotAFormerToken(PathBuf),
    #[error(
        "`restore` found that somebody renewed or closed `{0}` after this copy of the journal, or \
         could have, and the copy does not know what it holds since: give its operations, with `--role` \
         or `--allow`, and its limit, with `--backend-cluster` or `--all-backend-clusters`"
    )]
    Forgotten(Name),
    #[error("nothing was done: answer `yes`, or give `--yes`")]
    NotConfirmed,
    /// It is in the journal, so it can be revoked. Nobody has it.
    #[error("it is signed, and could not be written: {0}. {1}")]
    Lost(files::Error, &'static str),
    #[error("failed to read the answer, {0}")]
    Read(io::Error),
    #[error("failed to print the answer, {0}")]
    Print(io::Error),
}

// -----------------------------------------------------------------------------
// Commands

/// What `sozu connector issuer` and the standalone binary read.
#[derive(Args, PartialEq, Eq, Clone, Debug)]
pub struct IssuerArgs {
    /// Directory of the keys and of the journal. No other account may have a right on it.
    #[clap(long = "state", global = true, default_value = STATE)]
    pub state: PathBuf,
    #[clap(subcommand)]
    pub cmd: IssuerCmd,
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum IssuerCmd {
    /// Create the root key, the certification authority and the identity of the admin.
    #[clap(
        name = "init",
        about = "create the root key and the certification authority"
    )]
    Init {
        /// Name of the cluster of load balancers, `jardin` for example
        #[clap(long = "lb-cluster")]
        lb_cluster: Name,
        /// DNS name or IP address at which the instances reach the admin. Repeat it for each
        #[clap(long = "address")]
        addresses: Vec<Endpoint>,
    },
    /// Show what this issuer is, with the fingerprints to compare on the other machines.
    #[clap(
        name = "show",
        about = "show the fingerprints, the instances and the clients"
    )]
    Show,
    /// Sign the certificate of a client, for 30 days.
    ///
    /// The client creates its key and its request where it runs: the key does not leave.
    #[clap(
        name = "client-certificate",
        about = "sign the certificate of a client"
    )]
    ClientCertificate {
        /// Name of the client
        #[clap(long = "client")]
        client: Name,
        /// Certificate request, in PEM
        #[clap(long = "request")]
        request: PathBuf,
        /// Directory where the certificate and the authority go
        #[clap(long = "out")]
        out: PathBuf,
    },
    /// Sign the token of a client, for some instances.
    ///
    /// The client can keep it to less by itself, with `sozu connector token attenuate`.
    #[clap(name = "client-token", about = "sign the token of a client")]
    ClientToken {
        /// Name of the client
        #[clap(long = "client")]
        client: Name,
        /// Instance that the token is for. Repeat it for each
        #[clap(long = "member", required = true)]
        members: Vec<Name>,
        /// Operation that the token allows, `config:read:backend` for example. Repeat it for each
        #[clap(long = "allow", required = true, value_parser = client_operation)]
        allow: Vec<Operation>,
        /// Keep the token to this backend cluster, the `cluster_id` of Sōzu. Repeat it for each.
        /// Without it, the token is good for all of them
        #[clap(long = "backend-cluster")]
        backend_clusters: Vec<BackendClusterId>,
        /// How long the token lasts, 24 hours at most, and 1 hour with `--bearer`
        #[clap(long = "expires")]
        expires: Option<Expiry>,
        /// Let anyone who has the token show it, without a certificate. It then only reads
        #[clap(long = "bearer")]
        bearer: bool,
        /// File where the token goes. It takes the place of the former one
        #[clap(long = "out")]
        out: PathBuf,
    },
    /// Sign the certificate of an instance, for 30 days, and its token, for 24 hours.
    ///
    /// The same command renews them.
    #[clap(
        name = "member-certificate",
        about = "sign the certificate and the token of an instance"
    )]
    MemberCertificate {
        /// Name of the instance
        #[clap(long = "member")]
        member: Name,
        /// Certificate request, in PEM
        #[clap(long = "request")]
        request: PathBuf,
        /// DNS name or IP address at which the instance is reached. Repeat it for each
        #[clap(long = "address")]
        addresses: Vec<Endpoint>,
        /// Directory where the certificate, the token, the authority, the public root keys and the
        /// revocation list go
        #[clap(long = "out")]
        out: PathBuf,
    },
    /// Revoke the tokens of a client or of an instance, a mandate, or one token.
    ///
    /// For an operator, renew or close the account instead. The instances know it from the next
    /// revocation list. A certificate is not revoked: when somebody stole its key, give no other
    /// token to its name.
    #[clap(name = "revoke", about = "revoke tokens")]
    #[command(group(ArgGroup::new("target").required(true)))]
    Revoke {
        /// Every token of this client
        #[clap(long = "client", group = "target")]
        client: Option<String>,
        /// Every token of this instance
        #[clap(long = "member", group = "target")]
        member: Option<String>,
        /// Identifier of a mandate, `mdt-…`
        #[clap(long = "mandate", group = "target")]
        mandate: Option<String>,
        /// Reference of a token, as an audit writes it
        #[clap(long = "token-ref", group = "target")]
        token_ref: Option<String>,
        /// File that holds the token
        #[clap(long = "token-file", group = "target")]
        token_file: Option<PathBuf>,
    },
    /// Sign the revocation list, for `PUT /v1/revocation-list` of each instance.
    ///
    /// An instance refuses to write once its list is 10 minutes old, and to read after a day.
    #[clap(name = "revocation-list", about = "sign the revocation list")]
    RevocationList {
        /// File where the list goes. It takes the place of the former one, which the issuer reads as
        /// it does with `--last-known`
        #[clap(long = "out")]
        out: PathBuf,
        /// Newest list that an instance holds. The issuer finds out with it that its journal is an
        /// older copy, and that it does not know all that it revoked
        #[clap(long = "last-known")]
        last_known: Option<PathBuf>,
    },
    /// Go on with a journal that was restored from an older copy.
    ///
    /// Take the newest list that an instance holds, not the one of the admin. Run it before any
    /// other command.
    #[clap(
        name = "restore",
        about = "go on with a journal restored from an older copy"
    )]
    Restore {
        /// Newest list that an instance holds
        #[clap(long = "revocation-list")]
        revocation_list: PathBuf,
        /// Do not ask for a confirmation
        #[clap(long = "yes")]
        yes: bool,
    },
    /// Open, list, renew and close the accounts of the operators.
    #[clap(name = "account", about = "manage the accounts of the operators")]
    Account {
        #[clap(subcommand)]
        cmd: AccountCmd,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum AccountCmd {
    /// Open an account and sign its token.
    #[clap(name = "add", about = "open an account and sign its token")]
    Add {
        /// Name of the account. It is never used again, even once the account is closed
        account: Name,
        #[clap(flatten)]
        operations: Operations,
        /// Keep the account to this backend cluster, the `cluster_id` of Sōzu. Repeat it for each.
        /// Without it, the account is good for all of them
        #[clap(long = "backend-cluster")]
        backend_clusters: Vec<BackendClusterId>,
        /// End of the token: a duration (`30d`, `12h`) or a date (`2027-02-28`), 90 days at most
        #[clap(long = "expires", default_value = "30d")]
        expires: Expiry,
        /// New file where the token goes
        #[clap(long = "out")]
        out: PathBuf,
    },
    /// List the accounts, with their state and their operations.
    #[clap(name = "list", about = "list the accounts")]
    List,
    /// Show an account, with its state, its operations and its mandates.
    #[clap(name = "show", about = "show an account")]
    Show {
        /// Name of the account
        account: Name,
    },
    /// Sign a new token, and stop the former one, its sessions and its mandates.
    ///
    /// It is also how the operations and the backend clusters of an account change. Without an option
    /// for them, they stay the same.
    #[clap(name = "renew", about = "sign a new token for an account")]
    Renew {
        /// Name of the account
        account: Name,
        #[clap(flatten)]
        operations: Operations,
        /// Keep the account to this backend cluster, and no more to the former ones. Repeat it for
        /// each
        #[clap(long = "backend-cluster")]
        backend_clusters: Vec<BackendClusterId>,
        /// Keep the account to no backend cluster any more: it is good for all of them
        #[clap(long = "all-backend-clusters", conflicts_with = "backend_clusters")]
        all_backend_clusters: bool,
        /// End of the token: a duration (`30d`, `12h`) or a date (`2027-02-28`), 90 days at most
        #[clap(long = "expires", default_value = "30d")]
        expires: Expiry,
        /// Let the mandates go on that the account could still grant. Do not use it after a theft
        #[clap(long = "keep-mandates")]
        keep_mandates: bool,
        /// File where the token goes. It takes the place of the former one
        #[clap(long = "out")]
        out: PathBuf,
        /// Do not ask for a confirmation
        #[clap(long = "yes")]
        yes: bool,
    },
    /// Close an account for good, and stop its token, its sessions and its mandates.
    #[clap(name = "close", about = "close an account for good")]
    Close {
        /// Name of the account
        account: Name,
        /// Do not ask for a confirmation
        #[clap(long = "yes")]
        yes: bool,
    },
}

#[derive(Args, PartialEq, Eq, Clone, Debug, Default)]
pub struct Operations {
    /// Operations of a role: `operator` has all the ordinary ones
    #[clap(long = "role")]
    pub role: Option<Role>,
    /// Operation that the account allows, `config:apply:backend` for example. Repeat it for each.
    /// The command adds what the console needs to go with it, and shows it
    #[clap(long = "allow", value_parser = account_operation)]
    pub allow: Vec<Operation>,
}

impl Operations {
    fn asked(&self) -> BTreeSet<Operation> {
        let of_role = self.role.map(Role::operations).unwrap_or_default();
        of_role.into_iter().chain(self.allow.to_owned()).collect()
    }
}

/// When a token ends, as somebody writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expiry {
    /// So many seconds after now.
    After(u64),
    /// In seconds since the Unix epoch.
    At(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "expected a duration (`30d`, `12h`, `45m`, `90s`), a date (`2027-02-28`, which starts at 00:00 \
     UTC) or a time (`2027-02-28T18:00:00Z`)"
)]
pub struct NotAnExpiry;

impl FromStr for Expiry {
    type Err = NotAnExpiry;

    fn from_str(text: &str) -> Result<Self, NotAnExpiry> {
        let units = [('d', 24 * 3600), ('h', 3600), ('m', 60), ('s', 1)];
        for (unit, seconds) in units {
            let Some(count) = text.strip_suffix(unit) else {
                continue;
            };
            let digits = !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit());
            let count: Option<u64> = digits.then(|| count.parse().ok()).flatten();
            let seconds = count.and_then(|count| count.checked_mul(seconds));
            return seconds.map(Self::After).ok_or(NotAnExpiry);
        }
        let at = OffsetDateTime::parse(text, &Rfc3339).ok().or_else(|| {
            let format = time::macros::format_description!("[year]-[month]-[day]");
            let date = Date::parse(text, format).ok()?;
            Some(PrimitiveDateTime::new(date, Time::MIDNIGHT).assume_utc())
        });
        let at = at.ok_or(NotAnExpiry)?.unix_timestamp();
        u64::try_from(at).map(Self::At).map_err(|_| NotAnExpiry)
    }
}

impl Expiry {
    fn at(self, now: u64) -> u64 {
        match self {
            Self::After(seconds) => now.saturating_add(seconds),
            Self::At(at) => at,
        }
    }

    fn lasts(self, now: u64) -> u64 {
        self.at(now).saturating_sub(now)
    }
}

fn account_operation(text: &str) -> Result<Operation, String> {
    operation_among(text, &account_operations())
}

fn client_operation(text: &str) -> Result<Operation, String> {
    operation_among(text, &client_operations())
}

fn operation_among(text: &str, known: &BTreeSet<Operation>) -> Result<Operation, String> {
    (parse_operation(text).filter(|operation| known.contains(operation)))
        .ok_or_else(|| format!("expected one of: {}", listed(known)))
}

// -----------------------------------------------------------------------------
// Run

/// Runs a command, and prints its answer on the standard output: text, or JSON with `json`.
pub fn run(IssuerArgs { state, cmd }: IssuerArgs, json: bool) -> Result<(), Error> {
    let mut terminal = Terminal {
        json,
        clock,
        input: &mut io::stdin().lock(),
        output: &mut io::stdout(),
        error: &mut io::stderr(),
    };
    let answer = terminal.execute(&state, cmd, clock()?)?;
    print(&answer, json)
}

fn print(answer: &Answer, json: bool) -> Result<(), Error> {
    let text = if json {
        json_text(&answer.json)
    } else {
        answer.text.to_owned()
    };
    let mut output = io::stdout().lock();
    writeln!(output, "{}", text.trim_end())
        .and_then(|()| output.flush())
        .map_err(Error::Print)
}

fn clock() -> Result<u64, Error> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    Ok(now.map_err(|_| Error::Clock)?.as_secs())
}

/// Where a command reads and writes.
struct Terminal<'a> {
    json: bool,
    /// Somebody can take an hour to answer.
    clock: fn() -> Result<u64, Error>,
    input: &'a mut dyn BufRead,
    output: &'a mut dyn Write,
    error: &'a mut dyn Write,
}

/// What a command has to say, for a program and for somebody.
struct Answer {
    json: Value,
    text: String,
}

impl Terminal<'_> {
    /// What somebody has to read before the command does anything. It leaves the standard output to
    /// the JSON.
    fn announce(&mut self, text: &str) -> Result<(), Error> {
        let output = if self.json {
            &mut *self.error
        } else {
            &mut *self.output
        };
        writeln!(output, "{}", text.trim_end())
            .and_then(|()| output.flush())
            .map_err(Error::Print)
    }

    /// Waits for a yes, and gives the time of the answer.
    fn confirm(&mut self, yes: bool, question: &str) -> Result<u64, Error> {
        if yes {
            return (self.clock)();
        }
        write!(self.error, "{question} [yes/no] ")
            .and_then(|()| self.error.flush())
            .map_err(Error::Print)?;
        let mut answer = String::new();
        self.input.read_line(&mut answer).map_err(Error::Read)?;
        if matches!(answer.trim(), "y" | "yes") {
            (self.clock)()
        } else {
            Err(Error::NotConfirmed)
        }
    }

    fn execute(&mut self, state: &Path, cmd: IssuerCmd, now: u64) -> Result<Answer, Error> {
        if let IssuerCmd::Init {
            lb_cluster,
            addresses,
        } = cmd
        {
            let issuer = Issuer::init(state, &lb_cluster, &addresses, now)?;
            return init_answer(&issuer, state, &addresses);
        }
        let issuer = Issuer::open(state)?;
        match cmd {
            IssuerCmd::Init { .. } => unreachable!("it has returned above"),
            IssuerCmd::Show => show(&issuer, now),
            IssuerCmd::ClientCertificate {
                client,
                request,
                out,
            } => client_certificate(&issuer, &client, &request, &out, now),
            IssuerCmd::ClientToken {
                client,
                members,
                allow,
                backend_clusters,
                expires,
                bearer,
                out,
            } => {
                let request = ClientRequest {
                    client,
                    members: members.into_iter().collect(),
                    operations: allow.into_iter().collect(),
                    only_backend_clusters: backend_clusters.into_iter().collect(),
                    bearer,
                    lasts: expires.map(|expires| expires.lasts(now)),
                };
                client_token(&issuer, &request, &out, now)
            }
            IssuerCmd::MemberCertificate {
                member,
                request,
                addresses,
                out,
            } => member_certificate(&issuer, &member, &request, &addresses, &out, now),
            IssuerCmd::Revoke {
                client,
                member,
                mandate,
                token_ref,
                token_file,
            } => {
                let token = token_file.map(|path| read_token(&path)).transpose()?;
                let client = client.map(|text| name_of("--client", &text)).transpose()?;
                let member = member.map(|text| name_of("--member", &text)).transpose()?;
                let certificate = certificate_note(&issuer, client.as_ref(), member.as_ref(), now)?;
                let target = (client.map(Target::Client))
                    .or(member.map(Target::Member))
                    .or(mandate.map(Target::Mandate))
                    .or(token_ref.map(Target::Reference))
                    .or(token.map(Target::Token));
                let target = target.expect("the command line asks for one of them");
                let revoked = issuer.revoke(&target, now)?;
                Ok(Answer {
                    json: json!({"revoked": tokens_json(&revoked)}),
                    text: if revoked.is_empty() {
                        format!(
                            "Nothing to revoke: each of these tokens is over or revoked already.\n\
                             {certificate}"
                        )
                    } else {
                        format!(
                            "Revoked:\n{}{CARRY_THE_LIST}\n{certificate}",
                            tokens_text(&revoked)
                        )
                    },
                })
            }
            IssuerCmd::RevocationList { out, last_known } => {
                issuer.refuse_inside(&out)?;
                let delivery = Delivery::replacing(&out)?;
                let mut older_copy = issuer::is_an_older_copy(&issuer.registry()?);
                let former = out.exists().then(|| out.to_owned());
                for path in last_known.into_iter().chain(former) {
                    older_copy = issuer.compare_list(&read_list(&path)?, now)?;
                }
                let given = issuer.sign_revocation_list(now)?;
                deliver(delivery, &list_text(&given.list), "Run this command again")?;
                if older_copy {
                    let warning = issuer::Error::Restored;
                    writeln!(self.error, "{warning}").map_err(Error::Print)?;
                }
                Ok(Answer {
                    json: json!({
                        "serial": given.serial,
                        "revoked": given.revoked,
                        "older_copy": older_copy,
                        "file": out,
                    }),
                    text: format!(
                        "Wrote the revocation list {} in {}: {} revoked.",
                        given.serial,
                        out.display(),
                        given.revoked
                    ),
                })
            }
            IssuerCmd::Restore {
                revocation_list,
                yes,
            } => self.restore(&issuer, &read_list(&revocation_list)?, yes, now),
            IssuerCmd::Account { cmd } => self.account(&issuer, cmd, now),
        }
    }

    fn restore(
        &mut self,
        issuer: &Issuer,
        list: &SignedList,
        yes: bool,
        now: u64,
    ) -> Result<Answer, Error> {
        let Restoration { open, known } = issuer.preview_restoration(list, now)?;
        let mut text = if open.is_empty() {
            "No account is open.\n".to_owned()
        } else {
            "These accounts stay open:\n".to_owned()
        };
        for after in &open {
            let note = if after.revoked {
                ": this list revokes its token, so it was renewed or closed after the copy. \
                 Close it, or renew it with its operations and its limit"
            } else if after.over {
                ": its token was over, so it could be renewed or closed after the copy. Close it, or \
                 renew it with its operations and its limit"
            } else {
                ""
            };
            text += &format!("  {}{note}\n", after.account);
        }
        text += "The journal knows nothing of what was signed after the copy: revoke a token of that \
                 time with `revoke --token-file`. An account that was opened since then is not in it, \
                 and its name is free.\n";
        if known {
            text += "The journal knows this list already. If an instance has a newer one, answer `no` \
                     and take that one: what was revoked since would work again.\n";
        }
        self.announce(&text)?;
        let now = self.confirm(yes, "Is this the newest list of all the instances?")?;
        let revoked = issuer.restore(list, now)?;
        let accounts = open
            .iter()
            .map(|after| json!({"account": after.account, "token_revoked": after.revoked, "token_over": after.over}));
        Ok(Answer {
            json: json!({"revoked": revoked, "open_accounts": accounts.collect::<Vec<_>>()}),
            text: format!(
                "The issuer signs again. It revokes the {revoked} tokens that this list names."
            ),
        })
    }

    fn account(&mut self, issuer: &Issuer, cmd: AccountCmd, now: u64) -> Result<Answer, Error> {
        match cmd {
            AccountCmd::Add {
                account,
                operations,
                backend_clusters,
                expires,
                out,
            } => {
                let asked = operations.asked();
                if asked.is_empty() {
                    return Err(Error::NoOperation);
                }
                let request = AccountRequest {
                    account,
                    asked,
                    only_backend_clusters: backend_clusters.into_iter().collect(),
                    expires_at: expires.at(now),
                };
                issuer.check_new_account(&request, now)?;
                issuer.refuse_inside(&out)?;
                let delivery = Delivery::new_file(&out)?;
                self.announce(&operations_text(&request)?)?;
                let given = issuer.open_account(&request, now)?;
                deliver(delivery, &given.token.to_base64(), RENEW)?;
                account_answer(issuer, &request.account, &out, now)
            }
            AccountCmd::List => {
                let registry = issuer.registry()?;
                let accounts = registry.accounts.iter();
                let (mut json, mut text) = (Vec::new(), String::new());
                for (name, account) in accounts {
                    let answer = describe(&registry, name, account, now);
                    json.push(answer.json);
                    text += &answer.text;
                }
                if json.is_empty() {
                    text = "No account.".to_owned();
                }
                Ok(Answer {
                    json: json!({"accounts": json}),
                    text,
                })
            }
            AccountCmd::Show { account: name } => {
                let registry = issuer.registry()?;
                let account = (registry.accounts.get(&name))
                    .ok_or_else(|| issuer::Error::UnknownAccount(name.to_owned()))?;
                Ok(describe(&registry, &name, account, now))
            }
            AccountCmd::Renew {
                account: name,
                operations,
                backend_clusters,
                all_backend_clusters,
                expires,
                keep_mandates,
                out,
                yes,
            } => {
                let registry = issuer.registry()?;
                let account = (registry.accounts.get(&name))
                    .ok_or_else(|| issuer::Error::UnknownAccount(name.to_owned()))?;
                let mut asked = operations.asked();
                if asked.is_empty() {
                    asked = account.asked.to_owned();
                }
                let mut only: BTreeSet<_> = backend_clusters.into_iter().collect();
                let says_all =
                    !operations.asked().is_empty() && (all_backend_clusters || !only.is_empty());
                if account.outdated && !says_all {
                    return Err(Error::Forgotten(name));
                }
                if only.is_empty() && !all_backend_clusters {
                    only = account.token.only_backend_clusters.to_owned();
                }
                let request = AccountRequest {
                    account: name,
                    asked,
                    only_backend_clusters: only,
                    expires_at: expires.at(now),
                };
                let renewal = issuer.preview_renewal(&request, keep_mandates, now)?;
                let mut text = operations_text(&request)?;
                text += &stops_text(&renewal.stops);
                text += &since_renewal(&registry, &request.account, account);
                self.announce(&text)?;
                issuer.refuse_inside(&out)?;
                let now = self.confirm(yes, "Renew this account?")?;
                let delivery = over_a_token(&out)?;
                let renewed = issuer.renew_account(&request, keep_mandates, Some(&renewal), now);
                let (given, _) = renewed?;
                deliver(delivery, &given.token.to_base64(), RENEW)?;
                account_answer(issuer, &request.account, &out, now)
            }
            AccountCmd::Close { account, yes } => {
                let stops = issuer.stopped_by_closure(&account, now)?;
                self.announce(&stops_text(&stops))?;
                let now = self.confirm(yes, "Close this account for good?")?;
                let stops = issuer.close_account(&account, now)?;
                Ok(Answer {
                    json: json!({
                        "account": account,
                        "sessions": stops.sessions.len(),
                        "mandates": mandates_json(&stops.mandates),
                    }),
                    text: format!("Closed the account `{account}`.\n{CARRY_THE_LIST}"),
                })
            }
        }
    }
}

const RENEW: &str = "Run `account renew` to sign another one";

const CARRY_THE_LIST: &str = "The instances still accept what is revoked until they get the next \
                              list: run `revocation-list`, then give it to each.";

// -----------------------------------------------------------------------------
// Answers

fn init_answer(issuer: &Issuer, state: &Path, addresses: &[Endpoint]) -> Result<Answer, Error> {
    let registry = issuer.registry()?;
    let identity = identity(issuer, &registry)?;
    let admin = issuer.admin_directory();
    Ok(Answer {
        json: json!({
            "state": state,
            "issuer": identity.json,
            "admin": {"directory": admin, "addresses": addresses_json(addresses)},
        }),
        text: format!(
            "Created the issuer of `{}` in {}.\n{}\
             The key and the certificate of the admin are in {}: move them to its account.\n{}\
             Make a copy of the two private keys and of `authority.pem` once, and of `journal.jsonl` \
             each day, where the admin cannot read them.",
            registry.lb_cluster,
            state.display(),
            identity.text,
            admin.display(),
            no_address(addresses, "the admin"),
        ),
    })
}

/// The fingerprints, to compare with what the other machines hold.
fn identity(issuer: &Issuer, registry: &Registry) -> Result<Answer, Error> {
    let (_, fingerprint, expires_at) = issuer.authority()?;
    let mut keys = Vec::new();
    let mut text = String::new();
    for (number, key) in &registry.root_keys {
        let digest = ca::fingerprint(&key.to_bytes());
        text += &format!("Root key {number}: {key}\n  {digest}\n");
        keys.push(json!({
            "number": number,
            "public_key": key.to_string(),
            "fingerprint": digest,
        }));
    }
    text += &format!(
        "Certification authority, until {}:\n  {fingerprint}\n",
        date(expires_at)
    );
    let authority = json!({"fingerprint": fingerprint, "expires_at": date(expires_at)});
    Ok(Answer {
        json: json!({
            "lb_cluster": registry.lb_cluster,
            "root_keys": keys,
            "authority": authority,
        }),
        text,
    })
}

fn show(issuer: &Issuer, now: u64) -> Result<Answer, Error> {
    let registry = issuer.registry()?;
    let identity = identity(issuer, &registry)?;
    let mut text = format!("Issuer of `{}`.\n{}", registry.lb_cluster, identity.text);
    let mut groups = [Vec::new(), Vec::new()];
    for (group, (what, all)) in (groups.iter_mut()).zip([
        ("Instance", &registry.members),
        ("Client", &registry.clients),
    ]) {
        for (name, known) in all {
            let end = (known.certificate.as_ref()).map(|certificate| certificate.expires_at);
            let live: Vec<Issued> = (known.tokens.iter())
                .filter(|token| registry.is_live(token, now))
                .cloned()
                .collect();
            let until = end.map_or_else(
                || "no certificate".to_owned(),
                |end| {
                    let verb = if end > now { "until" } else { "over since" };
                    format!("certificate {verb} {}", date(end))
                },
            );
            text += &format!("{what} {name}: {until}\n{}", tokens_text(&live));
            group.push(json!({
                "name": name,
                "certificate_expires_at": end.map(date),
                "tokens": tokens_json(&live),
            }));
        }
    }
    let [members, clients] = groups;
    let open = registry.accounts.values().filter(|account| account.open);
    let open = open.count();
    text += &format!("Open accounts: {open}\n");
    let serial = registry.last_serial();
    text += &match serial {
        Some(serial) => format!("Last revocation list: {serial}\n"),
        None => "No revocation list yet: the instances refuse everything without one.\n".to_owned(),
    };
    let older_copy = issuer::is_an_older_copy(&registry);
    if registry.older_copy {
        text += &format!("{}\n", issuer::Error::OlderCopy);
    } else if older_copy {
        text += &format!("{}\n", issuer::Error::Restored);
    }
    Ok(Answer {
        json: json!({
            "issuer": identity.json,
            "members": members,
            "clients": clients,
            "open_accounts": open,
            "last_serial": serial,
            "older_copy": older_copy,
        }),
        text,
    })
}

/// The name of a client or of an instance is not in the names of its files: `authority` would take
/// the place of another file.
const CERTIFICATE: &str = "certificate.pem";

fn client_certificate(
    issuer: &Issuer,
    client: &Name,
    request: &Path,
    out: &Path,
    now: u64,
) -> Result<Answer, Error> {
    let request = ca::Request::read(request).map_err(issuer::Error::from)?;
    issuer.refuse_inside(out)?;
    files::create_directory_for_others(out)?;
    let certificate_file = Delivery::replacing(&out.join(CERTIFICATE))?;
    let authority_file = Delivery::replacing(&out.join("authority.pem"))?;
    let (authority, _, _) = issuer.authority()?;
    let certificate = issuer.sign_client(client, &request, now)?;
    let again = "Run this command again";
    deliver_as_it_is(certificate_file, &certificate.pem, again)?;
    deliver_as_it_is(authority_file, &authority, again)?;
    let end = date(certificate.issued.expires_at);
    Ok(Answer {
        json: json!({
            "client": client,
            "directory": out,
            "certificate": certificate_json(&certificate),
        }),
        text: format!(
            "Wrote the certificate of the client `{client}` in {}, until {end}.\n  {}\n\
             It opens nothing by itself: sign a token with `client-token`.",
            out.display(),
            certificate.issued.fingerprint,
        ),
    })
}

fn client_token(
    issuer: &Issuer,
    request: &ClientRequest,
    out: &Path,
    now: u64,
) -> Result<Answer, Error> {
    issuer.refuse_inside(out)?;
    let delivery = over_a_token(out)?;
    let given = issuer.sign_client_token(request, now)?;
    deliver(delivery, &given.token.to_base64(), "Run this command again")?;
    let holder = if request.bearer {
        "Anyone who has it can show it, to read only".to_owned()
    } else {
        format!("Only the certificate of `{}` can show it", request.client)
    };
    Ok(Answer {
        json: json!({"token": token_json(&given.issued), "file": out}),
        text: format!(
            "Wrote the token of the client `{}` in {}.\n{}{holder}.",
            request.client,
            out.display(),
            tokens_text(std::slice::from_ref(&given.issued))
                + &of_no_use(
                    &given.issued.rights,
                    !given.issued.only_backend_clusters.is_empty()
                ),
        ),
    })
}

fn member_certificate(
    issuer: &Issuer,
    member: &Name,
    request: &Path,
    addresses: &[Endpoint],
    out: &Path,
    now: u64,
) -> Result<Answer, Error> {
    let request = ca::Request::read(request).map_err(issuer::Error::from)?;
    issuer.refuse_inside(out)?;
    files::create_directory_for_others(out)?;
    let in_directory = |name: &str| Delivery::replacing(&out.join(name));
    let certificate_file = in_directory(CERTIFICATE)?;
    let token_file = in_directory("token.biscuit")?;
    let authority_file = in_directory("authority.pem")?;
    let list = out.join("revocation-list");
    let list_file = Delivery::replacing(&list)?;
    if list.exists() {
        issuer.compare_list(&read_list(&list)?, now)?;
    }
    let keys = public_keys(&issuer.registry()?).into_iter();
    let keys = keys.map(|(name, key)| Ok((in_directory(&name)?, key)));
    let keys = keys.collect::<Result<Vec<_>, files::Error>>()?;
    let (authority, _, _) = issuer.authority()?;

    let identity = issuer.sign_member(member, &request, addresses, now)?;
    let list = issuer.sign_revocation_list(now)?;
    let again = "Run this command again";
    deliver_as_it_is(certificate_file, &identity.certificate.pem, again)?;
    deliver(token_file, &identity.given.token.to_base64(), again)?;
    deliver_as_it_is(authority_file, &authority, again)?;
    deliver(list_file, &list_text(&list.list), again)?;
    for (file, key) in keys {
        deliver_as_it_is(file, &key, again)?;
    }

    let not_signed = request.not_signed(addresses);
    let mut text = format!(
        "Wrote the certificate and the token of the instance `{member}` in {}.\n\
         Certificate until {}:\n  {}\n{}{}",
        out.display(),
        date(identity.certificate.issued.expires_at),
        identity.certificate.issued.fingerprint,
        tokens_text(std::slice::from_ref(&identity.given.issued)),
        no_address(addresses, "the instance"),
    );
    if !not_signed.is_empty() {
        text += &format!(
            "The request asked for names that the certificate does not have: {}. Give a DNS name or \
             an IP address with `--address` to have it.\n",
            not_signed.join(", ")
        );
    }
    Ok(Answer {
        json: json!({
            "member": member,
            "directory": out,
            "certificate": certificate_json(&identity.certificate),
            "token": token_json(&identity.given.issued),
            "revocation_list": list.serial,
            "not_signed": not_signed,
        }),
        text,
    })
}

fn no_address(addresses: &[Endpoint], whom: &str) -> String {
    if addresses.is_empty() {
        format!(
            "The certificate holds no address, so nobody can connect to {whom} with it: give one \
             with `--address`.\n"
        )
    } else {
        String::new()
    }
}

/// An account that was just opened or renewed, and the file of its token.
fn account_answer(issuer: &Issuer, name: &Name, out: &Path, now: u64) -> Result<Answer, Error> {
    let registry = issuer.registry()?;
    let account = (registry.accounts.get(name))
        .ok_or_else(|| issuer::Error::UnknownAccount(name.to_owned()))?;
    let described = describe(&registry, name, account, now);
    Ok(Answer {
        json: json!({"account": described.json, "file": out}),
        text: format!(
            "Wrote the token of `{name}` in {}, good until {}.\n\
             Whoever has it can sign in as `{name}` until then: keep it in a password manager, and \
             remove the file.",
            out.display(),
            date(account.token.expires_at),
        ),
    })
}

fn describe(registry: &Registry, name: &Name, account: &Account, now: u64) -> Answer {
    let state = if !account.open {
        "closed"
    } else if registry.revoked.contains_key(&account.token.id) {
        // Only after a restoration: the list of an instance knew it, and the journal did not.
        "revoked"
    } else if account.token.expires_at <= now {
        "over"
    } else {
        "open"
    };
    let operations = accounts::operations_of(&account.token);
    let (asked, added): (BTreeSet<_>, BTreeSet<_>) =
        (operations.into_iter()).partition(|operation| account.asked.contains(operation));
    let sessions = registry.sessions_of(name, now).len();
    let mandates: Vec<Mandate> = (registry.mandates_of(name, now).into_iter())
        .cloned()
        .collect();
    let only = &account.token.only_backend_clusters;
    let end = date(account.token.expires_at);
    let last = account.last_sign_in.map(date);
    Answer {
        json: json!({
            "account": name,
            "state": state,
            "expires_at": end,
            "token_ref": account.token.id.reference(),
            "last_sign_in": last,
            "operations": texts(&asked),
            "added_operations": texts(&added),
            "only_backend_clusters": limit_json(only),
            "sessions": sessions,
            "mandates": mandates_json(&mandates),
        }),
        text: format!(
            "{name}: {state}, token until {end}, last sign-in: {}\n  \
             Operations: {}\n  Added for the console: {}\n  Backend clusters: {}\n  \
             Sessions: {sessions}\n{}",
            last.as_deref().unwrap_or("never"),
            listed(&asked),
            listed(&added),
            limit_text(only),
            mandates_text("Mandate", &mandates),
        ),
    }
}

/// What an account is about to hold.
fn operations_text(request: &AccountRequest) -> Result<String, Error> {
    let held = accounts::operations(&request.asked).map_err(issuer::Error::from)?;
    let added: BTreeSet<_> = held.difference(&request.asked).copied().collect();
    Ok(format!(
        "The token of `{}`, until {}, holds these operations: {}\n\
         And these, which the console needs to go with them: {}\n\
         Its backend clusters: {}\n{}",
        request.account,
        date(request.expires_at),
        listed(&request.asked),
        listed(&added),
        limit_text(&request.only_backend_clusters),
        of_no_use(&held, !request.only_backend_clusters.is_empty()),
    ))
}

/// What a token holds for nothing, once it is kept to some backend clusters.
fn of_no_use(held: &BTreeSet<Operation>, is_kept: bool) -> String {
    let useless = held.iter().copied();
    let useless: BTreeSet<_> = useless
        .filter(|operation| !possible_within_backend_clusters(*operation))
        .collect();
    if !is_kept || useless.is_empty() {
        return String::new();
    }
    format!(
        "These operations are refused to it all the same, because they reach every backend cluster: \
         {}\n",
        listed(&useless)
    )
}

fn stops_text(stops: &Stops) -> String {
    format!(
        "This stops the current token and {} sessions.\n{}{}",
        stops.sessions.len(),
        mandates_text("It stops the mandate", &stops.mandates),
        mandates_text("It keeps the mandate", &stops.kept),
    )
}

/// What an account did with its current token. After a theft, it is what to read.
fn since_renewal(registry: &Registry, name: &Name, account: &Account) -> String {
    let granted: Vec<Mandate> = (registry.mandates.values())
        .filter(|mandate| mandate.account == *name && mandate.granted_at >= account.renewed_at)
        .cloned()
        .collect();
    // The last one can be from before the renewal.
    let last = (account.last_sign_in.filter(|_| account.sign_ins > 0))
        .map(|at| format!(", the last one: {}", date(at)));
    format!(
        "Since {}, it signed in {} times{}.\n{}",
        date(account.renewed_at),
        account.sign_ins,
        last.unwrap_or_default(),
        mandates_text("It granted the mandate", &granted),
    )
}

fn mandates_text(what: &str, mandates: &[Mandate]) -> String {
    let lines = mandates.iter().map(|mandate| {
        format!(
            "  {what} {} for {} on {}, until {}: {}{}\n",
            mandate.id,
            mandate.revision,
            Vec::from_iter(mandate.token.audiences.iter().cloned()).join(", "),
            date(mandate.token.expires_at),
            listed(&mandate.token.rights),
            kept_to(&mandate.token),
        )
    });
    lines.collect()
}

fn mandates_json(mandates: &[Mandate]) -> Value {
    let all = mandates.iter().map(|mandate| {
        json!({
            "mandate": mandate.id,
            "revision": mandate.revision,
            "digest": mandate.digest,
            "token": token_json(&mandate.token),
        })
    });
    all.collect()
}

fn tokens_text(tokens: &[Issued]) -> String {
    let lines = tokens.iter().map(|token| {
        format!(
            "  Token {} of {}, for {}, until {}: {}{}\n",
            token.id.reference(),
            token.subject,
            Vec::from_iter(token.audiences.iter().cloned()).join(", "),
            date(token.expires_at),
            listed(&token.rights),
            kept_to(token),
        )
    });
    lines.collect()
}

fn tokens_json(tokens: &[Issued]) -> Value {
    tokens.iter().map(token_json).collect()
}

/// What an answer says of a token: never its identifier, which the journal alone holds.
fn token_json(token: &Issued) -> Value {
    json!({
        "token_ref": token.id.reference(),
        "token_type": token.token_type,
        "subject": token.subject,
        "audiences": token.audiences,
        "operations": texts(&token.rights),
        "only_backend_clusters": limit_json(&token.only_backend_clusters),
        "expires_at": date(token.expires_at),
    })
}

fn certificate_json(certificate: &ca::Certificate) -> Value {
    json!({
        "serial": certificate.issued.serial,
        "fingerprint": certificate.issued.fingerprint,
        "addresses": certificate.issued.names,
        "expires_at": date(certificate.issued.expires_at),
    })
}

fn addresses_json(addresses: &[Endpoint]) -> Value {
    addresses.iter().map(Endpoint::to_string).collect()
}

fn texts(operations: &BTreeSet<Operation>) -> Vec<String> {
    operations.iter().map(operation_text).collect()
}

fn listed(operations: &BTreeSet<Operation>) -> String {
    if operations.is_empty() {
        "none".to_owned()
    } else {
        texts(operations).join(", ")
    }
}

fn kept_to(token: &Issued) -> String {
    let of_an_instance = token.token_type == "service";
    if of_an_instance {
        // It publishes, and reaches no backend cluster.
        return String::new();
    }
    format!(
        "; backend clusters: {}",
        limit_text(&token.only_backend_clusters)
    )
}

fn limit_text(only: &BTreeSet<BackendClusterId>) -> String {
    if only.is_empty() {
        return "no limit".to_owned();
    }
    quoted(only.iter().map(BackendClusterId::as_str))
}

/// Sōzu takes any character in the name of a cluster, and a terminal does not. A cluster can be called
/// `all`, so each name has its quotes, and one name cannot be taken for two.
fn quoted<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let escaped = |name: &str| name.escape_debug().to_string().replace('`', "\\`");
    let names = names.into_iter().map(|name| format!("`{}`", escaped(name)));
    let names = names.collect::<Vec<_>>();
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(", ")
    }
}

/// `null` for no limit, as the contract says it.
fn limit_json(only: &BTreeSet<BackendClusterId>) -> Value {
    if only.is_empty() {
        Value::Null
    } else {
        json!(only)
    }
}

/// The library leaves the control characters after U+007E as they are, and a terminal obeys them. They
/// can only be in a string, where JSON takes their number.
fn json_text(json: &Value) -> String {
    let mut text = String::new();
    for character in format!("{json:#}").chars() {
        if character.is_control() && character != '\n' {
            text += &format!("\\u{:04x}", u32::from(character));
        } else {
            text.push(character);
        }
    }
    text
}

/// A time that somebody and a program read.
fn date(seconds: u64) -> String {
    let date = i64::try_from(seconds).ok();
    date.and_then(|date| OffsetDateTime::from_unix_timestamp(date).ok())
        .and_then(|date| date.format(&Rfc3339).ok())
        .unwrap_or_else(|| format!("{seconds} seconds after 1970"))
}

fn name_of(option: &'static str, text: &str) -> Result<Name, Error> {
    text.parse().map_err(|error| Error::NotAName(option, error))
}

/// What `revoke` does not do: whoever has the key of a certificate keeps its identity.
fn certificate_note(
    issuer: &Issuer,
    client: Option<&Name>,
    member: Option<&Name>,
    now: u64,
) -> Result<String, Error> {
    let registry = issuer.registry()?;
    let known = (client.and_then(|name| registry.clients.get(name)))
        .or_else(|| member.and_then(|name| registry.members.get(name)));
    let certificate = known.and_then(|known| known.certificate.as_ref());
    let live = certificate.filter(|certificate| certificate.expires_at > now);
    Ok(live.map_or_else(String::new, |certificate| {
        format!(
            "Its certificate still is good until {}. If somebody stole its key, use another name: \
             they could show the next token of this one.",
            date(certificate.expires_at)
        )
    }))
}

// -----------------------------------------------------------------------------
// Files

/// The file of a token that is renewed. Nothing else there is replaced: it could be a key.
fn over_a_token(path: &Path) -> Result<Delivery, Error> {
    refuse_pasted(path)?;
    let delivery = Delivery::replacing(path)?;
    if path.exists() {
        let is_empty = || path.metadata().is_ok_and(|found| found.len() == 0);
        if !former_token(path).is_some_and(|token| issuer::is_a_token(&token)) && !is_empty() {
            return Err(Error::NotAFormerToken(path.to_owned()));
        }
    }
    Ok(delivery)
}

/// What is in the file that a token goes to, when it can be a token.
fn former_token(path: &Path) -> Option<Token> {
    let text = files::read_input(path).ok()?;
    let token = Token::from_base64(text.trim()).ok();
    token.filter(|token| !token.as_bytes().is_empty())
}

/// Writes a token or a list, which is one line.
fn deliver(delivery: Delivery, text: &str, hint: &'static str) -> Result<(), Error> {
    deliver_as_it_is(delivery, &format!("{text}\n"), hint)
}

fn deliver_as_it_is(delivery: Delivery, text: &str, hint: &'static str) -> Result<(), Error> {
    (delivery.deliver(text.as_bytes())).map_err(|error| Error::Lost(error, hint))
}

/// Whoever pastes a token in the place of a path does not get it back on the screen.
fn refuse_pasted(path: &Path) -> Result<(), Error> {
    // No path is so long without a `/` nor a dot.
    let pasted = |text: &str| text.len() > 128 && BASE64URL_NOPAD.decode(text.as_bytes()).is_ok();
    let text = path.to_str().map(|text| text.trim_end_matches('='));
    if text.is_some_and(pasted) {
        return Err(Error::NotAPath);
    }
    Ok(())
}

/// Reads a file that somebody gives by its path.
fn read_given(path: &Path) -> Result<String, Error> {
    refuse_pasted(path)?;
    Ok(files::read_input(path)?)
}

fn read_token(path: &Path) -> Result<Token, Error> {
    let text = read_given(path)?;
    Token::from_base64(text.trim()).map_err(|_| Error::NotAToken(path.to_owned()))
}

fn read_list(path: &Path) -> Result<SignedList, Error> {
    let text = read_given(path)?;
    let bytes = BASE64URL_NOPAD.decode(text.trim().as_bytes());
    let bytes = bytes.map_err(|_| Error::NotAList(path.to_owned()))?;
    Ok(SignedList::from(bytes))
}

fn list_text(list: &SignedList) -> String {
    BASE64URL_NOPAD.encode(list.as_bytes())
}
