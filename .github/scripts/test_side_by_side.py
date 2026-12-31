#!/usr/bin/env python3
"""Run the test programs of a `cargo test` side by side.

    python3 .github/scripts/test_side_by_side.py [--in-turn DIRECTORY]... -- ARGUMENTS

ARGUMENTS are those of `cargo test`, which runs one program after the other. Most
simulations play on one thread, so a machine of sixteen processors waited for one of
them. Here half of the processors have a program each.

The programs of the packages in the directories given by `--in-turn` never run beside each
other: they wait in real time, and a machine that is too busy makes them late.

The output is the one of `cargo test`: a line that names a program, then all that it
printed, once it is over. `check_parity.py tests` reads there which tests ran. The
examples of the documentation are not such programs: `cargo test --doc` runs them.
"""

import argparse
import collections
import concurrent.futures
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import threading
import time

Program = collections.namedtuple("Program", "directory name title path")


def compile_programs(arguments):
    """Compile the test programs of the packages that `arguments` select."""
    command = ["cargo", "test", *arguments, "--no-run"]
    # Warnings and errors still go to the log, as text.
    command.append("--message-format=json-render-diagnostics")
    cargo = subprocess.run(command, stdout=subprocess.PIPE, check=False)
    if cargo.returncode != 0:
        sys.exit(cargo.returncode)
    programs = []
    for message in map(json.loads, cargo.stdout.splitlines()):
        if message["reason"] != "compiler-artifact" or not message["profile"]["test"]:
            continue
        target = message["target"]
        directory = pathlib.Path(message["manifest_path"]).resolve().parent
        title = str(pathlib.Path(target["src_path"]).resolve().relative_to(directory))
        if "test" not in target["kind"]:
            title = f"unittests {title}"
        programs.append(Program(directory, target["name"], title, message["executable"]))
    return sorted(programs)


class Report:
    """What the log says, one program at a time."""

    def __init__(self):
        self.lock = threading.Lock()
        self.running = []
        self.failed = []

    def start(self, program):
        with self.lock:
            self.running.append(program.name)

    def end(self, program, code, seconds, output):
        with self.lock:
            self.running.remove(program.name)
            if code != 0:
                self.failed.append(program.name)
            path = os.path.relpath(program.path)
            self.write(f"     Running {program.title} ({path})\n".encode())
            self.write(output)
            others = ", ".join(self.running) or "nothing"
            self.write(f"== {program.name}: {seconds:.1f} s, still running: {others}\n".encode())

    @staticmethod
    def write(text):
        sys.stdout.buffer.write(text)
        sys.stdout.buffer.flush()


def run(programs, report):
    """Run `programs` one after the other, each in the directory of its package."""
    for program in programs:
        report.start(program)
        start = time.monotonic()
        with tempfile.TemporaryFile() as output:
            code = subprocess.run(
                [program.path],
                cwd=program.directory,
                env={**os.environ, "CARGO_MANIFEST_DIR": str(program.directory)},
                stdin=subprocess.DEVNULL,
                stdout=output,
                stderr=subprocess.STDOUT,
                check=False,
            ).returncode
            output.seek(0)
            report.end(program, code, time.monotonic() - start, output.read())


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--in-turn", action="append", default=[], metavar="DIRECTORY")
    parser.add_argument("arguments", nargs="+", metavar="ARGUMENTS")
    options = parser.parse_args()
    programs = compile_programs(options.arguments)
    alone = {pathlib.Path(directory).resolve() for directory in options.in_turn}
    missing = alone - {program.directory for program in programs}
    if missing or not programs:
        sys.exit(f"no test program in {', '.join(map(str, missing)) or 'these packages'}")
    lanes = [[program for program in programs if program.directory in alone]]
    lanes += [[program] for program in programs if program.directory not in alone]
    at_a_time = max(2, len(os.sched_getaffinity(0)) // 2)
    print(f"== {len(programs)} programs, {at_a_time} at a time", flush=True)
    report = Report()
    with concurrent.futures.ThreadPoolExecutor(at_a_time) as pool:
        for lane in [pool.submit(run, lane, report) for lane in lanes]:
            lane.result()
    if report.failed:
        sys.exit(f"failed: {', '.join(report.failed)}")


if __name__ == "__main__":
    main()
