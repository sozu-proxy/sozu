#!/usr/bin/env python3
# Compare Sōzu with the state it had before two long works started: driving
# every crate under deterministic simulation, and moving into `kawa` the HTTP
# code that `sozu-lib` grew beside it. Both move a lot of code around, and
# neither may lose a feature on the way.
#
# The state compared against is the INITIAL one, `ci/parity/baseline.txt`,
# recorded once on `main` and frozen since. It is never the previous step: a
# loss small enough to pass unnoticed in one pull request would become the
# reference of the next one.
#
# THREE THINGS ARE COMPARED
#   1. Every test that ran and passed on a pull request then must still run and
#      pass, in the same CI jobs. A test that disappears, fails, or becomes
#      `#[ignore]` fails the check. (`tests`, reads the logs of the CI jobs.)
#   2. Every verdict the tests state must still be stated: an `assert*!`, a
#      `panic!`, a `State::Fail` branch, an `expect_err`, a `should_panic`, a
#      snapshot. A test kept by name but emptied, or whose expected value
#      changed, fails the check. (`source`, reads the tree and `git`.)
#   3. Every feature an operator can name must still exist: a `command.proto`
#      field, a configuration key, a CLI argument, a metric, a `DEFAULT_*`
#      value, a Cargo feature, a fuzz target. This one needs no test, so it is
#      what notices the loss of a feature nobody tested. (`source`.)
#
# `ci/parity/behaviours/*.toml` says what those tests prove, one observable
# behaviour per entry, and `doc/parity-matrix.md` is generated from it. Every
# baseline test belongs to at least one behaviour, so the matrix has no blind
# spot the test list would hide.
#
# THE SECOND RUNTIME
#   Sōzu runs on mio, and in tests on Moonpool too. A family says of each of its
#   behaviours, or of none, whether it holds on both, by one of:
#
#     runtimes = ["tunnel"]          # these conversations show it: each is played
#                                    # on both, and has to go the same way
#     simulations = ["a_walk"]       # these simulations show it, with the main
#                                    # process and its workers on Moonpool
#     core = true                    # the runtime has no part in it: once the
#                                    # bytes are there, the same code decides
#     one_runtime = "why"            # Moonpool cannot play it, or not yet
#
#   The conversations are in `crates/testing/differential/tests/conversations/`.
#   A name that is not there is an error, and so is a conversation that no
#   behaviour names: deleting one, or the answer that names it, does not pass.
#   The simulations are the files of `crates/testing/sim/tests/`.
#
# DECLARING A CHANGE
#   A change that is meant is written down in one file per pull request,
#   `ci/parity/declared/<anything>.toml` (one file each, so that two pull
#   requests never conflict there):
#
#     [[moved]]                      # renamed, moved to another module or crate,
#     from = "sozu_lib::a::tests::*" # or run by other CI jobs. A trailing `*`
#     to = "kawa::h2::a::tests::*"   # maps a whole module.
#     jobs = ["CI/In-tree crates (client, connectors, poule, kawa)"]
#     reason = "why"                 # `jobs` only when they change
#
#     [[removed]]                    # the behaviour itself is gone
#     test = "kawa::storage::vecdeque::custom_vecdeque"
#     reason = "why"
#     agreed = "who accepted the loss, and where"
#
#     [[deleted]]                    # a whole file is gone, and what it stated
#     file = "crates/kawa/src/storage/vecdeque.rs"   # with it. Its tests need a
#     reason = "why"                 # `removed` of their own.
#     agreed = "who accepted the loss, and where"
#
#     [[renamed]]                    # a call the assertions make changed name;
#     from = "parse_header("         # replaced in the initial verdicts before
#     to = "FrameHeader::parse("     # they are compared
#     reason = "why"
#
#     [[verdict]]                    # an assertion states something else, or
#     was = "0123456789"             # is gone: the check prints this block
#     text = "assert_eq!(a, 1)"
#     now = "assert_eq!(a, 2)"
#     count = 2                      # when the function stated it several times
#     reason = "why"
#     agreed = "who accepted it, and where"
#
#     [[surface]]                    # a configuration key, a metric…
#     was = "metric http.old"
#     now = "metric http.new"
#     reason = "why"
#     agreed = "who accepted it, and where"
#
#   `agreed` is mandatory where something a user or a test relied on changes. It
#   is not checked against anything: it makes the author ask first, and it is
#   what the job summary puts in front of the reviewer. A declaration that
#   matches nothing is an error, so the directory cannot collect dead entries.
#
# WHY THE TEST LIST COMES FROM THE CI LOGS
#   `cargo test -- --list` names the tests of one build. CI runs six feature
#   sets, four binaries started by path under `unshare`, `#[ignore]` tests in
#   steps of their own, and eight services with a container each; replaying that
#   to list it would mean compiling all of it twice, and a list says nothing
#   about what passed. The logs already hold every name with its result, and no
#   existing step has to change. Two properties make them safe to read:
#     * libtest ends each run with its own totals. A run whose names do not add
#       up to them is reported, never silently shortened.
#     * cargo announces a binary on stderr and libtest reports on stdout, and
#       the two pipes reach the log in no guaranteed order. The Nth announcement
#       of a step is therefore paired with its Nth run, not with the lines that
#       happen to follow it.
#
# WHAT THIS DOES NOT CATCH
#   - A test weakened outside its verdicts: fewer iterations, a shorter payload,
#     a timeout raised, an expected value held in a `const` that changes.
#   - A test that one job runs several times, with several feature sets or in
#     both halves of `sozu` (its library and its binary): it counts once a job.
#   - An assertion that leaves a test while another function of that name, in a
#     changed file, starts to state the same text.
#   - `.unwrap()` and `.expect("…")` as verdicts. There are thousands and most
#     are plumbing; only `expect_err` and `unwrap_err` are followed.
#   - A default held in a `static`, or in a constant that a `DEFAULT_*` value
#     names and that is not a `DEFAULT_*` itself: the value is read as written.
#   - Which constants a list in `metrics/names.rs` holds. Each is followed by
#     itself, and a unit test compares `FLOOD_VIOLATION_KEYS` with the emitted keys.
#   - A `debug_assert*!`. It belongs to the code under test, which these works
#     are meant to change.
#   - The message of an assertion, and the module path of a name inside it.
#     Both change with a move and neither is the verdict.
#   - Behaviour that no test, no name above and no line of the matrix describes.
#     The `gap` entries of the matrix list the ones known.
#
# USAGE
#   check_parity.py --self-test
#   check_parity.py source [--base <revision>]      everything but the CI logs
#   check_parity.py matrix --write                  regenerate the document
#   check_parity.py tests --workflow CI --run-id N --repo owner/name [--short]
#   check_parity.py record --repo owner/name --run "CI=N" …   once, at the start

import argparse
import collections
import concurrent.futures
import functools
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import tomllib
from pathlib import Path

LAYERS = ("unit", "e2e", "simulation")
CONVERSATIONS = "crates/testing/differential/tests/conversations/"
SIMULATIONS = "crates/testing/sim/tests/"
# The name of a conversation is the first argument of the function that makes it.
CONVERSATION = re.compile(r'(?<![.\w])\w+\(\s*"([a-z][a-z0-9_]*)",')
# Jobs that follow a moving toolchain. They repeat what the pinned cells prove,
# and `nightly` is allowed to fail, so they are not part of the reference. The
# fuzz job is left out too: its log alone weighs two gigabytes.
MOVING_JOBS = re.compile(r"\b(?:stable|beta|nightly)\)?$")


class ParityError(Exception):
    """The check cannot answer: a file, a log or a revision is not readable."""


# --------------------------------------------------------------------------
# Reading the CI logs
# --------------------------------------------------------------------------

ANSI = re.compile(r"\x1b\[[0-9;]*m")
TIMESTAMP = re.compile(r"^\ufeff?\d{4}-\d\d-\d\dT[\d:.]+Z ?")
# The runner echoes the script of a step in this colour before running it.
STEP_ECHO = "\x1b[36;1m"
STEP_START = "##[group]Run "
# `Running tests/x.rs (target/debug/deps/x-<hash>)`, or under `--verbose`
# `Running `/…/target/debug/deps/x-<hash> --skip …``. Anchored on the program
# itself: a `rustdoc` command line also contains `/deps/lib…-<hash>` paths. An
# example that has tests runs from `examples/` instead of `deps/`.
RUNNING = re.compile(
    r"^\s+Running (?:`?[^\s`]*/(?:deps|examples)/([\w-]+)-[0-9a-f]{16}[ `]"
    r"|.*\([^\s)]*/(?:deps|examples)/([\w-]+)-[0-9a-f]{16}\)$)"
)
DOC_TESTS = re.compile(r"^\s+Doc-tests (\S+)$")
# `proc-observer-e2e` starts compiled test binaries by path, through `sudo`, so
# cargo announces nothing. The binary is read from the variable the step names,
# `"$UPGRADE_FD_INHERITANCE_E2E_EXE"`; a `--list` of it runs no test.
STARTED_BY_PATH = re.compile(r'"\$([A-Z0-9_]+)_EXE"')
RUN_START = re.compile(r"^running (\d+) tests?$")
TEST_LINE = re.compile(
    r"^test (.+?)(?: - should panic)?(?: - compile(?: fail)?)? \.\.\. ?(.*)$"
)
RUN_END = re.compile(
    r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured"
)
DOC_LINE_NUMBER = re.compile(r" \(line \d+\)$")
# `crates/x/src/y.rs - y::item (line 12)`: the directory of the crate it documents.
DOC_TEST = re.compile(r"^((?:\S+?/)??)src/\S+ - .*\(line \d+\)$")


class Run:
    """One execution of one test binary."""

    def __init__(self, announced):
        self.target = None
        self.announced = announced
        self.ran = {}  # name -> True unless it failed
        self.ignored = set()

    def unnamed(self):
        """Tests the totals count but whose own line another output broke."""
        return max(0, self.announced - len(self.ran) - len(self.ignored))

    def documented(self):
        """The directory of the crate whose documentation this run tests."""
        matches = map(DOC_TEST.match, (*self.ran, *self.ignored))
        return next((match[1] for match in matches if match), None)

    def goes_on_in(self, other):
        """Whether `other` tests the rest of the same documentation.

        `rustdoc` compiles in one program the examples that can be, and runs the
        others apart. Their names say it, because the next `Doc-tests` can be
        read before the second run."""
        documented = self.documented()
        return documented is not None and documented == other.documented()

    def take(self, other):
        self.announced += other.announced
        self.ran.update(other.ran)
        self.ignored |= other.ignored


def parse_log(text):
    """Return the runs of a job log, and the reasons it cannot be trusted."""
    runs, problems = [], []
    announced, step_runs = [], []
    run = None
    # libtest ends a failed run with the names that failed, below a `failures:`
    # of their own; the one before it opens what each of them printed.
    listed_failures = None

    def end_step():
        nonlocal announced, step_runs, run
        if run is not None:
            step_runs.append(run)
            problems.append(
                f"a run of {run.announced} tests has no `test result` that fits it"
            )
            run = None
        if len(announced) != len(step_runs):
            problems.append(
                f"{len(announced)} test binaries announced and {len(step_runs)} runs reported "
                f"in one step (last: {', '.join(announced[-3:]) or 'none'})"
            )
        for target, finished in zip(announced, step_runs):
            finished.target = target
        runs.extend(finished for finished in step_runs if finished.target)
        announced, step_runs = [], []

    for raw in text.splitlines():
        line = ANSI.sub("", TIMESTAMP.sub("", raw))
        if line.startswith(STEP_START):
            end_step()
            continue
        if STEP_ECHO in raw:
            started = STARTED_BY_PATH.search(line)
            if started and "--list" not in line:
                announced.append(started[1].lower())
            continue
        match = RUNNING.match(line)
        if match:
            announced.append(match[1] or match[2])
            continue
        match = DOC_TESTS.match(line)
        if match:
            announced.append("doc:" + match[1])
            continue
        match = RUN_START.match(line)
        if match:
            # A test that re-executes its own binary prints a whole run inside
            # this one. Its lines name tests of the same binary, so they are
            # read as part of the run that contains them.
            if run is None:
                run = Run(int(match[1]))
            continue
        if run is None:
            # A step may `grep` the totals it has just printed; a failure
            # reported outside any run is one this parser attributed to none.
            if line.startswith("test result: FAILED"):
                problems.append(f"a failure outside any run: {line}")
            continue
        match = RUN_END.match(line)
        if match:
            total = sum(int(number) for number in match.groups()[1:])
            # The totals of a nested run are those of the run it announced.
            if total == run.announced:
                run.ran.update((name, False) for name in listed_failures or ())
                if step_runs and step_runs[-1].goes_on_in(run):
                    step_runs[-1].take(run)
                else:
                    step_runs.append(run)
                run = None
            listed_failures = None
            continue
        if line == "failures:":
            listed_failures = []
            continue
        if listed_failures is not None and line.startswith("    "):
            listed_failures.append(line.strip())
            continue
        match = TEST_LINE.match(line)
        if match:
            name, result = match[1], match[2]
            if result.startswith("ignored"):
                run.ignored.add(name)
            else:
                run.ran[name] = run.ran.get(name, True) and result != "FAILED"
    end_step()
    return runs, problems


