#!/usr/bin/env python3
# Write the licence texts of what a `sozu` binary links, for the package that ships it.
#
#   python3 os-build/third_party_licenses.py --features <F> [--target <T>] \
#       [--require-complete] --output <file>
#   python3 os-build/third_party_licenses.py --check         # every archive of a release
#   python3 os-build/third_party_licenses.py --self-test
#
# <F> is the exact string that the recipe gives to
# `cargo build -p sozu --no-default-features --features`, and <T> its `--target`, the
# machine by default. Every recipe calls it: `release.yml`, `Dockerfile`, the RPM spec and
# the PKGBUILD. It needs Python 3 and the Cargo of the build, no network once Cargo has
# the sources, and compiles nothing.
#
# WHAT IS IN THE FILE
#   - Every crate that `cargo tree` links for these features and this target: not the
#     build dependencies, nor the procedural macros.
#   - For each one, every file whose name says licence, copying, copyright, notice, patents
#     or authors, wherever it is in the crate: a crate that vendors C code has the texts of
#     that code further down.
#   - The licences that a source file has in its comments only: see IN_COMMENTS.
#   - The copyright lines of its source files that none of these texts has.
#   - The Rust standard library, from the documentation of the toolchain, and what Rust
#     links beside it: see TOOLCHAIN_TEXTS.
#   Two texts that differ only by their white space are written once. The output has no
#   date and no path of the machine: the same inputs give the same bytes.
#
# WHAT STOPS IT, so that a person looks at it
#   - a crate that has no text and is not in WITHOUT_TEXT, or is there and has one;
#   - a licence that is not in ALLOWED;
#   - a source file that holds a licence whose words are in no text taken for its crate,
#     and that no row of IN_COMMENTS names;
#   - a row of any table that matches nothing any more;
#   - a musl target with another Rust than the one TOOLCHAIN_TEXTS was read at;
#   - with --require-complete, a toolchain without the texts of its standard library, which
#     is a warning and a line of the file otherwise;
#   - `fips`: see https://github.com/sozu-proxy/sozu/issues/2195.

import argparse
import fnmatch
import functools
import html.parser
import json
import os
import re
import subprocess
import sys
import tempfile
import textwrap
from pathlib import Path

REPOSITORY = Path(__file__).resolve().parent.parent
TEXTS = REPOSITORY / "os-build/licenses"
RELEASE_WORKFLOW = REPOSITORY / ".github/workflows/release.yml"

# The SPDX identifiers that the linked crates declare. Another one stops the script: add it
# here once somebody has read the licence.
ALLOWED = {
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "BSL-1.0",
    "ISC",
    "LLVM-exception",
    "MIT",
    "MIT-0",
    "Unicode-3.0",
    "Unlicense",
    "Zlib",
}
# Those of Sōzu itself, for the crates of this repository only.
ALLOWED_HERE = {"AGPL-3.0", "LGPL-3.0"}

# Crates of this repository whose manifest has `license-file` and no expression.
DECLARED = {"kawa": "Apache-2.0", "sozu-client": "Apache-2.0"}
# Crates of this repository that the licence at its root covers.
COVERED_BY_ROOT = {"sozu", "sozu-lib", "sozu-proto", "sozu-runtime-mio"}

# Crates published without any text: the licence they declare, or one of those they offer,
# whose standard text is `os-build/licenses/<licence>.txt`, and the notice that their
# repository has and the crate leaves out.
WITHOUT_TEXT = {
    # `NOTICE` of https://github.com/CleverCloud/magnetar at v2.4.1.
    "magnetar-driver": ("Apache-2.0", "magnetar-NOTICE.txt"),
    "magnetar-proto": ("Apache-2.0", "magnetar-NOTICE.txt"),
    "magnetar-runtime-tokio": ("Apache-2.0", "magnetar-NOTICE.txt"),
    "paw-raw": ("Apache-2.0", None),
}

# Files that the build does not link, or whose text another file has: their texts and their
# copyright lines are left out. (crate, pattern) -> reason.
LEFT_OUT = {
    ("jemalloc-sys", "jemalloc/include/msvc_compat/*"): "for the compiler of Windows",
    ("jemalloc-sys", "jemalloc/test/*"): "tests",
    ("libz-sys", "src/zlib-ng/*"): "zlib-ng is another library, which Sōzu does not build",
    ("libz-sys", "src/zlib/contrib/*"): "libz-sys does not compile the contributions",
    ("num-bigint", "benches/*"): "benchmarks",
    ("zstd-sys", "zstd/COPYING"): "zstd is under `zstd/LICENSE` or this one, and the former is taken",
}

