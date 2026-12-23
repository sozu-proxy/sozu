# Declared changes

One TOML file per pull request that means to change something the initial state had: a test moved or
removed, an assertion that states something else, a configuration key renamed. The check prints the
block to paste. [`doc/testing.md`](../../../doc/testing.md#parity-with-the-initial-state) explains
when one is needed, and the header of `.github/scripts/check_parity.py` lists the kinds.

A file is named after its pull request, `<number>-<subject>.toml`, so that two of them never conflict.