class JobResult:
    """What the runs of one CI job proved, by test identifier."""

    def __init__(self, conclusion="success"):
        self.conclusion = conclusion
        self.passed = set()
        self.failed = set()
        self.ignored = set()
        self.unnamed = collections.Counter()  # binary -> names the log lost
        self.problems = []

    @classmethod
    def from_log(cls, text, conclusion="success"):
        job = cls(conclusion)
        runs, job.problems = parse_log(text)
        for run in runs:
            job.unnamed[run.target] += run.unnamed()
            seen = collections.Counter()
            for name, passed in run.ran.items():
                (job.passed if passed else job.failed).add(
                    test_id(run.target, name, seen)
                )
            for name in run.ignored:
                job.ignored.add(test_id(run.target, name, seen))
        # A test may run in one step and be ignored in another: `cargo test`
        # skips it, then a dedicated step passes `--ignored`.
        job.passed -= job.failed
        job.ignored -= job.passed | job.failed
        return job


def test_id(target, name, seen):
    """`<binary>::<path of the test>`, stable when lines move."""
    if target.startswith("doc:"):
        # A doctest is named after its line. Number the ones an item holds.
        name = DOC_LINE_NUMBER.sub("", name)
        seen[name] += 1
        if seen[name] > 1:
            name = f"{name} #{seen[name]}"
    return f"{target}::{name}"


@functools.cache
def gh_api_command():
    # Nearly every log holds colours. A recent `gh` refuses to print an answer
    # with terminal escape sequences unless it is told to, and an older one
    # rejects the flag that tells it, so ask the one installed.
    flag = "--allow-escape-sequences"
    usage = subprocess.run(["gh", "api", "--help"], capture_output=True, check=False)
    return ["gh", "api", *([flag] if flag.encode() in usage.stdout else [])]


def gh_api(path):
    command = [*gh_api_command(), path]
    # The log of a job that has just ended can take a moment to be served.
    for delay in (2, 5, 15, None):
        result = subprocess.run(command, capture_output=True, check=False)
        if result.returncode == 0:
            return result.stdout
        if delay is None:
            break
        time.sleep(delay)
    message = result.stderr.decode(errors="replace").strip()
    raise ParityError(f"GitHub refused {path}: {message}")


def list_jobs(repo, run_id):
    """Every job of a workflow run, once per attempt."""
    jobs = []
    page = 1
    while True:
        answer = json.loads(
            gh_api(
                f"repos/{repo}/actions/runs/{run_id}/jobs?filter=all&per_page=100&page={page}"
            )
        )
        jobs += answer["jobs"]
        if len(answer["jobs"]) < 100:
            return jobs
        page += 1


def fetch_jobs(repo, run_id, wanted):
    """Read the jobs of a workflow run that `wanted` names: {job name: JobResult}."""
    # They have ended when this check starts, but GitHub can still list one that
    # has just ended as a running one.
    for delay in (2, 5, 15, None):
        jobs = [job for job in list_jobs(repo, run_id) if wanted(job["name"])]
        if delay is None or all(job["status"] == "completed" for job in jobs):
            break
        time.sleep(delay)
    # A re-run lists a job once per attempt. The last one that ended counts.
    latest = {}
    for job in jobs:
        known = latest.get(job["name"])
        if job["status"] == "completed" and (
            known is None
            or (job["run_attempt"], job["id"]) > (known["run_attempt"], known["id"])
        ):
            latest[job["name"]] = job

    def read(job):
        if job["conclusion"] in ("skipped", "cancelled"):
            return JobResult(job["conclusion"])
        log = gh_api(f"repos/{repo}/actions/jobs/{job['id']}/logs")
        return JobResult.from_log(log.decode("utf-8", errors="replace"), job["conclusion"])

    names = sorted(latest)
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        return dict(zip(names, pool.map(read, (latest[name] for name in names))))


# --------------------------------------------------------------------------
# The initial state
# --------------------------------------------------------------------------


class Baseline:
    def __init__(self):
        self.commit = None
        self.runs = {}  # workflow -> run id
        self.tests = {}  # test id -> (layer, frozenset of "workflow/job")
        self.source_only = {}  # "path::name" -> layer

    def all_layers(self):
        layers = {test: layer for test, (layer, _) in self.tests.items()}
        layers.update(self.source_only)
        return layers

    @classmethod
    def load(cls, path):
        try:
            text = Path(path).read_text(encoding="utf-8")
        except OSError as error:
            raise ParityError(f"cannot read the initial state: {error}") from error
        baseline, jobs, section = cls(), {}, None
        for number, line in enumerate(text.splitlines(), 1):
            if not line or line.startswith("#"):
                continue
            if section is None or line.startswith("["):
                head = re.fullmatch(r"\[(\w+): (.+)\]", line)
                if head and head[1] in LAYERS:
                    keys = head[2].split()
                    try:
                        section = (
                            head[1],
                            None
                            if keys == ["source"]
                            else frozenset(jobs[key] for key in keys),
                        )
                    except KeyError as error:
                        raise ParityError(
                            f"{path}:{number}: unknown job key {error}"
                        ) from error
                    continue
                kind, _, value = line.partition(" ")
                if kind == "commit":
                    baseline.commit = value
                elif kind == "run":
                    run_id, _, workflow = value.partition(" ")
                    baseline.runs[workflow] = run_id
                elif kind == "job":
                    key, _, job = value.partition(" ")
                    jobs[key] = job
                else:
                    raise ParityError(f"{path}:{number}: unreadable line: {line}")
                continue
            layer, where = section
            if where is None:
                baseline.source_only[line] = layer
            else:
                baseline.tests[line] = (layer, where)
        if not baseline.commit or not baseline.tests:
            raise ParityError(f"{path} holds no commit or no test")
        return baseline

    def render(self):
        jobs = sorted({job for _, where in self.tests.values() for job in where})
        keys = {job: f"j{number:02}" for number, job in enumerate(jobs, 1)}
        lines = [
            "# The initial state every parity check compares with. Written once by",
            "# `.github/scripts/check_parity.py record`, and frozen: a pull request that",
            "# changes this file fails. What changes since is written in `declared/`.",
            "#",
            "# A section names the layer and the CI jobs its tests ran and passed in.",
            "# `source` holds the tests that exist but that no pull request runs.",
            f"commit {self.commit}",
        ]
        lines += [
            f"run {run_id} {workflow}" for workflow, run_id in sorted(self.runs.items())
        ]
        lines += [f"job {keys[job]} {job}" for job in jobs]
        sections = collections.defaultdict(list)
        for test, (layer, where) in self.tests.items():
            sections[(layer, " ".join(sorted(keys[job] for job in where)))].append(test)
        for test, layer in self.source_only.items():
            sections[(layer, "source")].append(test)
        order = sorted(sections, key=lambda key: (LAYERS.index(key[0]), key[1]))
        for layer, where in order:
            lines += [
                "",
                f"[{layer}: {where}]",
                *sorted(sections[(layer, where)]),
            ]
        return "\n".join(lines) + "\n"


# --------------------------------------------------------------------------
# What a pull request declares
# --------------------------------------------------------------------------


class Declared:
    KINDS = {
        "moved": (("from", "to", "reason"), ("jobs",)),
        "removed": (("test", "reason", "agreed"), ()),
        "deleted": (("file", "reason", "agreed"), ()),
        "renamed": (("from", "to", "reason"), ()),
        "verdict": (("was", "text", "now", "reason", "agreed"), ("count",)),
        "surface": (("was", "now", "reason", "agreed"), ()),
    }
    MAY_BE_EMPTY = {"now"}

    def __init__(self, entries=()):
        self.entries = {kind: [] for kind in self.KINDS}
        for where, document in entries:
            for kind, items in document.items():
                if kind not in self.KINDS or not isinstance(items, list):
                    raise ParityError(f"{where}: unknown section `{kind}`")
                required, optional = self.KINDS[kind]
                for item in items:
                    unknown = set(item) - set(required) - set(optional)
                    missing = [
                        key
                        for key in required
                        if key not in item
                        or (key not in self.MAY_BE_EMPTY and not item[key])
                    ]
                    if unknown or missing:
                        raise ParityError(
                            f"{where}: [[{kind}]] {'lacks ' + ', '.join(missing) if missing else ''}"
                            f"{' and ' if unknown and missing else ''}"
                            f"{'has unknown keys ' + ', '.join(sorted(unknown)) if unknown else ''}"
                        )
                    self.entries[kind].append({**item, "where": where, "used": 0})

    @classmethod
    def load(cls, directory):
        entries = []
        for path in sorted(Path(directory).glob("*.toml")):
            entries.append((path.name, read_toml(path)))
        return cls(entries)

    def test(self, test, jobs):
        """Where a baseline test is expected now: (id, jobs), or None if removed."""
        for entry in self.entries["removed"]:
            if pattern(entry["test"]).fullmatch(test):
                entry["used"] += 1
                return None
        for entry in self.entries["moved"]:
            renamed = rename(entry["from"], entry["to"], test)
            if renamed is not None:
                entry["used"] += 1
                return renamed, frozenset(entry.get("jobs", jobs))
        return test, jobs

    def unused(self, *kinds):
        return [
            f"{entry['where']}: [[{kind}]] `{entry[self.KINDS[kind][0][0]]}` "
            + (
                f"is declared {entry['count']} times and lost {entry['used']}"
                if entry["used"]
                else "matches nothing that the initial state lost"
            )
            for kind in kinds
            for entry in self.entries[kind]
            if entry["used"] < entry.get("count", 1)
        ]


def read_toml(path):
    try:
        with open(path, "rb") as file:
            return tomllib.load(file)
    except (OSError, tomllib.TOMLDecodeError) as error:
        raise ParityError(f"{path}: {error}") from error


def pattern(text):
    return re.compile(".*".join(re.escape(part) for part in text.split("*")), re.DOTALL)


def rename(source, target, name):
    """Map `name` through `source` -> `target`, where a trailing `*` is a suffix."""
    if source.endswith("*") and target.endswith("*"):
        if name.startswith(source[:-1]):
            return target[:-1] + name[len(source) - 1 :]
        return None
    return target if name == source else None


# --------------------------------------------------------------------------
# Comparing the tests
# --------------------------------------------------------------------------


