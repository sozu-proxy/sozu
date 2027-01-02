# sozu-connector-contract

What the `http` and `admin` connectors of Sōzu have to decide alike. The first will serve the
protected HTTP API of one Sōzu. The second will hold the desired state of a cluster of load
balancers, and bring each of them to it. Neither exists yet: only `sozu-connector-issuer`, which
signs their tokens, depends on this crate.

| Where | What |
|---|---|
| [`src/actions.rs`](src/actions.rs) | the closed lists: services, actions, types of resources, what each route asks for, and what the account of an operator can hold |
| [`src/biscuit.rs`](src/biscuit.rs) | what a service does with a [Biscuit](https://www.biscuitsec.org) that it receives, and the blocks that a holder adds before it passes one on |
| [`src/types.rs`](src/types.rs) | the JSON of the API of the `http` connector |
| [`src/canonical.rs`](src/canonical.rs) | the one way to write a value, its digest, and the identifiers made from it |
| [`src/identity.rs`](src/identity.rs) | the names, and what a certificate of the internal authority says of the one that shows it |
| [`policies/`](policies) | the checks and the policies, in Datalog: one file for every service, one for each, one for the revocation list |
| [`src/reduction.rs`](src/reduction.rs) | what the holder of a client token keeps it to before giving it to somebody else, and what a token says of itself |
| [`attenuations/`](attenuations) | the blocks that a holder adds: those that keep a token to one request, and the one that keeps it to less |
| [`openapi/`](openapi) | the two APIs |

It is Apache-2.0, as the other connectors, and links nothing of Sōzu.

## What it does not do

- **No I/O, no clock, no random number.** The caller gives the time, the keys, the last revocation
  list and what it knows of the request. `tests/sans_io.rs` reads the sources and the list of
  dependencies. One exception is not ours: `biscuit-auth` reads the monotonic clock while it
  evaluates, for a limit of 500 ms that only stops an evaluation that escapes the count of steps.
- **No memory.** The connector keeps the last revocation list, and its serial, across restarts. The
  issuer keeps the digest that it signed for each revision.
- **No log.** A refusal is a list of codes, and a verified token says what an audit needs. Neither
  shows a part of the token. `Debug` hides the types that carry one, or the value of a header.
- **Not every rule of the schemas.** `src/types.rs` says which ones are left to the connector.
- **No comparison of two states.** What to put in a resource before its digest is taken (default
  values, lists without an order) belongs to the reconciliation, which does not exist yet.
- **No type for the API of the admin yet.** `openapi/admin.yaml` is here for the rights that its
  routes ask for, which are those of the policy.

## To verify a token

In two steps: a caller whose token is worth nothing gets its 401 before the connector reads the body,
on which the decision depends.

```rust
use sozu_connector_contract::{
    actions::Service,
    biscuit::{self, Policy, Request, Token, Trust},
};

/// `policy` is made once, by `Policy::of(Service::Http)`.
fn decide(
    bearer: &str,
    trust: &Trust,
    policy: &Policy,
    read_body: impl FnOnce() -> Request,
) -> Result<(), u16> {
    let token = Token::from_base64(bearer).map_err(|_| 401_u16)?;
    let verified = biscuit::verify(&token, trust);
    let verified = verified.map_err(|refusal| refusal.status(Service::Http))?;
    let decided = verified.authorize(trust, policy, &read_body());
    // For the audit, whatever the decision: who, with which kind of token, and why.
    let _ = (verified.identity(), &decided);
    decided.map(|_| ()).map_err(|refusal| refusal.status(Service::Http))
}
```

A route can ask several questions of one token: `HTTP_ROUTES` says which, and the connector calls
`authorize` once for each.

## The account of an operator

An operator has a token of type `account`, which says who they are, until when (90 days at most), and
which operations they may do. An operation is an action on a type of resource of the `http`
connector; `with_the_console` adds those that the console needs to carry it out.

The operator pastes this token in the sign-in page. The admin shows it to the issuer, which takes it
for one thing, `account:prove`, and signs a session of a quarter of an hour. The session holds no
other operation, and ends with the account at the latest. An instance never sees an account token,
and refuses one.

The session says when the account token was last shown. An operator who takes a privileged action,
enrols or removes an instance, or grants a mandate of more than 24 hours, showed it less than five
minutes before.
The instance checks it again before a privileged action, in case the admin forgot.

Connectors only have the public key: it verifies, and signs nothing.

## To keep a token to some backend clusters

A right is about a type of resource. An optional fact keeps the token to some backend clusters, the
clusters of Sōzu. There is one for each, and none means no limit:

```text
only_backend_cluster("shop-web");
only_backend_cluster("shop-api");
```

Every type of token takes it, an account, a client or a mandate. Such a token then acts on the
frontends, the backends and the settings of these backend clusters, within its rights.

- **It names them.** Each backend cluster that a request names has to be one of them, the one that a
  frontend leaves as well as the one that it joins. A request that names none is refused, unless it
  is on a closed list, `without_backend_cluster` in the policies: to read the instance, the listeners
  and the limits, to follow its own operations, and what the console needs.
- **What is shared is closed to it**, whatever its rights: to write a listener or a limit, the
  certificates, the events, the whole state, to stop or to enrol an instance, the audit.
  `possible_within_backend_clusters` says it for an operation, before somebody signs an account.
- **What it makes is no wider.** The issuer names, in `Request::backend_clusters`, those of the
  session or of the mandate that it is about to sign, and gets a refusal if it names none. It writes
  them in the token too, as it does when it renews a session: no policy looks at what it signs.
- **A mistake is refused.** A limit that is not one identifier makes the token `malformed`, and so
  does a fact with a name that this version does not know.
- **It is about backend clusters, not about host names.** A client kept to `shop-web` can add a
  frontend for any route that is still free, and send it to `shop-web`. That is a new host name, and
  also a path, a method or a header of a host that another team already uses, as `/login` of
  `pay.example.com`.
- **The revision is common.** An operator kept to `shop-web` who publishes a revision does not change
  the other backend clusters. But the mandate of the previous revision ends with it: what drifts in
  the others is shown, and not corrected, until somebody grants a mandate for the new one.
- **A token has a size.** The session of an operator with every right holds 70 identifiers of 36
  characters on 3 instances, and 40 on 64 instances. With 24 characters, that is 95 and 55.

A service that shows a collection reads `Verified::only_backend_clusters`, asks for the right on
these, and answers with what belongs to them. The admin does. An instance does not: such a token
names a backend cluster in every request there, and the whole collections refuse it.

## To give less than one holds

A client that starts a script gives it a token that does less than its own. It needs neither the
issuer nor a key: `reduction::reduce` adds a block to the token, and nobody can take the block away.
It keeps the token to any of four things, and says nothing of the others:

```text
check if service_audience($service), {"http:lb-03"}.contains($service);
check if right_due($right), {"config:apply:backend"}.contains($right);
check if backend_cluster($cluster), {"shop-web"}.contains($cluster) or …;
check if time($time), $time < 2027-01-01T13:00:00Z;
```

- **It works for several requests**, where the blocks of a delegation are made for one.
- **It gives nothing.** What it names and the token does not hold stays refused.
- **The operations go by pairs.** `right_due` is the action and the type together, so a token kept to
  `config:read:listener` and `config:apply:backend` does not read a backend. Each service gives this
  fact beside `operation` and `affects`.
- **Its backend clusters follow the rule of the issuer**, above. `Verified::only_backend_clusters`
  counts them, so a collection of the admin shows what is left. A block that `claims` does not read, below, keeps
  its effect and that function does not see it: the whole collection is then refused.
- **It does not revoke.** To revoke the token revokes all that was made from it. To revoke one
  reduction only, the issuer would have to know of it.
- **Three times at most**, and one block holds 1024 bytes: the 27 operations of an instance alone, or
  about twenty of them with one instance, one backend cluster and an end.
- **Its names are simple.** They are made of words of letters, digits and `_ - . : @ /`, without two
  slashes in a row. `reduce` refuses any other.
- **For a client token only.** No token is signed from a reduced one, so that of an account would open
  nothing. The admin keeps a session and a mandate to one request.

`reduction::claims` reads a token for its holder, without a key: nobody knows whether it is true. What
it says of a block that was added is the most that the block allows. The library prints the strings, the
facts and the variables of a token under the names that the holder chose, as they are, and a name can
hold the end of a statement and a comment. So `claims` reads a block when every name of the token up to
there is a simple one, and when `reduce` makes a block that prints the same from what was read. It says
`None` for any other, rather than guess what it takes away. The library does not print the head of a
check, so a block made by hand can refuse more than it says, and never less.

## To name several clusters of load balancers

Every token names the cluster of load balancers that it is good for. An account or a client token can
name several, with one fact for each, and the services that it reaches in them:

```text
lb_cluster("jardin");
lb_cluster("verger");
audience("http:lb-03");
```

- **Each name holds in each cluster.** This token reaches `lb-03` of `jardin` and `lb-03` of `verger`.
  To give other instances, operations or backend clusters in each, sign two tokens.
- **They have the same issuer.** A service takes all that is signed with a key that it knows: every
  type of token, and the revocation list. So do not give `verger` the key of an issuer that should not
  rule it.
- **It is revoked in each.** A revocation list is for one cluster of load balancers, so the issuer
  writes the token in the list of both.
- **An account opens one session in each.** It names the issuer and the admin of both, as `audience`
  and as `holder`. A session and a mandate are for one admin, so they name one cluster. Whoever takes
  over one of these admins can sign in to the other with the token that an operator pastes in it. Two
  accounts keep them apart.

## To change it

The same lists are in the policies, in the OpenAPI documents and in the code. The tests compare
them, so a change goes in the three at once. A change of a policy also needs a case in
[`tests/fixtures/cases.json`](tests/fixtures/cases.json) that fails without it.

```sh
cargo test -p sozu-connector-contract
```

| Test | What it holds |
|---|---|
| `cases` | each request of `cases.json` gets its decision, with its exact codes. Each statement of the policies is removed, then each branch and each term: a case has to turn red every time. Each thing that an attenuation or a reduction says refuses a request that differs by it only. What `claims` reads is what `reduce` wrote, and no other block passes for one. The limits are those of the contract |
| `official_samples` | the 41 samples that every implementation of Biscuit shares |
| `routes` | the actions, the routes and the statuses of refusals are those of the OpenAPI documents, and the verbs those of `command.proto` |
| `types` | a type takes what its schema takes, and refuses what it refuses |
| `canonical` | the vectors of RFC 8785 and those of the contract |
| `sans_io` | the sources read nothing of the world |

The official samples come from `samples/` of `biscuit-auth` 7.1.0 (Apache-2.0). Take them again when
the library moves.
