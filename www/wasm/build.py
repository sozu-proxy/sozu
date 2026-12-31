#!/usr/bin/env python3
"""Build the Sōzu of the page: `www/lib/garden.wasm`, and the licences of what it links.

python3 www/wasm/build.py            # needs `rustup target add wasm32-wasip1`
python3 www/wasm/build.py --check    # the build alone, whose path is printed
"""

import importlib.util
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parent
REPOSITORY = HERE.parent.parent
TARGET = "wasm32-wasip1"
# Published without a text: the licence they declare is written, and they have no notice.
WITHOUT_TEXT = {name: ("Apache-2.0", None) for name in ("moonpool-assertions", "moonpool-buggify", "moonpool-walk")}
LINKED = ["--locked", "--manifest-path", str(HERE / "Cargo.toml")]


def cargo(*arguments):
    # The paths of this machine stay out of the module.
    flags = f"--remap-path-prefix={REPOSITORY}=sozu --remap-path-prefix={Path.home()}=home"
    result = subprocess.run(
        ["cargo", *arguments], stdout=subprocess.PIPE, text=True, env={**os.environ, "RUSTFLAGS": flags}
    )
    if result.returncode:
        sys.exit(result.returncode)
    return result.stdout


def licences(packages):
    """The texts, written by the script that writes those of the binary."""
    path = REPOSITORY / "os-build/third_party_licenses.py"
    spec = importlib.util.spec_from_file_location("licences", path)
    script = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(script)
    tree = cargo("tree", *LINKED, "--target", TARGET, "-e", "normal", "--prefix", "none", "--format", "{p}")
    linked = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
    crates = [
        {
            "name": package["name"],
            "version": package["version"],
            "licence": package["license"] or script.DECLARED[package["name"]],
            "authors": [author.split(" <")[0] for author in package["authors"]],
            "repository": package["repository"],
            "root": Path(package["manifest_path"]).parent,
            "here": package["source"] is None,
        }
        for package in packages
        if (package["name"], f"v{package['version']}") in linked and package["name"] != "sozu-garden"
    ]
    texts = script.Texts()
    try:
        lines = script.crates_section(crates, script.Tables(without_text=WITHOUT_TEXT), texts)
    except script.Refusal as refusal:
        sys.exit(f"error: {refusal}")
    apache = texts.add(script.read(script.TEXTS / "Apache-2.0.txt"))
    libc = [texts.add(script.read(path)) for path in (HERE / "wasi-libc.txt", script.TEXTS / "musl.txt")]
    builtins = [texts.add(script.read(script.TEXTS / name)) for name in ("compiler-builtins.txt", "libm.txt")]
    lines += [
        "The Rust standard library",
        "  licence: MIT OR Apache-2.0",
        "  Copyright: The Rust Project Developers (see https://thanks.rust-lang.org)",
        f"  {apache}, and for compiler-builtins and libm: {', '.join(builtins)}",
        "",
        "wasi-libc",
        "  licence: MIT, with parts under BSD-2-Clause, CC0 and the MIT licence of musl",
        f"  {', '.join(libc)}",
        "",
    ]
    for number, text in enumerate(texts.texts, 1):
        lines += [f"{f'---- text {number} ':-<80}", "", text, ""]
    head = [
        "What `garden.wasm` links",
        "========================",
        "",
        "`garden.wasm` is a part of Sōzu, under the AGPL-3.0. Its source is in `www/wasm`,",
        "in https://github.com/sozu-proxy/sozu. It links the software below.",
        "",
    ]
    return "\n".join(head + lines)


def main():
    cargo("build", *LINKED, "--release", "--target", TARGET)
    metadata = json.loads(cargo("metadata", *LINKED, "--format-version", "1", "--filter-platform", TARGET))
    built = Path(metadata["target_directory"]) / TARGET / "release/sozu_garden.wasm"
    if "--check" in sys.argv:
        return print(built)
    library = HERE.parent / "lib"
    shutil.copyfile(built, library / "garden.wasm")
    (library / "garden.LICENSE.txt").write_text(licences(metadata["packages"]), encoding="utf-8")
    print(f"{library / 'garden.wasm'}: {built.stat().st_size} bytes")


if __name__ == "__main__":
    main()