def compare_tests(baseline, declared, results, workflow, short=False):
    """Return the losses against the initial state, as printable lines.

    A `short` run leaves out jobs of the initial state on purpose. Those it has
    are held to it, and the others wait for a full run.
    """
    errors = []
    prefix = workflow + "/"
    expected = {}
    for test, (_, jobs) in baseline.tests.items():
        now = declared.test(test, jobs)
        if now is not None:
            expected[test] = now
    lost = collections.defaultdict(lambda: collections.defaultdict(list))
    unavailable = collections.Counter()
    for test, (now, jobs) in expected.items():
        for job in jobs:
            if not job.startswith(prefix):
                continue
            result = results.get(job[len(prefix) :])
            if result is None and short:
                continue
            if result is None or (
                not result.passed and result.conclusion != "success"
            ):
                unavailable[job] += 1
            elif now in result.passed:
                continue
            elif now in result.failed:
                lost[(test, now)]["fails"].append(job)
            elif now in result.ignored:
                lost[(test, now)]["is ignored"].append(job)
            elif result.conclusion != "success":
                unavailable[job] += 1
            elif result.unnamed[now.split("::", 1)[0]] > 0:
                # The totals of that binary prove a test whose name is not
                # readable. It is this one, or the count runs out.
                result.unnamed[now.split("::", 1)[0]] -= 1
            else:
                lost[(test, now)]["does not run"].append(job)
    for job, count in sorted(unavailable.items()):
        result = results.get(job[len(prefix) :])
        state = result.conclusion if result else "missing from this run"
        errors.append(
            f"{job}: {state}, so {count} tests of the initial state are unproven"
        )
    for (test, now), reasons in sorted(lost.items()):
        name = test if test == now else f"{test} (now {now})"
        for reason, jobs in reasons.items():
            errors.append(f"{name}: {reason} in {', '.join(sorted(jobs))}")
    for job, result in sorted(results.items()):
        for problem in result.problems:
            errors.append(f"{prefix}{job}: unreadable log: {problem}")
    return errors


# --------------------------------------------------------------------------
# Reading Rust, Protobuf and TOML sources
# --------------------------------------------------------------------------

TOKEN = re.compile(
    r"""
    (?P<space>\s+|//[^\n]*)
  | (?P<block>/\*)
  | (?P<raw>(?:b|c)?r(?P<hashes>\#*)".*?"(?P=hashes))
  | (?P<string>[bc]?"(?:\\.|[^"\\])*")
  | (?P<char>b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[^}]*\}|.)|[^\\'])')
  | (?P<lifetime>'[A-Za-z_]\w*)
  | (?P<word>(?:r\#)?[A-Za-z_]\w*)
  | (?P<number>\d\w*(?:\.\d\w*)?)
  | (?P<symbol>::|=>|->|==|!=|<=|>=|&&|\|\||\.\.=|\.\.|.)
    """,
    re.VERBOSE | re.DOTALL,
)
BLOCK_COMMENT = re.compile(r"/\*|\*/")
OPENERS = {"(": ")", "[": "]", "{": "}"}
CLOSERS = {")", "]", "}"}


def tokenize(source):
    """Split Rust or Protobuf text into tokens, comments and spaces dropped."""
    tokens, position = [], 0
    while position < len(source):
        match = TOKEN.match(source, position)
        position = match.end()
        if match.lastgroup == "space":
            continue
        if match.lastgroup == "block":
            depth = 1
            while depth:
                mark = BLOCK_COMMENT.search(source, position)
                if mark is None:
                    return tokens
                depth += 1 if mark[0] == "/*" else -1
                position = mark.end()
            continue
        tokens.append(match[0])
    return tokens


def closer(tokens, start):
    """The index of the token closing the one at `start`."""
    depth = 0
    for index in range(start, len(tokens)):
        if tokens[index] in OPENERS:
            depth += 1
        elif tokens[index] in CLOSERS:
            depth -= 1
            if depth == 0:
                return index
    return len(tokens) - 1


def outermost(tokens, start, ends):
    """The index of the first of `ends` from `start` on, outside any brackets."""
    index = start
    while index < len(tokens) and tokens[index] not in ends:
        index = closer(tokens, index) + 1 if tokens[index] in OPENERS else index + 1
    return index


def split_commas(tokens, angles=False):
    """Split on the commas of the outermost level."""
    parts, part, depth = [], [], 0
    for token in tokens:
        if token in OPENERS or (angles and token == "<"):
            depth += 1
        elif token in CLOSERS or (angles and token == ">"):
            depth -= 1
        if token == "," and depth == 0:
            parts.append(part)
            part = []
        else:
            part.append(token)
    if part:
        parts.append(part)
    return parts


WORD = re.compile(r"(?:r#)?[A-Za-z_]\w*")


def render(tokens):
    """One spelling per meaning: no module path, no trailing comma, one space.

    `super::parser::Frame::Data` and `Frame::Data` are the same name from two
    modules, so a lower-case path segment is dropped. A type is kept, because
    `A::Closed` and `B::Closed` are not the same value.
    """
    kept = []
    index = 0
    while index < len(tokens):
        token = tokens[index]
        if (
            WORD.fullmatch(token)
            and (token[0].islower() or token[0] == "_")
            and tokens[index + 1 : index + 2] == ["::"]
            and tokens[index + 2 : index + 3] != ["<"]
        ):
            index += 2
            continue
        if token == "," and tokens[index + 1 : index + 2] and tokens[index + 1] in CLOSERS:
            index += 1
            continue
        kept.append(token)
        index += 1
    text = ""
    for token in kept:
        if text and (WORD.match(token) or token[0].isdigit()) and re.search(r"\w$", text):
            text += " "
        text += token
    return text


# --------------------------------------------------------------------------
# Verdicts
# --------------------------------------------------------------------------

Verdict = collections.namedtuple("Verdict", "text function path")
ASSERTION = re.compile(r"assert(?:_\w+)?")
# How many arguments of the macro are the verdict. The rest is its message.
ARGUMENTS = {"assert": 1, "assert_eq": 2, "assert_ne": 2, "assert_matches": 2}
STATEMENT_ENDS = {";", "{", "}"}


def verdict_id(function, text):
    return hashlib.sha256(f"{function}\0{text}".encode()).hexdigest()[:10]


def verdicts_of(path, source):
    """Every verdict a file states, with the function that states it."""
    if path.endswith(".snap"):
        # insta's header names the test and the expression; the picture is what
        # comes after the second `---`.
        picture = source.split("---\n", 2)[-1]
        name = Path(path).name.rsplit("__", 1)[-1]
        return [
            Verdict(
                f"snapshot {hashlib.sha256(picture.encode()).hexdigest()[:16]}", name, path
            )
        ]
    if not path.endswith(".rs"):
        return []
    tokens = tokenize(source)
    found = []
    function, started = "?", 0
    flags = collections.defaultdict(set)  # (function, its index) -> booleans it tests

    def add(text, *conditions):
        found.append(Verdict(text, function, path))
        for condition in conditions:
            flags[(function, started)].update(bare_names(condition))

    for index, token in enumerate(tokens):
        following = tokens[index + 1 : index + 3]
        if token == "fn" and following and WORD.fullmatch(following[0]):
            function, started = following[0], index
        elif token == "should_panic" and tokens[index - 1] == "[":
            add(render(tokens[index : closer(tokens, index - 1)]))
        elif (
            following[:1] == ["!"]
            and following[1:]
            and following[1] in OPENERS
            and (token == "panic" or ASSERTION.fullmatch(token))
        ):
            arguments = split_commas(tokens[index + 3 : closer(tokens, index + 2)])
            arguments = arguments[: ARGUMENTS.get(token, len(arguments))]
            add(
                f"{token}!({', '.join(render(argument) for argument in arguments)})",
                *(arguments if token == "assert" else ()),
            )
        elif token in ("expect_err", "unwrap_err") and tokens[index - 1] == ".":
            start = statement_start(tokens, index)
            add(f"{render(tokens[start : index - 1])}.unwrap_err()")
        elif token == "Fail" and tokens[index - 2 : index] == ["State", "::"]:
            condition = tokens[statement_start(tokens, index) : index - 2]
            word = "in"
            if condition in ([], ["return"]):
                word, condition = guard(tokens, index)
            add(f"fails {word} {render(condition)}".rstrip(), condition)
    for (function, started), names in flags.items():
        for text in flag_values(tokens, started, names):
            add(text)
    return found


def bare_names(condition):
    """The names a condition uses as booleans: `ok` in `ok && !late && n == 1`."""
    names = set()
    padded = ["", "", *condition, ""]
    for index in range(2, len(padded) - 1):
        before, token, after = padded[index - 1 : index + 2]
        called = before == "(" and (
            WORD.fullmatch(padded[index - 2]) or padded[index - 2] in CLOSERS
        )
        if (
            before in ("", "&&", "||", "!", "(")
            and after in ("", "&&", "||", ")")
            and not called
            and WORD.fullmatch(token)
            and token not in ("_", "true", "false")
        ):
            names.add(token)
    return names


def flag_values(tokens, started, names):
    """How the booleans a verdict rests on are computed, in the same function.

    `if answered && stopped { Success } else { Fail }` says little by itself:
    the verdict is in `let answered = status == 200`.
    """
    start = started
    while start < len(tokens) and tokens[start] != "{":
        if tokens[start] in ("(", "["):
            start = closer(tokens, start)
        elif tokens[start] == ";":
            return
        start += 1
    end = closer(tokens, start)
    pending, known = sorted(names), set(names)
    while pending:
        name = pending.pop(0)
        for index in range(start, end):
            if tokens[index] != name or tokens[index - 1] in (".", "::", "|", ","):
                continue
            position = index + 1
            if tokens[position] == ":":
                while tokens[position] not in ("=", ";", ",", ")", "{", "}"):
                    position += 1
            if tokens[position] in ("|", "&") and tokens[position + 1] == "=":
                position += 1
            if tokens[position] != "=":
                continue
            stop = position + 1
            while stop < end and tokens[stop] != ";":
                stop = closer(tokens, stop) + 1 if tokens[stop] in OPENERS else stop + 1
            value = tokens[position + 1 : stop]
            sign = tokens[position - 1] + "=" if tokens[position - 1] in "|&" else "="
            text = f"{name} {sign} {render(value)}"
            if value in (["true"], ["false"]) and tokens[index - 1] not in ("let", "mut"):
                word, condition = guard(tokens, index)
                text = f"{text} {word} {render(condition)}".rstrip()
                value = condition
            yield text
            fresh = sorted(bare_names(value) - known)
            known.update(fresh)
            pending += fresh


def statement_start(tokens, index):
    """The first token of the statement or match arm that holds `index`."""
    depth = 0
    position = index - 1
    while position >= 0:
        token = tokens[position]
        if token in CLOSERS and not (token == "}" and depth == 0):
            depth += 1
        elif token in OPENERS:
            if depth == 0:
                break
            depth -= 1
        elif depth == 0 and (token in STATEMENT_ENDS or token == ","):
            break
        if token == "}" and depth == 0:
            break
        position -= 1
    return position + 1


def guard(tokens, index):
    """What leads to the statement at `index`: its match arm, `if` or `else`."""
    word, block = "if", opener(tokens, index)
    while block is not None:
        start = statement_start(tokens, block)
        head = tokens[start:block]
        if head == ["else"] and start and tokens[start - 1] == "}":
            # `if a { … } else { State::Fail }`: the condition is the `if`'s.
            word, block = "unless", opener(tokens, start - 1)
            continue
        while head[:1] in (["else"], ["if"]):
            head = head[1:]
        if "fn" in head[:6]:
            break
        return word, head
    return "always", []


def opener(tokens, index):
    """The `{` of the block that holds `index`, or None."""
    depth = 0
    for position in range(index - 1, -1, -1):
        if tokens[position] in CLOSERS:
            depth += 1
        elif tokens[position] in OPENERS:
            if depth == 0 and tokens[position] == "{":
                return position
            depth -= depth > 0
    return None


# --------------------------------------------------------------------------
# Surfaces: what an operator can name
# --------------------------------------------------------------------------

METRIC_MACRO = {"incr", "decr", "count", "gauge", "gauge_add", "time"}
CLI_DERIVES = {"Parser", "Subcommand", "Args", "ValueEnum"}
SERDE_KEYS = {"rename", "rename_all", "alias", "flatten", "deny_unknown_fields"}
CLI_KEYS = {
    "short",
    "long",
    "alias",
    "aliases",
    "visible_alias",
    "name",
    "rename_all",
    "default_value",
    "default_value_t",
    "default_missing_value",
    "env",
    "required",
    "num_args",
    "conflicts_with",
    "requires",
}


