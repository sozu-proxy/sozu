# sozu-connector-issuer

A command that signs the tokens and the certificates that the `http` and `admin` connectors of Sōzu
will accept, and that revokes the tokens. **Neither connector exists yet**, so nothing uses what it
signs, and no published package of Sōzu has the command.

The issuer holds the two private keys of a cluster of load balancers. Whoever reads them can do
anything to every Sōzu of this cluster, so run it on a machine, or at least under an account, that no
connector uses. It answers and ends: it listens to nothing, and connects to nothing.

```bash
cargo build -p sozu --release --locked --features connector-http
sozu connector issuer init --lb-cluster jardin --address admin.example.com
```

The features `connector-http` and `connector-admin` each add the command: an `http` connector can be
used without the admin. It will read the public key of the issuer, and never the private one.

The same commands are in a binary of their own, `sozu-connector-issuer`, without the rest of Sōzu:
`cargo build -p sozu-connector-issuer --release --locked`, then `sozu-connector-issuer …`.

## The commands

Each takes `--state`, the directory of the issuer (`/var/lib/sozu-issuer` by default), and `--json`
for an answer that a program reads. `--help` says the rest.

| `sozu connector issuer …` | What it does |
|---|---|
| `init --lb-cluster jardin --address admin.example.com` | creates the root key, the certification authority, and the certificate of the admin |
| `show` | shows the fingerprints to compare on the other machines, the instances and the clients |
| `member-certificate --member lb-03 --request lb-03.csr --address lb-03.example.com --out lb-03` | signs the certificate of an instance for 30 days, and its token for 24 hours. The same command renews them |
| `client-certificate --client ci --request ci.csr --out ci` | signs the certificate of a client for 30 days |
| `client-token --client ci --member lb-03 --allow config:read:backend --out ci.biscuit` | signs the token of a client for some instances, `--member` for each, for 24 hours at most. `--backend-cluster shop-web` keeps it to this cluster of Sōzu |
| `account add alice --role operator --expires 30d --out alice.biscuit` | opens the account of an operator, and signs its token, for 90 days at most |
| `account list`, `account show alice` | shows the accounts, their operations, their backend clusters, and what they granted |
| `account renew alice --out alice.biscuit` | signs another token, and stops the former one, its sessions and its mandates |
| `account close alice` | closes an account for good |
| `revoke --client ci` | revokes tokens: also `--member`, `--mandate`, `--token-ref` and `--token-file` |
| `revocation-list --out list` | signs the list of what is revoked |
| `restore --revocation-list list` | goes on with a journal that was restored from an older copy |

No answer holds a token: it goes to the file of `--out`, which only its owner can read. Do not type
one in the place of a name, because the error shows what was typed. No command writes in the
directory of the issuer what it makes for somebody else.

**The instances know what is revoked from the next list, and not before.** They refuse to write once
their list is 10 minutes old, and to read after 24 hours. The admin will carry a list each minute.
Until it exists, run `revocation-list` and give the file to each instance.

### Certificates

The machine makes its key and its request, and the key does not leave it:

```bash
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -keyout lb-03.key -subj /CN=lb-03 -out lb-03.csr
```

The issuer takes the public key from the request, and nothing else. The identity comes from the
command (`sozu://jardin/member/lb-03`, in the certificate), and so do the addresses: the answer names
those that the request asked for and that `--address` does not. It takes Ed25519, P-256 with SHA-256,
P-384 with SHA-384 and RSA keys.

The directory of `--out` gets `certificate.pem` and `authority.pem`. An instance gets `token.biscuit`,
`revocation-list` and the public root key too (`jardin-1.pub`). Another account must not be able to
write in this directory: it could put its own authority there.

**A certificate is not revoked.** It opens nothing without a token, and it is good for 30 days. When
somebody stole the key of `ci`, revoke its tokens, then give another name to the client: with the
stolen key, they could show the next token of `ci`.

### Accounts