# Source files that hold, in a comment, a licence that no file of their crate has: the
# comment goes in the output. Also for a file that a feature or a platform leaves out, or a
# change of features would lose the text.
IN_COMMENTS = {
    # `aws-lc/LICENSE` names a `LICENSE` of this library, which the crate leaves out.
    ("aws-lc-sys", "aws-lc/third_party/jitterentropy/*"),
    ("futures-channel", "src/mpsc/queue.rs"),
    ("minimal-lexical", "src/libm.rs"),
    # `LICENSE-other-bits` has it, but the comment goes on with the origin of the code.
    ("ring", "src/aead/chacha/fallback.rs"),
    ("tracing-subscriber", "src/fmt/time/datetime.rs"),
    ("zstd-sys", "zstd/lib/dictBuilder/divsufsort.*"),
}

# What Rust links beside the crates that its own document lists, for every target, then for
# musl, whose libraries come with the toolchain. Read at RUST: raise it with
# `rust-toolchain`, once these files are compared with those of the new version.
#   - `library/compiler-builtins/LICENSE.txt`, and `libm/LICENSE.txt` beside it, of
#     https://github.com/rust-lang/rust at 1.98.0;
#   - `COPYRIGHT` of https://musl.libc.org/releases/musl-1.2.5.tar.gz, the version that
#     `src/ci/docker/scripts/musl-toolchain.sh` of Rust builds;
#   - `libunwind/LICENSE.TXT` of https://github.com/rust-lang/llvm-project at 52ed14fcd56a,
#     the submodule of Rust.
RUST = "1.98.0"
TOOLCHAIN_TEXTS = [
    ("compiler-builtins, text read at Rust 1.98.0", "MIT AND Apache-2.0 WITH LLVM-exception", "compiler-builtins.txt"),
    ("libm, in compiler-builtins, text read at Rust 1.98.0", "MIT", "libm.txt"),
]
MUSL_TEXTS = [
    ("musl 1.2.5", "MIT", "musl.txt"),
    ("libunwind of LLVM, text read at Rust 1.98.0", "Apache-2.0 WITH LLVM-exception", "libunwind.txt"),
]
# `LICENSE.txt` of https://github.com/openssl/openssl at openssl-3.5.0, the same file from
# 3.0.0 to 3.6.0. A musl build with `crypto-openssl` links it statically, as the image does;
# a glibc one loads the library of the system.
OPENSSL_TEXT = ("OpenSSL 3, of the build machine", "Apache-2.0", "openssl.txt")

LICENCE_NAME = re.compile(r"licen[cs]e|copying|copyright|notice|patents|authors|credits", re.I)
# Not a licence on their own.
NOT_A_LICENCE = re.compile(r"notice|patents|authors|credits", re.I)
SOURCE_SUFFIXES = {".asm", ".c", ".cc", ".cpp", ".h", ".inc", ".inl", ".pl", ".rs", ".s"}
# The words that give a permission, over the line breaks and the marks of a comment.
GRANT = re.compile(
    r"permission\W+is\W+hereby\W+granted"
    r"|permission\W+to\W+use,\W+copy"
    r"|redistribution\W+and\W+use\W+in\W+source"
    r"|software\W+is\W+provided\W+(?:as.is|by)"
    # The end of the zlib licence, whose conditions follow the grant.
    r"|notice\W+may\W+not\W+be\W+removed\W+or\W+altered",
    re.I,
)
# The end of a line that names a holder: a year, a sign or a name comes after `copyright`,
# which the text of a licence does not have. A quote before it, on a line that has no mark
# of a comment, is a string of the code.
COPYRIGHT_LINE = re.compile(
    r"^[ \t]*(?:(?:/[/*]|[*#;%!@])[^\n]*?|[^\"'\n]*?)"
    r"(SPDX-FileCopyrightText:[ \t]*\S[^\n]*"
    r"|\b(?i:(?:(?:portions|modifications)[ \t]+)?(?:are[ \t]+)?copyright)[ \t]+"
    r"(?:(?:\([cC]\)|©|ⓒ|\d{4})[^\n]*|(?!Notice|Holder|Owner)[A-Z][a-z0-9][^\n]*))$",
    re.M,
)


class Refusal(Exception):
    """What a person has to look at, one line each."""


def read(path):
    data = path.read_bytes()
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError:
        return data.decode("latin-1")


@functools.lru_cache(maxsize=None)
def grants_in(path):
    """Where a source file gives a permission. `--check` reads most files eight times, and
    the search for one word leaves out nearly all of them."""
    text = read(path)
    words = text.lower()
    if not any(word in words for word in ("permission", "redistribution", "provided")):
        return ()
    return tuple(grant.start() for grant in GRANT.finditer(text))


@functools.lru_cache(maxsize=None)
def copyrights_in(path):
    """The copyright lines of the comments of a source file."""
    text = read(path)
    if "opyright" not in text and "OPYRIGHT" not in text:
        return ()
    return tuple(line.rstrip(" \t\r*/") for line in COPYRIGHT_LINE.findall(text))


def words(text):
    """The words of a text, to look for them in another one whatever its marks and its lines.
    The sign of a copyright is written in several ways, so it is left out."""
    found = (word for word in re.findall(r"\w+", text.lower()) if word != "c")
    return f" {' '.join(found)} "


