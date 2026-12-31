# The garden of Sōzu

The site of Sōzu: a garden to walk in, where each of the thirteen places shows a part of what Sōzu does. It is in
French and in English, and works on a phone first.

It is made of plain files, without a build step: Clever Cloud serves this folder as it is, with the cache of
`sws.toml`. `beta.sozu.io` follows `main`. A part of Sōzu runs in the page, compiled to WebAssembly: the module is
committed too (*The Sōzu of the page*).

The page asks search engines to stay out (`robots`, in `index.html`): that line goes only when the site moves to
`sozu.io`. The legal notice it links to is a page of the present `sozu.io`, so it has to be written here before that.

## Try it

```bash
python3 -m http.server 8123 --directory www   # then open http://localhost:8123
```

| In the address | Effect |
|---|---|
| `#gate`, `#rules`, … | start in that place (`id` in `js/places/land.js`) |
| `?lang=en`, `?lang=fr` | force the language |
| `?flat` | the page of text, also that of a browser that cannot show the garden |
| `?q=0` to `?q=3` | keep one quality of picture, from the lightest to the finest |
| `?mesure` | frames per second, draw calls, triangles and quality |

A phone in the middle of the range should stay under 200 draw calls and 600,000 triangles in a place. The hill, which
shows them all, takes 215.

## What is where

| Path | Content |
|---|---|
| `js/main.js` | the start, the loop, the walk by hand and the map |
| `js/kit.js` | the garden: materials, lines, stones, water, lanterns, and the drop |
| `js/view.js`, `js/walk.js` | the camera and its quality, the visitor on the paths |
| `js/ui.js`, `js/text.js` | the panel, the dialogs, and every sentence in both languages |
| `js/flat.js` | the garden as a page of text, for a screen reader or a browser without WebGL |
| `js/places/` | the land and its thirteen places, then one file for each place; `guests.js` holds the connections that two of them show |
| `js/sozu.js`, `wasm/` | the Sōzu of the page: what calls it, and what it is made of |
| `js/router.js`, `js/crowd.js`, `js/route.js`, `js/backends.js`, `js/journal.js` | what the visitor plays with, in JavaScript: the router, the admission, what a route does, what happens to a backend that fails, the line of the access log |
| `js/recipe.js` | the features of the `sozu` binary, and the command that builds a choice of them |
| `js/features.js` | how a line of the inventory is written, and the search |
| `js/type.js` | text on a canvas, in letters of one width |
| `data/inventory.json` | every feature, one per line: place `p`, name `n`, sentence `w`, key or command `k`, state `st` |
| `data/top.json` | the seven panes of `sozu top`, recorded |
| `lib/`, `fonts/` | three.js r170, the module of `wasm/` and the fonts, with their licences |

`st` is empty for what a default build does, `config` when it has to be configured, `cargo` for a build option, `dev`
for what is on `main` and in no release yet, and `coming` for what is not done, with the address of its issue in `u`.
When a release ships, its `dev` lines change.

## The Sōzu of the page

`wasm/` is a crate outside the workspace. It compiles `crates/kawa`, and three parts of `sozu-proto` as they are:
`load_balancing.rs`, `protocol/mux/h2_scheduler.rs` and `protocol/udp/`. The river reads messages with it, the clearing
chooses its lanterns with it, the pond opens and closes its flows with it, and the moon basin runs a storm over the
first two, drawn by `moonpool-walk`. After a change of these files or of the crate:

```bash
rustup target add wasm32-wasip1
python3 www/wasm/build.py        # writes lib/garden.wasm and lib/garden.LICENSE.txt
```

CI builds it at each change of Sōzu and runs the tests on the new module as well as on the one that is committed. It
does not compare their bytes, which depend on the machine.

`data/top.json` holds a few seconds of a real `sozu top`, in a terminal of 50 columns by 20 rows (170 columns for the
events, cut at 50), over a Sōzu with three clusters and a backend that goes down and comes back. `inks` are the colours
of the garden for those of the terminal, `rows` holds `[ink, text]` pieces, and `screens` the rows of each picture, one
every half second. The bottom of the H2 pane is left out. Record it again when the panes change.

## Tests

```bash
node --test www/test/*.test.mjs                     # the site: seconds, run by CI on every change
cargo test -p sozu-lib --test www_router_cases      # the router of the site against that of Sōzu
```

`test/router-cases.txt` holds requests and the answer of the real router to each. The Rust test fails when Sōzu no
longer gives these answers; `SOZU_WWW_WRITE_CASES=1` before the command writes them again, and the JavaScript test then
says whether `js/router.js` has to follow. The other tests check that both languages hold the same texts, and that each
key and command of the inventory still exists in the code. That of `recipe.js` compares its
features with `crates/bin/Cargo.toml`. Those of `route.js`, `backends.js` and `journal.js` hold answers, headers and
log lines that a real Sōzu gave.

A change confined to `www/` runs only this in CI, the merge queue included (`doc/testing.md`, *What CI runs, and
when*). `router-cases.txt` is the exception, since a Rust test reads it.

Format with Prettier, from this folder: `prettier --write .`

## What is told rather than run

The other places play what Sōzu does, from what the code says and from what a real Sōzu answered: the orders and the
workers of the great stone, the batches, certificates and events of the quay, the upgrade and the configuration of the
workshop. Waits are shortened there, and the panel gives the real ones. When one of these changes in Sōzu, its place
changes by hand.

## Writing here

- Colours come from `C` in `js/kit.js`. Vermilion is for configuration orders only. What is not delivered is dashed.
- A refused request pales and goes out with its code. Nothing turns red.
- A sentence says what the code does, checked in the code. Example addresses are those of RFC 5737 and `example.com`.
- Nothing draws from `Math.random` but the sound: the garden is the same for everyone.