An account is a name, a list of operations and an end. Its token is what an operator will paste in
the console, so whoever has the token is the operator until it ends: keep it in a password manager,
and remove the file.

`--backend-cluster shop-web` keeps the account to one backend cluster, the `cluster_id` of Sōzu, and
each more adds one. Every session and every mandate of the account is then kept to these. What reaches
all of them, as a listener or a certificate, is refused to such an account whatever its operations,
and the command says which ones before it signs. A renewal keeps the limit, unless it gives another
one or `--all-backend-clusters`. It is about the backend clusters and not about the host names: the
operator can still add a free route, and send it to `shop-web`.

`--role operator` gives all the ordinary operations. `--allow` gives them one by one, as
`config:apply:backend`, and an unknown one gets the list of those that exist. To enrol an instance,
to read the audit, and the privileged operations such as `lifecycle:manage:instance` are always asked
for by name. The command adds what the console needs to go with them, such as reading what the account
can change, and shows it before it signs.

`account renew` is for a token that ends, for other operations, and for a token that somebody stole. It
shows what the account did with the former one, then stops all that came from it. With
`--keep-mandates`, the mandates that the account could still grant go on: do not use it after a theft.
The name of a closed account is never given again, because the audits name it.

## To give less than one holds

The holder of a token needs neither the issuer nor a key to read it, or to make another that does
less. The features of the issuer add these commands too, and the standalone binary has them
(`sozu-connector-issuer token …`, which takes `--state` and does nothing with it):

| `sozu connector token …` | What it does |
|---|---|
| `attenuate --token-file ci.biscuit --allow config:read:backend --expires 10m --out script.biscuit` | makes a token that does less from the one of a client |
| `show --token-file script.biscuit --root-key lb-03/jardin-1.pub` | says what a token allows, to whom and until when, once its signature is checked |

`attenuate` keeps the new token to what it names: `--member`, `--allow`, `--backend-cluster`, each as
many times as needed, and `--expires`. It takes one of them at least, and what is not named stays as
it was. It refuses what the token does not hold, rather than write a token that opens nothing.

`--out` takes the place of a token that this command made for the same client, and not of one with
fewer reductions, which could be the first token. The command does not know the directory of the
issuer, so do not give it a file there.

- **The first token does not change**, and nobody gets back to it from the new one.
- **The same client shows it.** When the first token asks for the certificate of `ci`, the new one
  does too, so the script needs the certificate and its key. A `--bearer` token needs none: it lasts an
  hour at most, and only reads.
- **Each instance and each backend cluster can be named.** So a token for three instances gives one
  for each, and a script that goes wrong on one cannot reach the others.
- **They are revoked together.** The issuer does not know of the new token, and the audits give both
  the same reference: `revoke --token-file script.biscuit` stops the first one too. To let a script go
  wrong without this, give it a short life, or sign another token for it.
- **Three times at most**, and each time has a limit of size. All the operations of an instance fit in
  one, or about twenty backend clusters with names of 36 characters.
- **Simple names only.** The backend clusters that it takes have names made of words of letters, digits
  and `_ - . : @ /`, without two slashes in a row. Any other could pass for something else in the text
  of the token.
- **Only for a client.** The issuer signs no session from a reduced token, so the one of an account
  would open nothing: renew the account with fewer operations instead.

`show` reads the tokens of the issuer, unless the name of a backend cluster there has a quote, a
backslash or a control character. Without `--root-key`, whoever wrote the token could have written
anything, and the answer says that the signature is not checked. It never knows whether the token is
revoked. What it shows is the most that the token allows. When the token holds a restriction that
somebody wrote in another way, `show` says so, and that the token allows less. It says the same of any
restriction that comes after a name which is not a simple one.

## What it keeps