def surfaces_of(path, source):
    """Every operator-visible name a file declares."""
    if path.endswith("command.proto"):
        return proto_surface(tokenize(source))
    if path.endswith("Cargo.toml"):
        manifest = tomllib.loads(source)
        crate = manifest.get("package", {}).get("name")
        return [f"feature {crate}/{name}" for name in manifest.get("features", {})]
    if re.search(r"/fuzz_targets/\w+\.rs$", path):
        return [f"fuzz {Path(path).stem}"]
    if not path.endswith(".rs") or not re.match(r"crates/(?!testing/).*/src/", path):
        return []
    tokens = tokenize(source)
    found = []
    for index, token in enumerate(tokens):
        if token == "const" and tokens[index + 2 : index + 3] == [":"]:
            name = tokens[index + 1]
            # The `;` of `[&str; 9]` ends neither the type nor the constant.
            end = outermost(tokens, index, ("=", ";"))
            value = tokens[end + 1 : outermost(tokens, end, (";",))]
            if path.endswith("/metrics/names.rs"):
                # A list of the constants above it names no metric of its own.
                found += [f"metric {part.strip(chr(34))}" for part in value if part[0] == '"']
            elif name.startswith("DEFAULT_"):
                found.append(f"default {name} = {render(value)}")
        elif (
            token in METRIC_MACRO
            and tokens[index + 1 : index + 3] == ["!", "("]
            and tokens[index + 3][0] == '"'
        ):
            found.append(f"metric {tokens[index + 3].strip(chr(34))}")
        elif token == "derive" and tokens[index - 2 : index] == ["#", "["]:
            derives = set(tokens[index + 2 : closer(tokens, index + 1)])
            if "Deserialize" in derives:
                found += item_surface(tokens, index, "serde", SERDE_KEYS, "serde")
            if derives & CLI_DERIVES:
                found += item_surface(tokens, index, "cli", CLI_KEYS, None)
    return found


def attributes(tokens, index, keys, family):
    """Skip the attributes at `index`; return the next index and what they say."""
    said = []
    while tokens[index : index + 2] == ["#", "["]:
        end = closer(tokens, index + 1)
        if tokens[index + 3 : index + 4] == ["("] and family in (None, tokens[index + 2]):
            for part in split_commas(tokens[index + 4 : end - 1]):
                if part and part[0] in keys:
                    said.append(render(part))
        index = end + 1
    return index, said


def item_surface(tokens, derive, kind, keys, family):
    """The fields of the `struct` or `enum` that a `derive` applies to."""
    index, said = attributes(tokens, derive - 2, keys, family)
    while index < len(tokens) and tokens[index] not in ("struct", "enum"):
        index += 1
        if index - derive > 64:
            return []
    name = tokens[index + 1] if index + 1 < len(tokens) else "?"
    is_enum = tokens[index : index + 1] == ["enum"]
    while index < len(tokens) and tokens[index] not in ("{", "(", ";"):
        index += 1
    found = [" ".join([kind, name, *said])]
    if tokens[index : index + 1] != ["{"]:
        return found
    return found + members(
        tokens[index + 1 : closer(tokens, index)], kind, name, is_enum, keys, family
    )


def members(tokens, kind, owner, is_enum, keys, family):
    found = []
    for part in split_commas(tokens, angles=True):
        index, said = attributes(part, 0, keys, family)
        if part[index : index + 1] == ["pub"]:
            index += 1
            if part[index : index + 1] == ["("]:
                index = closer(part, index) + 1
        if index >= len(part):
            continue
        name = f"{owner}{'::' if is_enum else '.'}{part[index]}"
        found.append(" ".join([kind, name, *said]))
        if is_enum and part[index + 1 : index + 2] == ["{"]:
            body = part[index + 2 : closer(part, index + 1)]
            found += members(body, kind, name, False, keys, family)
    return found


def proto_surface(tokens, owner=""):
    found = []
    index = 0
    while index < len(tokens):
        token = tokens[index]
        if token in ("message", "enum", "oneof") and tokens[index + 2 : index + 3] == ["{"]:
            end = closer(tokens, index + 2)
            # A `oneof` groups fields of the message that holds it.
            name = owner if token == "oneof" else f"{owner}{tokens[index + 1]}."
            found += proto_surface(tokens[index + 3 : end], name)
            index = end + 1
            continue
        end = index
        while end < len(tokens) and tokens[end] != ";":
            end += 1
        statement = tokens[index:end]
        if "=" in statement and owner and statement[0] not in ("option", "reserved"):
            equal = statement.index("=")
            kind = render(statement[: equal - 1])
            found.append(
                f"proto {owner}{statement[equal - 1]} = {statement[equal + 1]}"
                f"{' ' + kind if kind else ''}"
            )
        index = end + 1
    return found


# --------------------------------------------------------------------------
# Comparing the sources
# --------------------------------------------------------------------------


class Tree:
    """A repository: the working tree, and any revision through `git`."""

    def __init__(self, root):
        self.root = Path(root)

    def git(self, *arguments, stdin=None):
        result = subprocess.run(
            ["git", "-C", str(self.root), *arguments],
            capture_output=True,
            input=stdin,
            check=False,
        )
        if result.returncode:
            raise ParityError(
                f"git {' '.join(arguments[:3])}: {result.stderr.decode(errors='replace').strip()}"
            )
        return result.stdout

    def has(self, revision):
        try:
            self.git("cat-file", "-e", f"{revision}^{{commit}}")
        except ParityError:
            return False
        return True

    def files(self):
        listed = self.git("ls-files", "-z", "-co", "--exclude-standard", "crates")
        return sorted(
            name
            for name in listed.decode().split("\0")
            if name and (self.root / name).is_file()
        )

    def changed(self, revision):
        listed = self.git("diff", "--name-only", "--no-renames", "-z", revision, "--", "crates")
        untracked = self.git("ls-files", "-z", "-o", "--exclude-standard", "crates")
        return sorted(set((listed + untracked).decode().split("\0")) - {""})

    def read(self, name):
        try:
            return (self.root / name).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            return None

    def show(self, revision, name):
        try:
            return self.git("show", f"{revision}:{name}").decode("utf-8")
        except (ParityError, UnicodeDecodeError):
            return None


def compare_sources(tree, baseline, declared):
    """Verdicts and surfaces the initial commit had and the tree does not."""
    if not tree.has(baseline.commit):
        raise ParityError(
            f"the initial commit {baseline.commit} is not in this clone; "
            f"run `git fetch --depth=1 origin {baseline.commit}`"
        )
    before, after = [], []
    surface_before, surface_after = collections.Counter(), collections.Counter()
    functions, deleted = set(), set()
    # A file no change touched states the same things on both sides.
    for name in tree.changed(baseline.commit):
        old, new = tree.show(baseline.commit, name), tree.read(name)
        if new is None:
            deleted.add(name)
        if old is not None:
            before += verdicts_of(name, old)
            surface_before.update(surfaces_of(name, old))
        if new is not None:
            after += verdicts_of(name, new)
            functions.update(re.findall(r"\bfn\s+(\w+)", new))
            surface_after.update(surfaces_of(name, new))
    return (
        compare_verdicts(before, after, declared, functions, deleted)
        + compare_surfaces(surface_before, surface_after, declared)
        + declared.unused("deleted", "verdict", "surface", "renamed")
    )


def compare_verdicts(before, after, declared, functions=(), deleted=()):
    """What the functions of the initial state stated and no longer state.

    A verdict is looked for in the function of that name first, in whatever file
    it now lives. Only when no function has that name any more, because it was
    renamed or split, may another one state it. Without that rule a new test that
    happens to assert the same text would hide the loss of an old one.

    `functions` names those of the tree, stating something or not, and `deleted`
    the files it no longer has.
    """
    stated = collections.defaultdict(collections.Counter)
    for verdict in after:
        stated[verdict.function][verdict.text] += 1
    pending, homeless = [], []
    for verdict in before:
        text = verdict.text
        for entry in declared.entries["renamed"]:
            if entry["from"] in text:
                text = text.replace(entry["from"], entry["to"])
                entry["used"] += 1
        verdict = verdict._replace(text=text)
        if verdict.function not in stated and verdict.function not in functions:
            homeless.append(verdict)
        elif stated[verdict.function][text]:
            stated[verdict.function][text] -= 1
        else:
            pending.append(verdict)
    # What is left is what the tree states and the initial state did not.
    added = {name: +texts for name, texts in stated.items()}
    elsewhere = collections.defaultdict(list)
    for name in sorted(added):
        for text, count in added[name].items():
            elsewhere[text] += [name] * count
    for verdict in homeless:
        if elsewhere[verdict.text]:
            name = elsewhere[verdict.text].pop(0)
            added[name][verdict.text] -= 1
        else:
            pending.append(verdict)

    lost = collections.Counter()
    paths = {}
    for verdict in pending:
        entry = next(
            (entry for entry in declared.entries["deleted"] if entry["file"] == verdict.path),
            None,
        )
        if entry is not None and verdict.path in deleted:
            entry["used"] += 1
            continue
        lost[(verdict.function, verdict.text)] += 1
        paths.setdefault((verdict.function, verdict.text), verdict.path)
    errors = []
    for (function, text), count in lost.items():
        identifier = verdict_id(function, text)
        for entry in declared.entries["verdict"]:
            if entry["was"] == identifier:
                covered = min(count, entry.get("count", 1) - entry["used"])
                entry["used"] += covered
                count -= covered
        if not count:
            continue
        times = f", {count} times" if count > 1 else ""
        candidates = list(+added.get(function, collections.Counter()))
        now = shorten(candidates[0]) if len(candidates) == 1 else ""
        lines = [
            f"{paths[(function, text)]}: `{function}` no longer states{times}",
            f"      {shorten(text)}",
        ]
        if candidates:
            lines += ["    it now states", *(f"      {shorten(text)}" for text in candidates[:3])]
        elif elsewhere[text]:
            lines.append(f"    the same text is now stated by `{elsewhere[text][0]}`")
        lines += [
            "    if this is meant, declare it:",
            "      [[verdict]]",
            f'      was = "{identifier}"',
            f"      text = {json.dumps(shorten(text), ensure_ascii=False)}",
            f"      now = {json.dumps(now, ensure_ascii=False)}",
            *([f"      count = {count}"] if count > 1 else []),
            '      reason = ""',
            '      agreed = ""',
        ]
        errors.append("\n".join(lines))
    return errors


def compare_surfaces(before, after, declared):
    errors = []
    for item, count in sorted((before - after).items()):
        entry = next(
            (entry for entry in declared.entries["surface"] if entry["was"] == item), None
        )
        if entry is None:
            errors.append(f"no longer declared: {item}")
            continue
        entry["used"] += count
        if entry["now"] and not after[entry["now"]]:
            errors.append(
                f"{entry['where']}: [[surface]] `{item}` is declared to become "
                f"`{entry['now']}`, which nothing declares"
            )
    return errors


def shorten(text, limit=300):
    return text if len(text) <= limit else text[: limit - 1] + "…"


# --------------------------------------------------------------------------
# Tests no pull request runs
# --------------------------------------------------------------------------

FUNCTION_PREFIX = {"pub", "async", "unsafe", "(", ")", "crate", "super"}


def tests_in(source):
    """The names of the `#[test]` functions a file spells out."""
    if "test" not in source:
        return []
    tokens = tokenize(source)
    found = []
    index = 0
    while index < len(tokens):
        if tokens[index : index + 2] != ["#", "["]:
            index += 1
            continue
        is_test = False
        while tokens[index : index + 2] == ["#", "["]:
            end = closer(tokens, index + 1)
            path = [token for token in tokens[index + 2 : end] if token != "::"]
            path = path[: path.index("(")] if "(" in path else path
            is_test |= path[-1:] == ["test"]
            index = end + 1
        while is_test and index < len(tokens) and tokens[index] in FUNCTION_PREFIX:
            index += 1
        # A name followed by anything else is a macro's, pasted from parts.
        if (
            is_test
            and tokens[index : index + 1] == ["fn"]
            and tokens[index + 2 : index + 3] in (["("], ["<"])
        ):
            found.append(tokens[index + 1])
    return found


def missing_source_tests(tree, baseline, declared):
    present = set()
    if baseline.source_only:
        for name in tree.files():
            if name.endswith(".rs"):
                present.update(tests_in(tree.read(name) or ""))
    errors = []
    for test in sorted(baseline.source_only):
        now = declared.test(test, frozenset())
        if now is not None and now[0].rsplit("::", 1)[-1] not in present:
            errors.append(f"{test}: no longer in the tree (no pull request runs it)")
    return errors


# --------------------------------------------------------------------------
# The matrix
# --------------------------------------------------------------------------