def granted(comment):
    """What a comment grants: from the permission to the end of its last paragraph."""
    grants = list(GRANT.finditer(comment))
    end = re.compile(r"\n[ \t]*\n|\Z").search(comment, grants[-1].end())
    return comment[grants[0].start() : end.start()]


def comment_around(text, at):
    """The comment that has the character `at`, without its marks."""
    lines = text.split("\n")
    first = last = text.count("\n", 0, at)
    marks = [mark for mark in ("//", "#", ";") if lines[first].lstrip().startswith(mark)]
    if marks:
        while first > 0 and lines[first - 1].lstrip().startswith(marks[0]):
            first -= 1
        while last + 1 < len(lines) and lines[last + 1].lstrip().startswith(marks[0]):
            last += 1
        lines, mark = lines[first : last + 1], rf"^\s*{marks[0]}+!? ?"
    else:
        start = text.rfind("/*", 0, at)
        if start == -1 or "*/" in text[start:at]:
            raise Refusal(f"the licence is in no comment: {text[at : at + 60]!r}")
        lines, mark = text[start + 2 : text.index("*/", at)].split("\n"), r"^\s*\*(?: |$)"
        lines[0] = lines[0].lstrip()
    return textwrap.dedent("\n".join(re.sub(mark, "", line) for line in lines))


class Texts:
    """The texts of the output, each written once, by the number of its first use."""

    def __init__(self):
        self.texts = []
        self.numbers = {}

    def add(self, text):
        lines = [line.rstrip() for line in text.replace("\f", "\n").splitlines()]
        text = "\n".join(lines).strip("\n")
        # The words alone: the same licence is indented in several ways. A copyright line
        # is made of words too, so two holders never become one.
        key = " ".join(text.split())
        if not key:
            raise Refusal("an empty licence text")
        if key not in self.numbers:
            self.texts.append(text)
            self.numbers[key] = len(self.texts)
        return f"text {self.numbers[key]}"


class Tables:
    """The tables above, and the rows that served: one that never does is out of date."""

    def __init__(self, without_text=WITHOUT_TEXT, left_out=LEFT_OUT, in_comments=IN_COMMENTS):
        self.without_text = without_text
        self.left_out = left_out
        self.in_comments = in_comments
        self.used = set()

    def find(self, table, crate, path):
        for name, pattern in table:
            if name == crate and fnmatch.fnmatchcase(path, pattern):
                self.used.add((name, pattern))
                return True
        return False

    def rows(self, crate=None):
        rows = {(name, "") for name in self.without_text} | set(self.left_out) | set(self.in_comments)
        return {row for row in rows if crate in (None, row[0])}


def crate_texts(crate, tables, texts):
    """The lines of the output for one crate: `label: text N`."""
    name, root = crate["name"], crate["root"]
    entries, problems = [], []
    has_licence = False
    taken, granting, holders = [], [], {}

    def take(label, text):
        entries.append((label, texts.add(text)))
        taken.append(words(text))

    for directory, directories, files in os.walk(root):
        directories.sort()
        for file in sorted(files):
            path = Path(directory, file)
            shown = path.relative_to(root).as_posix()
            source = path.suffix.lower() in SOURCE_SUFFIXES
            if not source and not LICENCE_NAME.search(shown):
                continue
            if tables.find(tables.left_out, name, shown):
                continue
            if source:
                holders.update((words(line), line) for line in copyrights_in(path))
                grants = grants_in(path)
                comments = dict.fromkeys(comment_around(read(path), at) for at in grants)
                if tables.find(tables.in_comments, name, shown):
                    for comment in comments:
                        take(f"in {shown}", comment)
                else:
                    granting += [(shown, comment) for comment in comments]
            else:
                take(shown, read(path))
                at_root = LICENCE_NAME.search(shown.split("/")[0])
                has_licence |= bool(at_root) and not NOT_A_LICENCE.search(file)

    for shown, comment in granting:
        if not any(words(granted(comment)) in text for text in taken):
            problems.append(
                f"{name}: {shown} holds a licence that no text of the crate has, name it in IN_COMMENTS"
            )
    copyrights = sorted(line for key, line in holders.items() if not any(key in text for text in taken))
    if copyrights:
        entries.append(("other copyright lines of its sources", texts.add("\n".join(copyrights))))

    if crate["here"] and name in COVERED_BY_ROOT:
        entries.append(("LICENSE of the repository", texts.add(read(REPOSITORY / "LICENSE"))))
    elif name in tables.without_text:
        tables.used.add((name, ""))
        licence, notice = tables.without_text[name]
        if has_licence:
            problems.append(f"{name}: it has a text now, take it out of WITHOUT_TEXT")
        elif licence not in re.findall(r"[\w.+-]+", crate["licence"] or ""):
            problems.append(f"{name}: WITHOUT_TEXT says {licence}, the crate {crate['licence']}")
        else:
            entries.append((f"standard text of {licence}", texts.add(read(TEXTS / f"{licence}.txt"))))
            if notice:
                entries.append(("NOTICE of its repository", texts.add(read(TEXTS / notice))))
    elif not has_licence:
        problems.append(
            f"{name} {crate['version']}: no licence text in the crate ({crate['licence']},"
            f" {crate['repository']}), add it to WITHOUT_TEXT"
        )
    return entries, problems


