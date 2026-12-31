#!/usr/bin/env bash
# How many of the tests of `ci.yml` this event needs: writes `tests=short`,
# `tests=full`, `tests=none` or `tests=site` for `$GITHUB_OUTPUT`, and the
# reason on stderr. The box above the `plan` job says what each one runs.
# `grpc-e2e.yml` and `protocol-services.yml` ask too, and look only for `site`.
#
# Every doubt ends in `full`: a commit reaches `main` untested only if this
# script says `none`, so `none` needs the proof that a merge group tested that
# very commit. A merge that went around the queue, a push by an administrator
# and a queue that is turned off all get the full run. `site` needs the list of
# the files that changed, and every one of them in the site.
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

# Nothing of Sōzu is built from `www/`, and one test of Sōzu reads it:
# `crates/lib/tests/www_router_cases.rs` compares `www/test/router-cases.txt`
# with the router. A name that git has to quote does not start with `www/`, and a
# file that moves counts at both ends.
only_site() {
  local base=$1 files
  [ -n "$base" ] || return 1
  git cat-file -e "$base^{commit}" 2>/dev/null || git fetch --quiet --depth=1 origin "$base" || return 1
  files=$(git diff --name-only --no-renames "$base" HEAD --) || return 1
  [ -n "$files" ] || return 1
  ! grep -qvE '^www/' <<<"$files" && ! grep -qxF 'www/test/router-cases.txt' <<<"$files"
}

case "$GITHUB_EVENT_NAME:$GITHUB_REF" in
  pull_request:*)
    # The commit under test merges the branch into `main`, its first parent.
    only_site HEAD^1 && answer site "a pull request that changes only the site"
    answer short "a pull request: the merge queue runs the rest" ;;
  merge_group:*)
    only_site "${BASE_SHA:-}" && answer site "a merge group that changes only the site"
    answer full "a merge group" ;;
  push:refs/heads/main)
    queue_tested || answer full "no merge group tested $GITHUB_SHA"
    only_site "${BASE_SHA:-}" && answer site "a merge group tested $GITHUB_SHA, which changes only the site"
    answer none "a merge group tested $GITHUB_SHA" ;;
  *)
    answer full "event $GITHUB_EVENT_NAME on $GITHUB_REF" ;;
esac
