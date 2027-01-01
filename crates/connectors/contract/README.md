# sozu-connector-contract

What the `http` and `admin` connectors of Sōzu have to decide alike. The first will serve the
protected HTTP API of one Sōzu. The second will hold the desired state of a cluster of load
balancers, and bring each of them to it. Neither exists yet, and no crate depends on this one.

| Where | What |
|---|---|
| [`src/actions.rs`](src/actions.rs) | the closed lists: services, actions, types of resources, what each route asks for, and what the account of an operator can hold |
| [`src/biscuit.rs`](src/biscuit.rs) | what a service does with a [Biscuit](https://www.biscuitsec.org) that it receives, and the blocks that a holder adds before it passes one on |
| [`src/types.rs`](src/types.rs) | the JSON of the API of the `http` connector |
| [`src/canonical.rs`](src/canonical.rs) | the one way to write a value, its digest, and the identifiers made from it |
| [`policies/`](policies) | the checks and the policies, in Datalog: one file for every service, one for each, one for the revocation list |
| [`attenuations/`](attenuations) | the blocks that keep a token to one request |
| [`openapi/`](openapi) | the two APIs |

It is Apache-2.0, as the other connectors, and links nothing of Sōzu.

## What it does not do

- **No I/O, no clock, no random number.** The caller gives the time, the keys, the last revocation
  list and what it knows of the request. `tests/sans_io.rs` reads the sources and the list of
  dependencies. One exception is not ours: `biscuit-auth` reads the monotonic clock while it
  evaluates, for a limit of 50 ms that only stops an evaluation that escapes the count of steps.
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

## To change it

The same lists are in the policies, in the OpenAPI documents and in the code. The tests compare
them, so a change goes in the three at once. A change of a policy also needs a case in
[`tests/fixtures/cases.json`](tests/fixtures/cases.json) that fails without it.

```sh
cargo test -p sozu-connector-contract
```

| Test | What it holds |
|---|---|
| `cases` | each request of `cases.json` gets its decision, with its exact codes. Each statement of the policies is removed, then each branch and each term: a case has to turn red every time. Each thing that an attenuation says refuses a request that differs by it only. The limits are those of the contract |
| `official_samples` | the 41 samples that every implementation of Biscuit shares |
| `routes` | the actions, the routes and the statuses of refusals are those of the OpenAPI documents, and the verbs those of `command.proto` |
| `types` | a type takes what its schema takes, and refuses what it refuses |
| `canonical` | the vectors of RFC 8785 and those of the contract |
| `sans_io` | the sources read nothing of the world |

The official samples come from `samples/` of `biscuit-auth` 7.1.0 (Apache-2.0). Take them again when
the library moves.