def licence_problem(crate):
    expression = crate["licence"]
    if not expression:
        return f"{crate['name']}: no licence in its manifest"
    allowed = ALLOWED | ALLOWED_HERE if crate["here"] else ALLOWED
    words = set(re.findall(r"[\w.+-]+", expression)) - {"AND", "OR", "WITH"}
    unknown = sorted(words - allowed)
    if unknown:
        return f"{crate['name']}: {', '.join(unknown)} is not in ALLOWED ({expression})"
    return None


def crates_section(crates, tables, texts):
    lines, problems = [], []
    for crate in sorted(crates, key=lambda crate: (crate["name"], crate["version"])):
        problem = licence_problem(crate)
        if problem:
            problems.append(problem)
        entries, others = crate_texts(crate, tables, texts)
        problems += others
        for name, pattern in sorted(tables.rows(crate["name"]) - tables.used):
            problems.append(f"{name}: the row `{pattern}` matches no file of {crate['version']}")
        lines.append(f"{crate['name']} {crate['version']}")
        lines.append(f"  licence: {crate['licence']}")
        if crate["name"] in tables.without_text:
            lines.append(f"  authors: {', '.join(crate['authors']) or 'none declared'}")
            lines.append("  The crate has no text of its licence.")
        lines += [f"  {label}: {text}" for label, text in entries]
        lines.append("")
    if problems:
        raise Refusal("\n".join(problems))
    return lines


INCOMPLETE = "  NOT COMPLETE:"


class RustDocument(html.parser.HTMLParser):
    """`COPYRIGHT-library.html` as lines, each `<pre>` replaced by the number of its text."""

    BLOCKS = {"h1", "h2", "h3", "p", "div", "li", "summary", "details", "pre", "title"}

    def __init__(self, texts):
        super().__init__(convert_charrefs=True)
        self.texts = texts
        self.lines = [""]
        self.quoted = None
        self.skipped = 0

    def handle_starttag(self, tag, _attributes):
        if tag in {"head", "ul"}:
            self.skipped += 1
        elif tag == "pre":
            self.quoted = ""
        elif tag in self.BLOCKS:
            self.lines += ["\0", ""] if tag == "h3" else [""]

    def handle_endtag(self, tag):
        if tag in {"head", "ul"}:
            self.skipped -= 1
        elif tag == "pre":
            self.lines[-1] = f"{self.lines[-1].rstrip()}: {self.texts.add(self.quoted)}"
            self.quoted = None
        elif tag in self.BLOCKS and tag != "summary":
            self.lines.append("")

    def handle_data(self, data):
        if self.quoted is not None:
            self.quoted += data
        elif not self.skipped:
            self.lines[-1] += data

    def text(self):
        # An empty line before each crate, which is a `<h3>`, and nowhere else.
        lines = (" ".join(line.split()) for line in self.lines)
        return ["" if line == "\0" else line for line in lines if line]


def rust_section(sysroot, release, texts):
    """The standard library, from the documentation that comes with the toolchain."""
    directory = Path(sysroot, "share/doc/rust")
    document = directory / "COPYRIGHT-library.html"
    heading = f"Rust standard library, of rustc {release}"
    lines = [heading, "=" * len(heading), ""]
    missing = None
    if document.is_file():
        reader = RustDocument(texts)
        source = read(document)
        reader.feed(source)
        reader.close()
        lines += [f"  {line}".rstrip() for line in reader.text()]
        own, crates_mark, others = source.partition('id="out-of-tree-dependencies"')
        # The files of the library itself are named there with their licence and no text.
        needed = set(re.findall(r"[\w.+-]+", " ".join(re.findall(r"License:</b>([^<]*)", own))))
        needed -= {"AND", "OR", "WITH"}
        named = " ".join(re.findall(r"License:</b>([^<]*)", source))
        named_texts = ["", "  The licences that this document names:"]
        for path in sorted(directory.glob("licenses/*.txt")):
            if re.search(rf"(?<![\w.-]){re.escape(path.stem)}(?![\w-])", named):
                named_texts.append(f"  {path.stem}: {texts.add(read(path))}")
                needed.discard(path.stem)
        lines += named_texts
        if not crates_mark or "crates.io/crates/" not in others:
            missing = "names none of the crates that the library links"
        elif needed:
            missing = f"has no text beside it for {', '.join(sorted(needed))}"
    else:
        missing = "is not installed"
    if missing:
        lines += [
            f"{INCOMPLETE} with this toolchain, share/doc/rust/COPYRIGHT-library.html",
            f"  {missing}. The one of the Rust project comes with",
            f"  its own toolchains: rustup toolchain install {release} --profile minimal.",
        ]
        print(f"warning: COPYRIGHT-library.html of rustc {release} {missing}", file=sys.stderr)
    return [*lines, ""]


