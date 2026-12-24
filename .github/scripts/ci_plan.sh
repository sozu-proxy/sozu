#!/usr/bin/env bash
# How many of the tests of `ci.yml` this event needs: writes `tests=short`,
# `tests=full` or `tests=none` for `$GITHUB_OUTPUT`, and the reason on stderr.
# The box above the `plan` job says what each one runs.
#
# Every doubt ends in `full`: a commit reaches `main` untested only if this
# script says `none`, so `none` needs the proof that a merge group tested that
# very commit. A merge that went around the queue, a push by an administrator
# and a queue that is turned off all get the full run.
set -euo pipefail

answer() {
  echo "$2" >&2
  echo "tests=$1"
  exit 0
}

# The queue moves `main` to the commit it tested. The gate of the pull request
# has the same name and covers a short run, hence the search by event.
queue_tested() {
  local run verdict
  run=$(gh api "repos/$GITHUB_REPOSITORY/actions/workflows/ci.yml/runs?event=merge_group&head_sha=$GITHUB_SHA&per_page=1" \
    --jq '.workflow_runs[0].id // empty') || return 1
  [ -n "$run" ] || return 1
  verdict=$(gh api "repos/$GITHUB_REPOSITORY/actions/runs/$run/jobs?per_page=100" \
    --jq '.jobs[] | select(.name == "Merge gate (CI)") | .conclusion') || return 1
  [ "$verdict" = success ]
}

case "$GITHUB_EVENT_NAME:$GITHUB_REF" in
  pull_request:*)
    answer short "a pull request: the merge queue runs the rest" ;;
  push:refs/heads/main)
    queue_tested || answer full "no merge group tested $GITHUB_SHA"
    answer none "a merge group tested $GITHUB_SHA" ;;
  *)
    answer full "event $GITHUB_EVENT_NAME on $GITHUB_REF" ;;
esac