# What the column of the second runtime shows for each answer.
ON_MOONPOOL = {
    "runtimes": "played",
    "simulations": "simulated",
    "core": "core",
    "one_runtime": "no",
}


class Behaviour:
    def __init__(self, where, item):
        answers = [key for key in ON_MOONPOOL if key in item]
        unknown = set(item) - {"name", "tests", "fuzz", "gap", *answers}
        if unknown or not item.get("name") or "tests" not in item:
            raise ParityError(
                f"{where}: a [[behaviour]] takes `name`, `tests`, and optionally `fuzz`, "
                f"`gap` and what it does on both runtimes; got {', '.join(sorted(item))}"
            )
        if len(answers) > 1 or any(not item[key] for key in answers):
            raise ParityError(
                f"{where}: « {item['name']} » takes one of `runtimes`, `simulations`, `core` "
                "and `one_runtime`, and says something with it"
            )
        self.where = where
        self.name = item["name"]
        self.tests = item["tests"]
        self.patterns = [pattern(text) for text in self.tests]
        self.fuzz = item.get("fuzz", [])
        self.gap = item.get("gap", "")
        self.runtimes = item.get("runtimes", [])
        self.simulations = item.get("simulations", [])
        self.one_runtime = item.get("one_runtime", "")
        # What the column of the second runtime shows, "" when nothing answers.
        self.on_moonpool = ON_MOONPOOL[answers[0]] if answers else ""


def load_behaviours(directory):
    """Read the families in file name order: [(family, note, [Behaviour])]."""
    families = []
    for path in sorted(Path(directory).glob("*.toml")):
        document = read_toml(path)
        if not document.get("family") or not document.get("behaviour"):
            raise ParityError(f"{path}: needs `family` and at least one [[behaviour]]")
        families.append(
            (
                document["family"],
                document.get("note", "").strip(),
                [Behaviour(path.name, item) for item in document["behaviour"]],
            )
        )
    return families


def check_behaviours(tree, baseline, families):
    errors = []
    unclaimed = set(baseline.all_layers())
    known = sorted(unclaimed)
    targets = {
        Path(name).stem
        for name in tree.files()
        if re.search(r"/fuzz_targets/\w+\.rs$", name)
    }
    names = collections.Counter(
        (family, behaviour.name) for family, _, items in families for behaviour in items
    )
    errors += [
        f"{family}: two behaviours are called « {name} »"
        for (family, name), count in names.items()
        if count > 1
    ]
    for _, _, items in families:
        for behaviour in items:
            for text, compiled in zip(behaviour.tests, behaviour.patterns):
                matched = [test for test in known if compiled.fullmatch(test)]
                if not matched:
                    errors.append(
                        f"{behaviour.where}: `{text}` matches no test of the initial state"
                    )
                unclaimed.difference_update(matched)
            for name in behaviour.fuzz:
                if name not in targets:
                    errors.append(f"{behaviour.where}: no fuzz target is called `{name}`")
            if not behaviour.tests and not behaviour.gap:
                errors.append(
                    f"{behaviour.where}: « {behaviour.name} » names no test; say why in `gap`"
                )
    if unclaimed:
        errors.append(
            f"{len(unclaimed)} tests of the initial state belong to no behaviour:\n"
            + "\n".join(f"      {test}" for test in sorted(unclaimed)[:40])
            + ("\n      …" if len(unclaimed) > 40 else "")
        )
    return errors + check_runtimes(tree, families)


def check_runtimes(tree, families):
    """Whether what the families say of the second runtime is complete and true."""
    errors = []
    unnamed = {
        name
        for path in tree.files()
        if path.startswith(CONVERSATIONS) and path.endswith(".rs")
        for name in CONVERSATION.findall(tree.read(path) or "")
    }
    known = frozenset(unnamed)
    simulated = {
        path.removeprefix(SIMULATIONS).removesuffix(".rs")
        for path in tree.files()
        if path.startswith(SIMULATIONS) and path.endswith(".rs")
    }
    for _, _, items in families:
        answers = any(behaviour.on_moonpool for behaviour in items)
        for behaviour in items:
            if answers and not behaviour.on_moonpool:
                errors.append(
                    f"{behaviour.where}: « {behaviour.name} » does not say whether it holds on "
                    "both runtimes, unlike its family: add `runtimes`, `simulations`, `core` or "
                    "`one_runtime`"
                )
            for name in behaviour.runtimes:
                if name not in known:
                    errors.append(
                        f"{behaviour.where}: no conversation of {CONVERSATIONS} is called `{name}`"
                    )
            unnamed.difference_update(behaviour.runtimes)
            errors += [
                f"{behaviour.where}: no simulation of {SIMULATIONS} is called `{name}`"
                for name in behaviour.simulations
                if name not in simulated
            ]
    errors += [
        f"{CONVERSATIONS}: no behaviour names the conversation `{name}` in its `runtimes`"
        for name in sorted(unnamed)
    ]
    return errors


def count_layers(behaviour, layers):
    counts = collections.Counter()
    for test, layer in layers.items():
        if any(compiled.fullmatch(test) for compiled in behaviour.patterns):
            counts[layer] += 1
    return counts


def render_matrix(baseline, families):
    layers = baseline.all_layers()
    totals = collections.Counter(layers.values())
    lines = [
        "# Parity matrix",
        "",
        "<!-- Generated by `python3 .github/scripts/check_parity.py matrix --write` from"
        " `ci/parity/`. Do not edit. -->",
        "",
        "What Sōzu did before its crates were put under simulation and before its HTTP code",
        f"moved into `kawa`, at commit `{baseline.commit[:12]}`, and which tests prove it. Every step",
        "of those works is compared with this state, never with the step before, and none may",
        "lose a line of it. [`testing.md`](testing.md#parity-with-the-initial-state) explains the",
        "check and how to declare a change.",
        "",
        "Each column counts the tests of the initial state that prove a behaviour. *Unit* holds",
        "the tests that run inside a crate, *e2e* the ones that start workers or the real `sozu`",
        "binary, *simulation* the moonpool harnesses. A test may prove several behaviours. The",
        "patterns below a behaviour name its tests as `<test binary>::<path>`.",
        "",
        "*Moonpool* says whether a behaviour holds on the second runtime of a worker, beside mio.",
        "*Played*: the conversations it names go the same way on both, down to the counters of the",
        "worker (`crates/testing/differential/tests/conversations/`). *Simulated*: the simulations it",
        "names show it, with the main process and its workers on Moonpool (`crates/testing/sim/tests/`).",
        "*Core*: the runtime has no part in it, since the same code decides once the bytes are there.",
        "*No*: Moonpool cannot play it, or not yet, and the behaviour says why. A family with nothing in",
        "this column waits for its step of the second runtime.",
        "",
        "| Family | Behaviours | Unit | E2E | Simulation | Without a test "
        "| Moonpool: played | Simulated | Core | No |",
        "|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|",
    ]
    body = []
    on_moonpool = collections.Counter()
    for family, note, items in families:
        family_tests = {layer: set() for layer in LAYERS}
        answers = collections.Counter(
            behaviour.on_moonpool for behaviour in items if behaviour.on_moonpool
        )
        on_moonpool.update(answers)
        rows = []
        for behaviour in items:
            counts = count_layers(behaviour, layers)
            for test, layer in layers.items():
                if any(compiled.fullmatch(test) for compiled in behaviour.patterns):
                    family_tests[layer].add(test)
            evidence = [f"`{text}`" for text in behaviour.tests]
            evidence += [f"fuzz `{name}`" for name in behaviour.fuzz]
            if behaviour.gap:
                evidence.append(f"**Gap:** {behaviour.gap}")
            if behaviour.runtimes:
                # Without backquotes: `check_doc_citations.py` would look for a test of that name.
                evidence.append(f"On both runtimes: {', '.join(behaviour.runtimes)}")
            if behaviour.simulations:
                evidence.append(f"On Moonpool: {', '.join(behaviour.simulations)}")
            if behaviour.one_runtime:
                evidence.append(f"**On mio only:** {behaviour.one_runtime}")
            cells = [
                behaviour.name + "<br>" + "<br>".join(f"<sub>{item}</sub>" for item in evidence),
                *(str(counts[layer] or "") for layer in LAYERS),
                str(len(behaviour.fuzz) or ""),
                *([behaviour.on_moonpool] if answers else []),
            ]
            rows.append("| " + " | ".join(cell.replace("|", "\\|") for cell in cells) + " |")
        anchor = re.sub(r"[^\w\- ]", "", family.lower()).replace(" ", "-")
        gaps = sum(1 for behaviour in items if not behaviour.tests)
        lines.append(
            f"| [{family}](#{anchor}) | {len(items)} | "
            + " | ".join(str(len(family_tests[layer]) or "") for layer in LAYERS)
            + f" | {gaps or ''} | "
            + " | ".join(str(answers[answer] or "") for answer in ON_MOONPOOL.values())
            + " |"
        )
        body += ["", f"## {family}", ""]
        if note:
            body += [note, ""]
        columns = ["Unit", "E2E", "Simulation", "Fuzz", *(["Moonpool"] if answers else [])]
        body += [f"| Behaviour | {' | '.join(columns)} |", "|---" + "|--:" * len(columns) + "|"]
        body += rows
    lines.append(
        f"| **Distinct tests** | {sum(len(items) for _, _, items in families)} | "
        + " | ".join(str(totals[layer]) for layer in LAYERS)
        + " | | "
        + " | ".join(str(on_moonpool[answer]) for answer in ON_MOONPOOL.values())
        + " |"
    )
    return "\n".join(lines + body) + "\n"


# --------------------------------------------------------------------------
# Commands
# --------------------------------------------------------------------------


class Paths:
    def __init__(self, root):
        self.root = Path(root)
        self.baseline = self.root / "ci/parity/baseline.txt"
        self.declared = self.root / "ci/parity/declared"
        self.behaviours = self.root / "ci/parity/behaviours"
        self.matrix = self.root / "doc/parity-matrix.md"


def layer_rule(tree):
    """How a test binary of the working tree is classified."""
    layers = {"sozu_e2e": "e2e"}
    for name in tree.files():
        match = re.fullmatch(r"crates/(bin|testing/sim)/tests/(\w+)\.rs", name)
        if match:
            layers[match[2]] = "e2e" if match[1] == "bin" else "simulation"
    return lambda target: layers.get(target, "unit")


def path_layer(path):
    if path.startswith("crates/testing/sim/"):
        return "simulation"
    if path.startswith(("crates/testing/e2e/", "crates/bin/tests/")):
        return "e2e"
    return "unit"


def command_source(paths, arguments):
    tree = Tree(paths.root)
    baseline = Baseline.load(paths.baseline)
    declared = Declared.load(paths.declared)
    errors = []
    if arguments.base:
        name = paths.baseline.relative_to(paths.root).as_posix()
        frozen = tree.show(arguments.base, name)
        if frozen is not None and frozen != tree.read(name):
            errors.append(
                f"{name} changed. It is the initial state: write the change in "
                "`ci/parity/declared/` instead"
            )
    errors += compare_sources(tree, baseline, declared)
    errors += missing_source_tests(tree, baseline, declared)
    for test, (_, jobs) in baseline.tests.items():
        declared.test(test, jobs)
    errors += declared.unused("moved", "removed")
    families = load_behaviours(paths.behaviours)
    errors += check_behaviours(tree, baseline, families)
    if (tree.read("doc/parity-matrix.md") or "") != render_matrix(baseline, families):
        errors.append(
            "doc/parity-matrix.md is stale: run "
            "`python3 .github/scripts/check_parity.py matrix --write`"
        )
    return errors, (
        f"the tree keeps every verdict, every surface and every behaviour of {baseline.commit[:12]}"
    )