def native_section(crates, target, release, texts):
    rows = list(TOOLCHAIN_TEXTS)
    notes = []
    musl = "-musl" in target
    if musl:
        if release != RUST:
            raise Refusal(
                f"the texts of musl and libunwind were read at Rust {RUST}, and this is {release}:"
                " compare them with those of this version, then raise RUST"
            )
        rows += MUSL_TEXTS
    if any(crate["name"] == "openssl-sys" for crate in crates):
        if musl:
            rows.append(OPENSSL_TEXT)
        else:
            notes = ["The binary loads the OpenSSL of the system, and has none of it."]
    heading = "Libraries linked with the standard library"
    lines = [heading, "=" * len(heading), ""]
    for name, licence, file in rows:
        lines += [name, f"  licence: {licence}", f"  {texts.add(read(TEXTS / file))}", ""]
    return [*lines, *notes, ""]


def document(crates, target, features, sysroot, release, tables):
    texts = Texts()
    crates_lines = crates_section(crates, tables, texts)
    native = native_section(crates, target, release, texts)
    rust = rust_section(sysroot, release, texts)
    lines = [
        "Licences of the software in this sozu binary",
        "============================================",
        "",
        f"target:   {target}",
        f"features: {features}",
        "",
        "Each entry names its licence and its texts, which are at the end of this file. A text",
        "that several entries share is there once.",
        "",
        "Crates",
        "======",
        "",
        *crates_lines,
        *native,
        *rust,
        "Texts",
        "=====",
        "",
    ]
    for number, text in enumerate(texts.texts, 1):
        lines += [f"{f'---- text {number} ':-<80}", "", text, ""]
    return "\n".join(lines)


def run(*command, **options):
    result = subprocess.run(command, cwd=REPOSITORY, stdout=subprocess.PIPE, text=True, **options)
    if result.returncode:
        raise Refusal(f"`{' '.join(command)}` exited {result.returncode}")
    return result.stdout


def toolchain():
    version = dict(
        line.split(": ", 1) for line in run("rustc", "-vV").splitlines() if ": " in line
    )
    return run("rustc", "--print", "sysroot").strip(), version["release"], version["host"]


def metadata(target, features):
    """Every package that Cargo resolves for these features, by its id."""
    return {
        package["id"]: {
            "name": package["name"],
            "version": package["version"],
            "licence": package["license"]
            or (DECLARED.get(package["name"]) if package["source"] is None else None),
            "authors": package["authors"],
            "repository": package["repository"],
            "root": Path(package["manifest_path"]).parent,
            "here": package["source"] is None,
        }
        for package in json.loads(
            run(
                "cargo", "metadata", "--locked", "--format-version", "1",
                "--manifest-path", "crates/bin/Cargo.toml", "--filter-platform", target,
                "--no-default-features", "--features", features,
            )
        )["packages"]
    }  # fmt: skip


def linked(target, features, packages):
    tree = run(
        "cargo", "tree", "--locked", "-p", "sozu", "--target", target,
        "-e", "normal,no-proc-macro", "--no-default-features", "--features", features,
        "--prefix", "none", "--format", "{p}",
    )  # fmt: skip
    names = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
    crates = [crate for crate in packages.values() if (crate["name"], f"v{crate['version']}") in names]
    if len(crates) != len(names):
        raise Refusal(f"cargo tree names {len(names)} crates and cargo metadata has {len(crates)} of them")
    return crates


def generate(target, features, tables, require_complete=False):
    if "fips" in re.split(r"[\s,]+", features):
        raise Refusal(
            "no file for a `fips` build: aws-lc-fips-sys declares"
            " `ISC AND (Apache-2.0 OR ISC) AND OpenSSL`, and the packages with it are held,"
            " see https://github.com/sozu-proxy/sozu/issues/2195"
        )
    sysroot, release, host = toolchain()
    target = target or host
    packages = metadata(target, features)
    crates = linked(target, features, packages)
    text = document(crates, target, features, sysroot, release, tables)
    if require_complete:
        refuse_incomplete(text)
    return text, packages


def refuse_incomplete(text):
    if INCOMPLETE in text:
        raise Refusal("this toolchain has not all the texts of its standard library")


def headings(text):
    """The crates that the output names, read back from it."""
    section = text.split("\nCrates\n======\n", 1)[1].split("\n======", 1)[0]
    return set(re.findall(r"^(\S+) (\S+)\n  licence: ", section, re.M))