| In the directory of `--state` | |
|---|---|
| `root-1.key` | the private root key, which signs every token and every list (Ed25519) |
| `authority.key`, `authority.pem` | the key and the certificate of the authority, for ten years |
| `journal.jsonl` | one line for each transaction: what was signed, revoked and refused. Nothing is ever changed in it, and it holds no token |
| `journal.head` | the length and the digest of the journal, to find out that it is an older copy, or that something changed it. **Do not copy it** |
| `admin/` | the key and the certificate of the admin, and the public keys: move them to its account |

The issuer does not start when another account has a right on any of these files, or owns one. A line
is on the disk before the token that it names leaves the issuer. When a crash cuts the last line, its
transaction did not happen, and nobody got its answer. Any other damage stops the issuer, one digit
that changed too: put a copy back then, as below.

**Keep its clock right.** What is revoked stays revoked whatever the clock says, but the life of a
token comes from it: with a clock that is ahead, a token lasts longer than it should, and the issuer
counts fewer tokens than there are.

### To keep copies, and to restore one

Copy `root-1.key`, `authority.key` and `authority.pem` once, where the admin cannot read them: whoever
has them can sign anything. Copy `journal.jsonl` each day, and never `journal.head`.

A copy does not know what was revoked after it. Once the journal is not the one that the issuer wrote
last, the issuer signs nothing, not even a list: a new list would give back what the instances already
refuse. Put the copy back, take the newest list that an instance holds, and not the one of the admin,
which could give an old one. The issuer takes your word that it is the newest:

```bash
sozu connector issuer restore --revocation-list newest-list
```

It takes back what this list revokes, shows the accounts that are open, and asks. What it cannot know:

- a token that was signed after the copy and never revoked. Revoke it with `revoke --token-file`, or
  wait for its end;
- an account that was opened after the copy: its name is free again. One that was closed is open again,
  and the command names it because the list revokes its token: close it again;
- what an account held, when it was renewed after the copy. Give its operations and its limit when you
  renew it again: the command asks for them when the token that the copy knows is revoked or over;
- what the revisions of these days hold. The issuer could sign another content for one of them.

If you put back the whole directory, with `journal.head`, remove this file. Otherwise the issuer finds
out from a list only: when `revocation-list` or `member-certificate` reads in `--out`, or in
`--last-known`, one that the journal does not know. It then signs nothing but lists until `restore`,
and these lists name what it read, and nothing of what was revoked after it: run `restore` at once.

After an older restoration, a copy from before it can be longer than the journal. The issuer then says
that something changed it. If you have no other copy and trust this one, remove `journal.head`.

If no instance ever had a list, or if you lost the journal, create another issuer: the instances get
its public key with their next certificate.

## Limits

- **Sessions and mandates have no command.** The library signs them (`Issuer::open_session`,
  `Issuer::grant_mandate`), for the socket that the admin will use. A session lasts 15 minutes at
  most and a mandate seven days at most: no policy says it, so the issuer alone does. A mandate also
  fixes the content of its revision for good, so whoever can ask for one can take the numbers of the
  next revisions: the socket will have to number them itself.
- **A list names 4096 tokens.** So the issuer stops signing before it has more than that to revoke.
  An account has 64 sessions and 128 mandates at once, and each revision takes a mandate. Among the
  tokens of all types that are not over, the issuer signs no mandate after 2048, no session after
  3072, and nothing after 3840. A token that a restoration took from a list counts for 90 days,
  because the list does not say when it ends: after a list of more than 3072 that the copy does not
  know, nobody signs in for that long.
- **A token has a size**, and a session names every instance. There is room for 45 instances with
  names of 63 characters, and for 140 with names such as `lb-003`. The command refuses the one after
  which an operator could not sign in. An instance counts until its certificate is over, and no
  command removes it before.
- **One root key.** There is no command to pass to a second one yet, nor to renew the authority or
  the certificate of the admin, which lasts 30 days.
- **One cluster of load balancers.** The services take an account that names several, and the issuer
  signs for its own alone.
- **The whole journal is read at each command**: 0.4 s with 10,000 sessions, 4 s with 100,000. No
  command makes it shorter.
- It runs on Unix.