def command_tests(paths, arguments):
    baseline = Baseline.load(paths.baseline)
    declared = Declared.load(paths.declared)
    prefix = arguments.workflow + "/"
    wanted = set()
    for test, (_, jobs) in baseline.tests.items():
        now = declared.test(test, jobs)
        if now is not None:
            wanted.update(job[len(prefix) :] for job in now[1] if job.startswith(prefix))
    if not wanted:
        raise ParityError(f"no test of the initial state ran in the workflow {prefix[:-1]!r}")
    results = fetch_jobs(arguments.repo, arguments.run_id, wanted.__contains__)
    if not results:
        raise ParityError(f"no job of the initial state ran in the run {arguments.run_id}")
    left_out = sorted(wanted - set(results)) if arguments.short else []
    errors = compare_tests(baseline, declared, results, arguments.workflow, arguments.short)
    summary = render_summary(
        paths, baseline, declared, results, arguments.workflow, errors, left_out
    )
    if arguments.summary:
        with open(arguments.summary, "a", encoding="utf-8") as file:
            file.write(summary)
    ran = set().union(*(result.passed for result in results.values()))
    return errors, (
        f"{len(ran)} tests pass in the {len(results)} jobs of {arguments.workflow}, and none of "
        f"the initial state is missing"
        + (f" there; a full run also has {', '.join(left_out)}" if left_out else "")
    )


def render_summary(paths, baseline, declared, results, workflow, errors, left_out):
    """The matrix of this run next to the initial one, for the job summary."""
    rule = layer_rule(Tree(paths.root))
    current = {}
    for result in results.values():
        for test in result.passed:
            current[test] = rule(test.split("::", 1)[0])
    prefix = workflow + "/"
    initial = {
        test: layer
        for test, (layer, jobs) in baseline.tests.items()
        if any(job.startswith(prefix) and job[len(prefix) :] not in left_out for job in jobs)
    }
    # A declared move keeps a test in its behaviour under its new name.
    origin = {}
    for test, (_, jobs) in baseline.tests.items():
        now = declared.test(test, jobs)
        if now is not None:
            origin.setdefault(now[0], test)
    lines = [
        f"## Parity with `{baseline.commit[:12]}`: {workflow}",
        "",
        f"**{len(errors)} losses**" if errors else "**No loss.**",
        *(["", f"A short run: {', '.join(left_out)} wait for a full one."] if left_out else []),
        "",
        "| Family | Unit | E2E | Simulation |",
        "|---|--:|--:|--:|",
    ]

    def counts(tests, compiled, names):
        found = collections.Counter()
        for test, layer in tests.items():
            if any(one.fullmatch(name) for one in compiled for name in names(test)):
                found[layer] += 1
        return found

    for family, _, items in load_behaviours(paths.behaviours):
        compiled = [one for behaviour in items for one in behaviour.patterns]
        before = counts(initial, compiled, lambda test: (test,))
        now = counts(current, compiled, lambda test: (test, origin.get(test, test)))
        if before or now:
            cells = [
                f"{before[layer]} → {now[layer]}" if before[layer] or now[layer] else ""
                for layer in LAYERS
            ]
            lines.append(f"| {family} | {' | '.join(cells)} |")
    changes = [
        f"- {kind}: `{shorten(entry.get('text') or entry[declared.KINDS[kind][0][0]], 120)}`"
        f" ({entry['reason'].rstrip('.')}{'; agreed: ' + entry['agreed'] if 'agreed' in entry else ''})"
        for kind, entries in declared.entries.items()
        for entry in entries
    ]
    if changes:
        lines += ["", f"### {len(changes)} declared changes", "", *changes]
    if errors:
        lines += ["", "### Losses", "", *(f"- {error}" for error in errors[:200])]
    return "\n".join(lines) + "\n"


def command_matrix(paths, arguments):
    baseline = Baseline.load(paths.baseline)
    families = load_behaviours(paths.behaviours)
    if arguments.write:
        paths.matrix.write_text(render_matrix(baseline, families), encoding="utf-8")
    return check_behaviours(Tree(paths.root), baseline, families), "the matrix is complete"


def command_record(paths, arguments):
    if paths.baseline.exists():
        raise ParityError(f"{paths.baseline} exists and is frozen; nothing to record")
    tree = Tree(paths.root)
    rule = layer_rule(tree)
    baseline = Baseline()
    baseline.commit = tree.git("rev-parse", "HEAD").decode().strip()
    where = collections.defaultdict(set)
    for run in arguments.run:
        workflow, _, run_id = run.rpartition("=")
        answer = json.loads(gh_api(f"repos/{arguments.repo}/actions/runs/{run_id}"))
        if answer["head_sha"] != baseline.commit:
            raise ParityError(f"run {run_id} is about {answer['head_sha']}, not {baseline.commit}")
        baseline.runs[workflow] = run_id
        results = fetch_jobs(
            arguments.repo, run_id, lambda name: not MOVING_JOBS.search(name)
        )
        for name, result in results.items():
            # A job that proves no test is a build, a lint or a benchmark.
            if not (result.passed or result.failed):
                continue
            if result.conclusion != "success" or result.problems or result.failed:
                raise ParityError(
                    f"{workflow}/{name}: {result.conclusion}: {result.problems or result.failed}"
                )
            for test in result.passed:
                where[test].add(f"{workflow}/{name}")
    for test, jobs in where.items():
        baseline.tests[test] = (rule(test.split("::", 1)[0]), frozenset(jobs))
    ran = {test.rsplit("::", 1)[-1] for test in where}
    for name in tree.files():
        if name.endswith(".rs"):
            for test in tests_in(tree.read(name) or ""):
                if test not in ran:
                    baseline.source_only[f"{name}::{test}"] = path_layer(name)
    paths.baseline.parent.mkdir(parents=True, exist_ok=True)
    paths.baseline.write_text(baseline.render(), encoding="utf-8")
    return [], f"recorded {len(baseline.tests)} tests of {baseline.commit[:12]}"


COMMANDS = {
    "source": command_source,
    "tests": command_tests,
    "matrix": command_matrix,
    "record": command_record,
}


def main(argv=None):
    parser = argparse.ArgumentParser(description="Compare Sōzu with its initial state.")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--root", default=Path(__file__).resolve().parents[2])
    commands = parser.add_subparsers(dest="command")
    source = commands.add_parser("source", help="verdicts, surfaces and matrix")
    source.add_argument("--base", help="revision whose initial state must be unchanged")
    tests = commands.add_parser("tests", help="tests, from the logs of a workflow run")
    tests.add_argument("--workflow", required=True)
    tests.add_argument("--run-id", required=True)
    tests.add_argument("--repo", required=True)
    tests.add_argument("--summary", help="file to append a Markdown summary to")
    tests.add_argument(
        "--short", action="store_true", help="the run leaves out jobs of the initial state"
    )
    matrix = commands.add_parser("matrix", help="check or write doc/parity-matrix.md")
    matrix.add_argument("--write", action="store_true")
    record = commands.add_parser("record", help="write the initial state, once")
    record.add_argument("--repo", required=True)
    record.add_argument("--run", action="append", required=True, metavar="WORKFLOW=ID")
    arguments = parser.parse_args(argv)
    if arguments.self_test:
        return self_test()
    if not arguments.command:
        parser.error("name a command, or --self-test")
    try:
        errors, success = COMMANDS[arguments.command](Paths(arguments.root), arguments)
    except ParityError as error:
        print(f"::error::parity: {error}")
        return 2
    if errors:
        print(f"{len(errors)} differences with the initial state:")
        for error in errors:
            print(f"  - {error}")
        print("::error::parity lost; `doc/testing.md` explains how to declare a change")
        return 1
    print(f"OK: {success}.")
    return 0


# --------------------------------------------------------------------------
# Self-test
# --------------------------------------------------------------------------

STAMP = "2026-12-23T20:42:25.1095687Z "
HASH = "-0123456789abcdef"


def log_of(*lines):
    return "\n".join(STAMP + line for line in lines)


def fixture_log(extra=()):
    """The shapes a CI log takes, one step per shape."""
    return log_of(
        "##[group]Run cargo test --verbose",
        STEP_ECHO + "cargo test --verbose\x1b[0m",
        "\x1b[1m\x1b[92m     Running\x1b[0m `/usr/bin/rustc --extern a=/t/deps/liba" + HASH + ".rlib`",
        "\x1b[1m\x1b[92m     Running\x1b[0m `/w/target/debug/deps/unit" + HASH + " --skip slow`",
        "",
        "running 4 tests",
        "test a::kept ... ok",
        "test a::panics - should panic ... ok",
        # A test that prints before libtest reports it.
        "test a::talks ... listening on 127.0.0.1:20000",
        "ok",
        "test a::waits ... ignored, needs a kernel",
        # The next binary is announced on stderr before this run's last line.
        "     Running tests/two.rs (target/debug/deps/two" + HASH + ")",
        "",
        "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0s",
        "",
        "running 2 tests",
        # A test that runs its own binary again.
        "running 1 test",
        "test child ... ok",
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0s",
        "test child ... ok",
        "test parent ... ok",
        "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0s",
        "   Doc-tests unit",
        "     Running `/usr/bin/rustdoc --test src/lib.rs --extern a=/t/deps/liba" + HASH + ".rlib`",
        "running 2 tests",
        "test src/lib.rs - a::kept (line 12) ... ok",
        "test src/lib.rs - a::kept (line 40) - compile ... ok",
        "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0s",
        "##[group]Run started by path",
        STEP_ECHO + 'n=$("$BY_PATH_E2E_EXE" --list)\x1b[0m',
        STEP_ECHO + 'sudo unshare -- "$BY_PATH_E2E_EXE" --ignored\x1b[0m',
        "running 1 test",
        "test needs_a_namespace ... ok",
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0s",
        *extra,
    )


FIXTURE_TESTS = {
    "unit::a::kept",
    "unit::a::panics",
    "unit::a::talks",
    "two::child",
    "two::parent",
    "doc:unit::src/lib.rs - a::kept",
    "doc:unit::src/lib.rs - a::kept #2",
    "by_path_e2e::needs_a_namespace",
}

FIXTURE_RUST = """
//! assert!(in_a_comment);
#[cfg(test)]
mod tests {
    /* assert!(also /* nested */ in_a_comment); */
    #[test]
    fn unit<'a>() {
        let text = r#"assert!("in a string"); }"#;
        assert_eq!(super::parser::parse('{', b'\\'', text), Ok(Kind::Data), "message {}", 1);
        assert!(matches!(x, Some(_)));
        let error = parse("x").expect_err("must fail");
    }
    #[test]
    #[should_panic(expected = "too long")]
    fn panics() { build(); }
    fn try_it() -> State {
        let mut ok = true;
        if status != 200 { ok = false; }
        let stopped = worker.stop();
        match read() { Some(_) => {} None => return State::Fail }
        if ok && stopped && n == 1 { State::Success } else { State::Fail }
    }
}
"""

FIXTURE_VERDICTS = [
    "assert_eq!(parse('{',b'\\'',text), Ok(Kind::Data))",
    "assert!(matches!(x,Some(_)))",
    'let error=parse("x").unwrap_err()',
    'should_panic(expected="too long")',
    "fails in None=>return",
    "fails unless ok&&stopped&&n==1",
    "ok = true",
    "ok = false if status!=200",
    "stopped = worker.stop()",
]