def compiled(target, features, packages):
    """The crates that Cargo would compile into the binary, from the plan of the build and
    not from `cargo tree`. The plan is an unstable output, hence RUSTC_BOOTSTRAP."""
    plan = json.loads(
        run(
            "cargo", "build", "--locked", "--release", "-p", "sozu", "--target", target,
            "--no-default-features", "--features", features,
            "--unit-graph", "-Z", "unstable-options",
            env={**os.environ, "RUSTC_BOOTSTRAP": "1"},
        )
    )  # fmt: skip
    units = plan["units"]
    seen, waiting = set(), list(plan["roots"])
    while waiting:
        index = waiting.pop()
        unit = units[index]
        if index in seen or unit["target"]["kind"] == ["proc-macro"] or unit["mode"] == "run-custom-build":
            continue
        seen.add(index)
        waiting += [dependency["index"] for dependency in unit["dependencies"]]
    found = (packages[units[index]["pkg_id"]] for index in seen)
    return {(crate["name"], crate["version"]) for crate in found}


def release_builds(workflow):
    """The target and the features of each archive, read from the workflow."""
    cells = re.findall(r"- target: (\S+)\n\s+runner: \S+\n\s+provider: (\S+)", workflow)
    commands = {}
    for providers, features in re.findall(r"^\s*([\w| -]+)\) commands=(\S*) ;;$", workflow, re.M):
        commands.update(dict.fromkeys(providers.split(" | "), features))
    template = re.search(r'--features "([^"]*)"', workflow)
    count = re.search(r'"\$\{count\}" -ne (\d+) ', workflow)
    if not template or not count or len(cells) != int(count[1]):
        raise Refusal(f"release.yml: {len(cells)} builds read, not the number of archives it checks")
    return [
        (target, template[1].replace("${PROVIDER}", provider).replace("${commands}", commands[provider]))
        for target, provider in cells
    ]


def check():
    """What a pull request runs: the file of every archive of a release."""
    tables, used = Tables(), set()
    for target, features in release_builds(read(RELEASE_WORKFLOW)):
        tables.used = set()
        text, packages = generate(target, features, tables, require_complete=True)
        used |= tables.used
        named, built = headings(text), compiled(target, features, packages)
        if named != built:
            raise Refusal(
                f"{target} {features}: not in the file: {sorted(built - named)},"
                f" not in the build: {sorted(named - built)}"
            )
        print(f"OK: {target} {features}: {len(named)} crates, {len(text.encode())} bytes")
    unused = sorted(tables.rows() - used)
    if unused:
        raise Refusal(f"rows for crates that no archive links: {unused}")


MIT = "Permission is hereby granted, free of charge, to any person."


def self_test():
    failures = []

    def expect(label, wanted, got):
        if wanted not in got:
            failures.append(f"{label}: expected {wanted!r}, got {got!r}")

    with tempfile.TemporaryDirectory() as directory:
        base = Path(directory)

        def crate(name, files, licence="MIT", here=False):
            for path, text in files.items():
                path = base / name / path
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text, encoding="utf-8")
            return {
                "name": name, "version": "1.0.0", "licence": licence, "authors": ["A. Author"],
                "repository": "https://example.com", "root": base / name, "here": here,
            }  # fmt: skip

        def section(crates, **tables):
            tables = Tables(**{"without_text": {}, "left_out": {}, "in_comments": set(), **tables})
            texts = Texts()
            try:
                return "\n".join([*crates_section(crates, tables, texts), *texts.texts])
            except Refusal as refusal:
                return f"refused: {refusal}"

        def count(label, wanted, text, needle):
            expect(label, f"{wanted} times", f"{text.count(needle)} times {needle!r} in {text!r}")

        one = crate("one", {"LICENSE-MIT": f"Copyright 2001 One\n\n  {MIT}\n", "src/lib.rs": "// code\n"})
        two = crate("two", {"MIT-LICENSE": f"Copyright 2001 One\n{MIT}", "vendor/zlib/COPYING": "zlib text"})
        three = crate("three", {"LICENSE": f"Copyright 2003 Three\n{MIT}"})
        text = section([two, three, one])
        count("the same text is written once", 1, text, "Copyright 2001 One")
        count("another holder is another text", 1, text, "Copyright 2003 Three")
        expect("a nested text is taken", "vendor/zlib/COPYING: text 3", text)
        expect("the crates are sorted", "one", text.splitlines()[0])
        expect("the order of the crates changes nothing", section([one, two, three]), text)

        bare = crate("bare", {"src/lib.rs": ""}, "MIT OR Apache-2.0")
        expect("a crate without a text is refused", "bare 1.0.0: no licence text", section([bare]))
        table = {"bare": ("Apache-2.0", None)}
        text = section([bare], without_text=table)
        expect("the standard text", "Apache License", text)
        expect("its authors", "authors: A. Author", text)
        table = {"bare": ("ISC", None)}
        expect("a licence it does not declare", "WITHOUT_TEXT says ISC", section([bare], without_text=table))
        table = {"one": ("MIT", None)}
        expect("a crate that has a text", "it has a text now", section([one], without_text=table))
        notice = crate("notice", {"NOTICE": "a notice", "vendor/LICENSE": "of another"})
        expect("a notice or a nested text is not its licence", "no licence text", section([notice]))
        own = crate("sozu-lib", {}, "AGPL-3.0", here=True)
        expect("the licence of the repository", "GNU AFFERO", section([own]))

        gpl = crate("gpl", {"LICENSE": "GPL"}, "MIT OR GPL-2.0")
        expect("another licence is refused", "GPL-2.0 is not in ALLOWED", section([gpl]))
        agpl = crate("agpl", {"LICENSE": "AGPL"}, "AGPL-3.0")
        expect("that of Sōzu, in a dependency", "AGPL-3.0 is not in ALLOWED", section([agpl]))
        none = crate("none", {"LICENSE": "text"}, None)
        expect("no licence at all", "no licence in its manifest", section([none]))

        row = ("two", "vendor/*")
        text = section([two], left_out={row: "not built"})
        count("a text that is left out", 0, text, "zlib text")
        expect("a row without a file", "matches no file", section([one, crate("two", {"LICENSE": "x"})],
               left_out={("two", "gone/*"): "not built"}))  # fmt: skip

        source = crate(
            "source",
            {
                "LICENSE": "root of all",
                "a.rs": f"//! docs\n\n// Copyright 2004 Four\n//\n// {MIT[:20]}\n// {MIT[20:]}\nfn a() {{}}\n",
                "c.rs": f"    // Copyright 2006 Six, src/math/* and\n    //\n    // {MIT}\n",
                "b.c": f"/* other */\n/*\n * Copyright (c) 2005 Five\n * {MIT}\n */\nint b;\n",
            },
        )
        expect("a licence in a source file is refused", "a.rs holds a licence", section([source]))
        text = section([source], in_comments={("source", "*")})
        expect("the comment of a line", "in a.rs: text 2", text)
        expect("without its marks", "\nCopyright 2004 Four\n\nPermission is", text)
        expect("the comment of a block", "\nCopyright (c) 2005 Five\nPermission is", text)
        count("and nothing else of the file", 0, text, "other")
        expect("a comment that has a mark of another", "\nCopyright 2006 Six, src/math/* and\n\nPerm", text)
        count("a holder that a text has", 0, text, "other copyright lines")
        text = section([source], left_out={("source", "*.rs"): "", ("source", "*.c"): ""})
        count("a source that is left out", 0, text, "Copyright")

        # The words of the licence are in the text of the crate, whatever the marks and lines.
        grant = "Permission to use, copy it is granted.\n\nThe software is provided 'as is' by {}."
        own = f"ISC\n\n{grant.format('us')}\n\nCopyright 2001 One"
        same = "# " + grant.format("us").replace("\n", "\n# ").replace(" it ", "\n#   it ") + "\n#\n# Code.\n"
        proved = crate("proved", {"LICENSE": own, "a.pl": same})
        expect("a licence that a text of the crate has", "LICENSE: text 1", section([proved]))
        changed = {"LICENSE": own, "a.pl": same.replace("by us", "by them")}
        text = section([crate("changed", changed)])
        expect("another wording is refused", "changed: a.pl holds a licence that no text of the crate has", text)
        bsd = "Redistribution and use in source and binary forms is permitted:\n\n1. Keep this.\n\n"
        end = "This software is provided by us 'as is'."
        files = {"LICENSE": bsd + end, "a.c": f"/* {bsd}2. Advertise us.\n\n{end} */"}
        text = section([crate("condition", files)])
        expect("another condition is refused", "condition: a.c holds a licence that no text", text)

        holders = crate(
            "holders",
            {
                "LICENSE": "MIT\nCopyright (c) 2001  One\nCopyright 2002 Two and Three",
                "a.c": "/* Copyright 2001 One */\n/* it's b.c -- Copyright (C) 2005, 2006 Five\n"
                " * Copyright 2002 Two\n   Copyright The Six Authors\n * Portions copyright Seven Inc.\n */\n"
                "// the above copyright notice, COPYRIGHT HOLDERS, Copyright Notice\n"
                'char s[] = " Copyright 2008 Eight ";\nlet copyright = 2009;\n',
                "b.S": "@ Copyright 2010 Ten\n# SPDX-FileCopyrightText: 2011 Eleven\n; Copyright © 2012 Twelve\n",
                "c.rs": "//! Copyright 2010 Ten\n",
            },
        )
        wanted = (
            "\nCopyright (C) 2005, 2006 Five\nCopyright 2010 Ten\nCopyright The Six Authors\n"
            "Copyright © 2012 Twelve\nPortions copyright Seven Inc.\nSPDX-FileCopyrightText: 2011 Eleven"
        )
        text = section([holders])
        expect("the holders that no text names", "other copyright lines of its sources: text 2", text)
        expect("each of them once, and no code", wanted, text + "\n")
        expect("and nothing after them", "Eleven", text[-6:])

        texts = Texts()
        musl = [{"name": "openssl-sys"}]
        lines = "\n".join(native_section(musl, "x86_64-unknown-linux-musl", RUST, texts))
        expect("musl links its libraries", "musl 1.2.5", lines)
        expect("and OpenSSL", "OpenSSL 3, of the build machine", lines)
        lines = "\n".join(native_section(musl, "x86_64-unknown-linux-gnu", "1.0.0", texts))
        expect("glibc loads OpenSSL", "loads the OpenSSL of the system", lines)
        count("and has no musl", 0, lines, "musl")
        try:
            native_section([], "x86_64-unknown-linux-musl", "1.0.0", texts)
            failures.append("musl with another Rust must be refused")
        except Refusal as refusal:
            expect("musl with another Rust", "then raise RUST", str(refusal))
        try:
            generate("x86_64-unknown-linux-gnu", "jemallocator,fips", Tables())
            failures.append("fips must be refused")
        except Refusal as refusal:
            expect("fips", "issues/2195", str(refusal))

        doc = base / "share/doc/rust"
        errors, sys.stderr = sys.stderr, open(os.devnull, "w", encoding="utf-8")
        try:
            lines = "\n".join(rust_section(base, "1.0.0", texts))
            expect("no document", "NOT COMPLETE", lines)
            try:
                refuse_incomplete(lines)
                failures.append("--require-complete must refuse it")
            except Refusal as refusal:
                expect("--require-complete", "not all the texts", str(refusal))
            (doc / "licenses").mkdir(parents=True)
            (doc / "licenses/MIT.txt").write_text("standard MIT", encoding="utf-8")
            (doc / "licenses/MIT-0.txt").write_text("not named", encoding="utf-8")
            page = "<html><head><title>t</title></head><h2>In-tree</h2><p><b>License:</b> MIT</p>"
            (doc / "COPYRIGHT-library.html").write_text(page, encoding="utf-8")
            lines = "\n".join(rust_section(base, "1.0.0", texts))
            expect("a document without the crates", "NOT COMPLETE", lines)
            page += (
                '<h2 id="out-of-tree-dependencies">Crates</h2><h3>dep-1</h3>'
                '<a href="https://crates.io/crates/dep/1">u</a><p><b>License:</b> Zlib</p>'
                "<summary>COPYING</summary><pre>\nA &#34;quoted&#34; text\n</pre>"
            )
            (doc / "COPYRIGHT-library.html").write_text(page, encoding="utf-8")
            (doc / "licenses/MIT.txt").rename(doc / "licenses/away")
            lines = "\n".join(rust_section(base, "1.0.0", texts))
            expect("a licence of the library without its text", "has no text beside it for MIT.", lines)
            expect("which is not complete", "NOT COMPLETE", lines)
            (doc / "licenses/away").rename(doc / "licenses/MIT.txt")
        finally:
            sys.stderr.close()
            sys.stderr = errors
        texts = Texts()
        lines = "\n".join(rust_section(base, "1.0.0", texts))
        expect("the texts of the document", "COPYING: text 1", lines)
        expect("without the marks of HTML", 'A "quoted" text', texts.texts[0])
        expect("the texts that it names", "  MIT: text 2", lines)
        count("a complete one", 0, lines, "NOT COMPLETE")
        count("and no other", 0, lines, "MIT-0")

    workflow = (
        "- target: t1\n  runner: r\n  provider: a\n- target: t2\n  runner: r\n  provider: b\n"
        'a | c) commands=,x ;;\nb) commands= ;;\n--features "f,${PROVIDER}${commands}"\n"${count}" -ne 2 ]\n'
    )
    expect("the builds of a release", "[('t1', 'f,a,x'), ('t2', 'f,b')]", str(release_builds(workflow)))
    try:
        release_builds(workflow.replace("-ne 2", "-ne 3"))
        failures.append("a build that is not read must be refused")
    except Refusal as refusal:
        expect("a build that is not read", "2 builds read", str(refusal))

    for failure in failures:
        print(f"FAIL self-test: {failure}")
    if failures:
        return 1
    print("OK: self-test")
    return 0


def main():
    parser = argparse.ArgumentParser(description="Write the licence texts of what a sozu binary links.")
    parser.add_argument("--features")
    parser.add_argument("--target")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--require-complete", action="store_true")
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--self-test", action="store_true")
    arguments = parser.parse_args()
    if arguments.self_test:
        return self_test()
    if not arguments.check and not (arguments.features and arguments.output):
        parser.error("--features and --output, or --check, or --self-test")
    try:
        if arguments.check:
            check()
        else:
            text, _ = generate(
                arguments.target, arguments.features, Tables(), arguments.require_complete
            )
            arguments.output.parent.mkdir(parents=True, exist_ok=True)
            arguments.output.write_text(text, encoding="utf-8")
            print(f"{arguments.output}: {len(headings(text))} crates")
    except Refusal as refusal:
        for line in str(refusal).splitlines():
            print(f"error: {line}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