FIXTURE_SURFACES = {
    "crates/command/src/command.proto": (
        """
        // message Gone { required int32 x = 1; }
        message Cluster {
          required string id = 1;
          optional bool sticky = 2 [default = false];
          oneof kind { Tcp tcp = 3; }
          enum Mode { A = 0; }
          map<string, string> tags = 4;
        }
        """,
        [
            "proto Cluster.id = 1 required string",
            "proto Cluster.sticky = 2 optional bool",
            "proto Cluster.tcp = 3 Tcp",
            "proto Cluster.Mode.A = 0",
            "proto Cluster.tags = 4 map<string,string>",
        ],
    ),
    "crates/proto/src/metrics/names.rs": (
        """
        pub const SENT: &str = "http.sent";
        pub const LOST: &str = "http.lost";
        pub const ALL: [&str; 2] = [SENT, LOST];
        """,
        ["metric http.sent", "metric http.lost"],
    ),
    "crates/command/src/config.rs": (
        """
        pub const DEFAULT_LIST: [&str; 2] = [
            "h2", // a comment; with a semicolon
            "http/1.1",
        ];
        pub const DEFAULT_SLICE: &[&str] = &["a;b"];
        pub const DEFAULT_PAIR: ([u8; 2], Option<[u8; 1]>) = ([1, 2], None);
        pub const DEFAULT_BLOCK: [u8; { 1 + 1 }] = { let one = 1; [one; 2] };
        pub const DEFAULT_NAMED: [u32; 2] = [limits::LOW, Self::HIGH];
        impl Limits { const DEFAULT_OWN: [u8; 1] = [7]; }
        """,
        [
            'default DEFAULT_LIST = ["h2","http/1.1"]',
            'default DEFAULT_SLICE = &["a;b"]',
            "default DEFAULT_PAIR = ([1,2],None)",
            "default DEFAULT_BLOCK = {let one=1;[one;2]}",
            "default DEFAULT_NAMED = [LOW,Self::HIGH]",
            "default DEFAULT_OWN = [7]",
        ],
    ),
    "crates/lib/Cargo.toml": (
        '[package]\nname = "sozu-lib"\n[features]\nsplice = []\n',
        ["feature sozu-lib/splice"],
    ),
    "crates/testing/fuzz/fuzz_targets/fuzz_x.rs": ("", ["fuzz fuzz_x"]),
    "crates/testing/e2e/src/mock.rs": ("const DEFAULT_X: u8 = 1;", []),
    "crates/bin/src/cli.rs": (
        """
        pub const DEFAULT_SIZE: usize = 4 * 1024;
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct File {
            /// Doc.
            #[serde(default, rename = "buffer-size")]
            pub buffer: Option<HashMap<String, u8>>,
            pub(crate) other: u8,
        }
        #[derive(clap::Subcommand)]
        enum Cmd {
            #[clap(name = "add", about = "changes freely")]
            Add { #[clap(short = 'i', long, help = "too", default_value = "a,b")] id: String },
            Stop,
        }
        fn f() { count!("load.skipped", 1); }
        """,
        [
            "default DEFAULT_SIZE = 4*1024",
            "serde File deny_unknown_fields",
            'serde File.buffer rename="buffer-size"',
            "serde File.other",
            "cli Cmd",
            'cli Cmd::Add name="add"',
            "cli Cmd::Add.id short='i' long default_value=\"a,b\"",
            "cli Cmd::Stop",
            "metric load.skipped",
        ],
    ),
}


def self_test():
    """Prove that each kind of loss is reported, and that a move is not one."""
    failures = []

    def expect(what, got, want):
        if got != want:
            failures.append(f"{what}\n    expected {want!r}\n    got      {got!r}")

    # Logs.
    job = JobResult.from_log(fixture_log())
    expect("every test of the log is read once", job.passed, FIXTURE_TESTS)
    expect("an ignored test is known as such", job.ignored, {"unit::a::waits"})
    expect("a readable log has no problem", (job.problems, +job.unnamed), ([], {}))
    failed = JobResult.from_log(
        fixture_log(
            [
                "##[group]Run a failing step",
                "     Running tests/two.rs (target/debug/deps/two" + HASH + ")",
                "running 2 tests",
                "test parent ... panicking loudly",
                "test child ... ok",
                "failures:",
                "",
                "---- parent stdout ----",
                "    child",
                "failures:",
                "    parent",
                "",
                "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out;",
            ]
        ),
        "failure",
    )
    expect("a failure is read from the list libtest ends with", failed.failed, {"two::parent"})
    cut = JobResult.from_log(
        fixture_log(
            [
                "##[group]Run a binary that aborts",
                "     Running tests/two.rs (target/debug/deps/two" + HASH + ")",
                "running 2 tests",
                "test parent ... ok",
            ]
        )
    )
    expect("a run without totals is reported", len(cut.problems), 1)
    silent = JobResult.from_log(
        log_of("##[group]Run x", "     Running tests/two.rs (target/debug/deps/two" + HASH + ")")
    )
    expect("a binary announced without a run is reported", len(silent.problems), 1)
    example = JobResult.from_log(
        log_of(
            "##[group]Run an example that has tests",
            "     Running `/w/target/release/examples/shown" + HASH + "`",
            "running 1 test",
            "test reads_it ... ok",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;",
        )
    )
    expect(
        "the tests of an example are read",
        (example.passed, example.problems),
        ({"shown::reads_it"}, []),
    )
    apart = JobResult.from_log(
        log_of(
            "##[group]Run the documentation of two crates",
            "   Doc-tests one",
            "running 2 tests",
            "test one/src/lib.rs - (line 3) ... ignored",
            "test one/src/a.rs - a::kept (line 12) ... ok",
            "test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out;",
            # The next crate is announced before what `rustdoc` runs apart.
            "   Doc-tests two",
            "running 1 test",
            "test one/src/a.rs - a::kept (line 40) - compile fail ... ok",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;",
            "running 1 test",
            "test two/src/a.rs - a::kept (line 12) ... ok",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;",
        )
    )
    expect(
        "the examples that rustdoc runs apart are those of the same crate",
        (apart.passed, apart.ignored, apart.unnamed.total(), apart.problems),
        (
            {
                "doc:one::one/src/a.rs - a::kept",
                "doc:one::one/src/a.rs - a::kept #2",
                "doc:two::two/src/a.rs - a::kept",
            },
            {"doc:one::one/src/lib.rs -"},
            0,
            [],
        ),
    )

    # Tests against the initial state.
    where = frozenset({"CI/cell", "Other/cell"})
    baseline = Baseline()
    baseline.commit = "0" * 40
    baseline.tests = {test: ("unit", where) for test in FIXTURE_TESTS}

    def losses(result, *documents, workflow="CI", job="cell", short=False):
        return compare_tests(
            baseline,
            Declared([("d.toml", document) for document in documents]),
            {job: result} if result else {},
            workflow,
            short,
        )

    expect("the initial state has no loss against itself", losses(job), [])
    gone = JobResult.from_log(
        fixture_log().replace("running 4 tests", "running 3 tests")
        .replace("3 passed; 0 failed; 1 ignored", "2 passed; 0 failed; 1 ignored")
        .replace("test a::kept ... ok", "")
    )
    expect(
        "a test that disappears is a loss",
        losses(gone),
        ["unit::a::kept: does not run in CI/cell"],
    )
    broken = JobResult.from_log(fixture_log().replace("test a::kept ... ok", "tes a::kept ... ok"))
    expect("a name the log broke is proven by the totals", losses(broken), [])
    ignored = JobResult.from_log(
        fixture_log().replace("test a::kept ... ok", "test a::kept ... ignored")
        .replace("3 passed; 0 failed; 1 ignored", "2 passed; 0 failed; 2 ignored")
    )
    expect(
        "a new #[ignore] is a loss",
        losses(ignored),
        ["unit::a::kept: is ignored in CI/cell"],
    )
    expect(
        "a failure is a loss",
        losses(failed),
        ["two::parent: fails in CI/cell"],
    )
    expect(
        "a job that did not run proves nothing",
        losses(None),
        ["CI/cell: missing from this run, so 8 tests of the initial state are unproven"],
    )
    expect("a job that a short run leaves out is no loss", losses(None, short=True), [])
    expect(
        "a job that a short run has is held to the initial state",
        losses(gone, short=True),
        ["unit::a::kept: does not run in CI/cell"],
    )
    expect(
        "a job that a short run cancelled is not left out",
        losses(JobResult("cancelled"), short=True),
        ["CI/cell: cancelled, so 8 tests of the initial state are unproven"],
    )
    expect(
        "another workflow answers for its own jobs only",
        losses(job, workflow="Elsewhere"),
        [],
    )
    renamed = JobResult.from_log(fixture_log().replace("test a::", "test b::"))
    move = {"moved": [{"from": "unit::a::*", "to": "unit::b::*", "reason": "r"}]}
    expect("an undeclared move is a loss", len(losses(renamed)), 3)
    expect("a declared move is not", losses(renamed, move), [])
    expect("a declared move that did not happen is a loss", len(losses(job, move)), 3)
    move["moved"][0]["jobs"] = ["CI/elsewhere"]
    expect(
        "a move to another job is looked for there",
        losses(renamed, move),
        ["CI/elsewhere: missing from this run, so 3 tests of the initial state are unproven"],
    )
    removal = {"removed": [{"test": "unit::a::kept", "reason": "r", "agreed": "a"}]}
    expect("a declared removal is not a loss", losses(gone, removal), [])
    for what, document in {
        "a removal nobody agreed to": {"removed": [{"test": "t", "reason": "r"}]},
        "an empty reason": {"moved": [{"from": "a", "to": "b", "reason": ""}]},
        "an unknown key": {"moved": [{"from": "a", "to": "b", "reason": "r", "x": 1}]},
        "an unknown section": {"dropped": []},
    }.items():
        try:
            Declared([("d.toml", document)])
            failures.append(f"{what} is accepted in a declaration")
        except ParityError:
            pass
    stale = Declared([("d.toml", {"removed": [{"test": "no::such", "reason": "r", "agreed": "a"}]})])
    stale.test("unit::a::kept", where)
    expect("a declaration that matches nothing is reported", len(stale.unused("removed")), 1)
    reloaded = tempfile.NamedTemporaryFile("w", suffix=".txt", encoding="utf-8", delete=False)
    with reloaded as file:
        baseline.source_only = {"crates/a.rs::t": "simulation"}
        file.write(baseline.render())
    again = Baseline.load(reloaded.name)
    os.unlink(reloaded.name)
    expect(
        "the initial state reads back as it was written",
        (again.commit, again.tests, again.source_only),
        (baseline.commit, baseline.tests, baseline.source_only),
    )

    # Verdicts.
    def verdicts(source):
        return [verdict.text for verdict in verdicts_of("crates/a/src/b.rs", source)]

    expect("the verdicts of the fixture", verdicts(FIXTURE_RUST), FIXTURE_VERDICTS)

    def lost(old, new, document=None):
        declared = Declared([("d.toml", document)] if document else [])
        errors = compare_verdicts(
            verdicts_of("crates/a/src/b.rs", FIXTURE_RUST),
            verdicts_of("crates/c/src/d.rs", FIXTURE_RUST.replace(old, new)),
            declared,
        )
        return len(errors)

    for what, old, new, count in (
        ("a move to another file and module", "super::parser::parse", "crate::h2::parse", 0),
        ("another message", '"message {}", 1', '"other"', 0),
        ("another layout", "Ok(Kind::Data), ", "\n Ok( Kind::Data ),\n", 0),
        ("another expected value", "Ok(Kind::Data)", "Ok(Kind::Headers)", 1),
        ("another type of the same variant", "Kind::Data", "Other::Data", 1),
        ("an assertion removed", "assert!(matches!(x, Some(_)));", "", 1),
        ("an assertion commented out", "assert!(matches", "// assert!(matches", 1),
        ("a should_panic removed", '#[should_panic(expected = "too long")]', "", 1),
        ("an error no longer required", 'expect_err("must fail")', 'expect("works")', 1),
        ("a weaker failure condition", "ok && stopped && n == 1", "ok && stopped", 1),
        ("a boolean computed differently", "worker.stop()", "true", 1),
        ("a boolean forced on another condition", "status != 200", "status > 599", 1),
    ):
        expect(f"{what}: verdicts lost", lost(old, new), count)
    initial = "assert!(matches!(x,Some(_)))"
    agreed = {
        "was": next(
            verdict_id(verdict.function, verdict.text)
            for verdict in verdicts_of("crates/a/src/b.rs", FIXTURE_RUST)
            if verdict.text == initial
        ),
        "text": initial,
        "now": "",
        "reason": "r",
        "agreed": "a",
    }
    expect(
        "a declared verdict is not lost",
        lost("assert!(matches!(x, Some(_)));", "", {"verdict": [agreed]}),
        0,
    )
    expect(
        "a declared renaming applies to the initial verdicts",
        lost("parse(", "read(", {"renamed": [{"from": "parse(", "to": "read(", "reason": "r"}]}),
        0,
    )

    def compared(old, new, document=None, deleted=()):
        declared = Declared([("d.toml", document)] if document else [])
        errors = compare_verdicts(
            verdicts_of("old.rs", old),
            verdicts_of("new.rs", new),
            declared,
            set(re.findall(r"\bfn\s+(\w+)", new)),
            deleted,
        )
        return len(errors), len(declared.unused("verdict", "deleted"))

    old = "fn a() { assert!(x); assert!(x); }"
    twice = {"was": verdict_id("a", "assert!(x)"), "text": "assert!(x)", "now": ""}
    twice |= {"reason": "r", "agreed": "a"}
    gone = {"deleted": [{"file": "old.rs", "reason": "r", "agreed": "a"}]}
    for what, arguments, want in (
        ("a function moved", (old, old), (0, 0)),
        ("a function renamed", (old, old.replace("a()", "b()")), (0, 0)),
        ("a function split", (old, "fn b() { assert!(x); } fn c() { assert!(x); }"), (0, 0)),
        ("a loss that a new function repeats", (old, "fn a() { assert!(x); } fn n() { assert!(x); }"), (1, 0)),
        ("an emptied function another one repeats", (old, "fn a() {} fn n() { assert!(x); assert!(x); }"), (1, 0)),
        ("two losses declared once", (old, "fn a() {}", {"verdict": [twice]}), (1, 0)),
        ("two losses declared twice", (old, "fn a() {}", {"verdict": [{**twice, "count": 2}]}), (0, 0)),
        ("one loss declared twice", (old, "fn a() { assert!(x); }", {"verdict": [{**twice, "count": 2}]}), (0, 1)),
        ("a deleted file", (old, "", gone, {"old.rs"}), (0, 0)),
        ("a file declared deleted that is still there", (old, "", gone), (1, 1)),
    ):
        expect(f"{what}: losses and stale declarations", compared(*arguments), want)
    picture = "---\nsource: a.rs\nexpression: x\n---\nA B\n"
    expect(
        "a snapshot counts by its picture, not by its header",
        [
            verdicts_of("a__b.snap", text)[0].text == verdicts_of("a__b.snap", picture)[0].text
            for text in (picture.replace("a.rs", "b.rs"), picture.replace("A B", "A C"))
        ],
        [True, False],
    )

    # Surfaces.
    for path, (source, want) in FIXTURE_SURFACES.items():
        expect(f"the surfaces of {path}", surfaces_of(path, source), want)
    path = "crates/command/src/config.rs"
    config = FIXTURE_SURFACES[path][0]
    for what, old, new, count in (
        ("an element changed", '"h2"', '"h3"', 1),
        ("an element removed", '"http/1.1",', "", 1),
        ("the order changed", "[1, 2]", "[2, 1]", 1),
        ("a comment removed", '"h2", // a comment; with a semicolon', '"h2",', 0),
        ("another layout and no trailing comma", '"http/1.1",\n        ]', '"http/1.1"]', 0),
    ):
        states = [collections.Counter(surfaces_of(path, text)) for text in (config, config.replace(old, new))]
        expect(f"{what} in a default: surfaces lost", len(compare_surfaces(*states, Declared())), count)
    before = collections.Counter(["metric a", "metric b"])
    after = collections.Counter(["metric a", "metric c"])
    expect("a metric that disappears is a loss", len(compare_surfaces(before, after, Declared())), 1)
    for now, count in (("metric c", 0), ("", 0), ("metric d", 1)):
        change = {"was": "metric b", "now": now, "reason": "r", "agreed": "a"}
        declared = Declared([("d.toml", {"surface": [change]})])
        expect(
            f"a metric declared to become {now!r}",
            len(compare_surfaces(before, after, declared)),
            count,
        )

    failures += self_test_commands()
    if failures:
        print(f"{len(failures)} self-tests failed:")
        for failure in failures:
            print(f"  - {failure}")
        return 1
    print("OK: every kind of loss is reported, and a declared or silent move is not one.")
    return 0


def self_test_commands():
    """Run the script on a small repository, through its real exit codes."""
    failures = []
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        environment = {
            **os.environ,
            "PATH": f"{root / 'stub'}{os.pathsep}{os.environ['PATH']}",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_SYSTEM": os.devnull,
        }

        def write(name, text):
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            (root / name).write_text(text, encoding="utf-8")

        def git(*arguments):
            identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"]
            command = ["git", "-C", directory, *identity, *arguments]
            result = subprocess.run(command, check=True, capture_output=True, env=environment)
            return result.stdout.decode().strip()

        def run(what, code, needle, *arguments):
            command = [sys.executable, __file__, "--root", directory, *arguments]
            result = subprocess.run(command, capture_output=True, env=environment, check=False)
            output = (result.stdout + result.stderr).decode()
            if result.returncode != code or needle not in output:
                failures.append(
                    f"{what}\n    expected exit {code} and {needle!r}\n"
                    f"    got exit {result.returncode}: {output}"
                )

        source = "crates/a/src/lib.rs"
        write(source, FIXTURE_RUST)
        config = 'pub const DEFAULT_LIST: [&str; 2] = ["a", "b"];\n'
        write("crates/a/src/config.rs", config)
        write("crates/a/tests/nightly.rs", "#[test]\nfn only_nightly() {}\n")
        git("init", "-q")
        git("add", "-A")
        git("commit", "-q", "--no-gpg-sign", "-m", "initial")
        commit = git("rev-parse", "HEAD")
        jobs = {"jobs": []}
        for number, (name, conclusion) in enumerate(
            (("cell", "success"), ("nightly", "failure"), ("skipped", "skipped")), 1
        ):
            jobs["jobs"].append(
                {
                    "id": number,
                    "name": name,
                    "status": "completed",
                    "conclusion": conclusion,
                    "run_attempt": 1,
                }
            )
        write("stub/run", json.dumps({"head_sha": commit}))
        write("stub/jobs", json.dumps(jobs))
        write("stub/log", fixture_log())

        def stub_gh(flag):
            """A `gh` that prints a log when given `flag`, or that knows no flag at all."""
            write(
                "stub/gh",
                "#!/bin/sh\n"
                'case "$*" in\n'
                f'"api --help") echo "{flag}" ;;\n'
                f'"api {flag + " " if flag else ""}repos/"*/logs) cat "{root}/stub/log" ;;\n'
                f'"api "*"repos/"*/logs) echo "refused: $*" >&2; exit 1 ;;\n'
                f'"api "*"repos/"*/jobs*) cat "{root}/stub/late" 2>/dev/null || cat "{root}/stub/jobs"\n'
                f'rm -f "{root}/stub/late" ;;\n'
                f'*) cat "{root}/stub/run" ;;\n'
                "esac\n",
            )
            (root / "stub/gh").chmod(0o755)

        stub_gh("--allow-escape-sequences")
        write(".gitignore", "stub/\n")
        write("doc/parity-matrix.md", "")
        write(
            "ci/parity/behaviours/a.toml",
            'family = "A"\n[[behaviour]]\nname = "Works"\ntests = ["unit::*", "two::*", '
            '"doc:unit::*", "crates/*"]\n',
        )
        on_github = ("--repo", "o/r")
        tests = ("tests", *on_github, "--workflow", "CI", "--run-id", "1")
        run("the initial state is recorded", 0, "recorded 8 tests", "record", *on_github, "--run", "CI=1")
        run("it is recorded once", 2, "is frozen", "record", *on_github, "--run", "CI=1")
        run("a test in no behaviour is reported", 1, "belong to no behaviour", "source")
        behaviours = root / "ci/parity/behaviours/a.toml"
        text = behaviours.read_text(encoding="utf-8")
        behaviours.write_text(text.replace('"unit::*"', '"unit::*", "by_path*"'), encoding="utf-8")
        run("a stale document is reported", 1, "is stale", "source")
        run("the document is written", 0, "OK", "matrix", "--write")
        git("add", "-A")
        git("commit", "-q", "--no-gpg-sign", "-m", "parity")
        base = git("rev-parse", "HEAD")
        run("an unchanged tree passes", 0, "keeps every verdict", "source", "--base", base)
        text = behaviours.read_text(encoding="utf-8")
        talks = f"{CONVERSATIONS}a.rs"
        write(talks, 'http(\n    "a_tunnel",\n    vec![client(0).sends("hello")],\n)')
        write(f"{SIMULATIONS}a_walk.rs", "")
        second = '\n[[behaviour]]\nname = "Fails"\ntests = []\ngap = "none"\n'
        for what, code, needle, answer, other in (
            ("a conversation nobody names is reported", 1, "names the conversation `a_tunnel`", "", ""),
            ("a conversation that is named is played", 0, "OK", 'runtimes = ["a_tunnel"]', "core = true"),
            ("a reason answers too", 0, "OK", 'runtimes = ["a_tunnel"]', 'one_runtime = "why"'),
            ("a family answers for all or for none", 1, "« Fails » does not say", 'runtimes = ["a_tunnel"]', ""),
            ("a conversation that is not there is reported", 1, "is called `hello`", 'runtimes = ["a_tunnel", "hello"]', "core = true"),
            ("a simulation answers too", 0, "OK", 'runtimes = ["a_tunnel"]', 'simulations = ["a_walk"]'),
            ("a simulation that is not there is reported", 1, "is called `a_run`", 'runtimes = ["a_tunnel"]', 'simulations = ["a_run"]'),
            ("two answers contradict each other", 2, "takes one of", 'runtimes = ["a_tunnel"]\ncore = true', "core = true"),
            ("an answer says something", 2, "takes one of", 'runtimes = ["a_tunnel"]', 'one_runtime = ""'),
        ):
            behaviours.write_text(f"{text}{answer}\n{second}{other}\n", encoding="utf-8")
            run(what, code, needle, "matrix", "--write")
        git("checkout", "-q", "--", "ci", "doc")
        (root / talks).unlink()
        (root / f"{SIMULATIONS}a_walk.rs").unlink()
        run("an unchanged run passes", 0, "8 tests pass", *tests)
        run("an unchanged short run passes", 0, "8 tests pass", *tests, "--short")
        running = {**jobs["jobs"][0], "status": "in_progress", "conclusion": None}
        write("stub/late", json.dumps({"jobs": [running]}))
        run("a job that GitHub still lists as running is asked again", 0, "8 tests pass", *tests)
        write("stub/jobs", json.dumps({"jobs": []}))
        run("a short run with none of the jobs proves nothing", 2, "no job of", *tests, "--short")
        write("stub/jobs", json.dumps(jobs))
        stub_gh("")
        run("an older gh is not given a flag it rejects", 0, "8 tests pass", *tests)
        write("stub/log", fixture_log().replace("test a::kept ... ok", "test a::gone ... ok"))
        run("a lost test fails", 1, "unit::a::kept: does not run in CI/cell", *tests)
        write(source, FIXTURE_RUST.replace("Kind::Data", "Kind::Headers"))
        run("a changed assertion fails", 1, "[[verdict]]", "source")
        write(source, FIXTURE_RUST)
        write("crates/a/src/config.rs", config.replace('"b"', '"c"'))
        run("a changed list of defaults fails", 1, 'DEFAULT_LIST = ["a","b"]', "source")
        write("crates/a/src/config.rs", config)
        write("stub/log", fixture_log())
        (root / source).unlink()
        everything = [
            f'[[deleted]]\nfile = "{source}"',
            f'[[removed]]\ntest = "{source}::unit"',
            '[[removed]]\ntest = "unit::a::kept"',
            '[[verdict]]\nwas = "0"\ntext = "t"\nnow = ""',
            '[[surface]]\nwas = "metric a"\nnow = ""',
        ]
        block = '\nreason = "r"\nagreed = "somebody"\n'
        write("ci/parity/declared/1-x.toml", everything[0] + block)
        run("a deleted file does not excuse its tests", 1, "::unit: no longer in the tree", "source")
        write("ci/parity/declared/1-x.toml", block.join(everything[:2]) + block)
        run("a deleted file is declared once", 0, "keeps every verdict", "source")
        write("ci/parity/declared/1-x.toml", block.join(everything) + block)
        run("the summary shows every kind of declaration", 0, "none of the initial", *tests)
        (root / "ci/parity/declared/1-x.toml").unlink()
        write(source, FIXTURE_RUST)
        write("crates/a/tests/nightly.rs", "")
        run("a test only a schedule runs is followed too", 1, "only_nightly", "source")
        git("checkout", "-q", "--", "crates")
        write("ci/parity/baseline.txt", (root / "ci/parity/baseline.txt").read_text() + "x\n")
        run("the initial state is frozen", 1, "It is the initial state", "source", "--base", base)
    return failures


if __name__ == "__main__":
    sys.exit(main())
