#!/usr/bin/env bash
# The verdict of a whole workflow, as one check that a branch rule can require.
#
#   NEEDS='${{ toJSON(needs) }}' MAY_SKIP='job-id …' merge_gate.sh <workflow file>
#
# The last job of `ci.yml`, `grpc-e2e.yml` and `protocol-services.yml`, always
# under the id `merge-gate`, runs it. A merge queue merges as soon as the
# required checks pass, so what those checks leave out is merged untested:
#
#   - The job needs every other job of its workflow. This script compares that
#     list with the workflow file, so a job added without it fails here.
#   - It carries `if: ${{ always() }}`. GitHub counts a skipped required check
#     as a success, and without `always()` one failed job skips this one.
#   - A job passes with the result `success`. `skipped` counts only for the
#     jobs of MAY_SKIP, those the workflow skips on purpose for this event. An
#     allowed failure (`continue-on-error`) is already a `success` here, but
#     such a cell that reaches its time limit is `cancelled` and refused.
#   - Its name is unique across the workflows, because a rule names a check and
#     not a workflow: `Parity (tests)` exists three times and cannot be one.
#
# The settings of the queue that this relies on:
#
#   - "Only merge non-failing pull requests" stays on. A group starts from the
#     one ahead of it, so `Doc citations` and `Parity (source)` compare a pull
#     request with those ahead of it, and do not report again what they broke.
#   - The status check timeout covers the wait for a machine too: over 77 runs,
#     the last job a merge waits for ended 25 minutes after the trigger at best
#     and 218 at worst.
set -euo pipefail

workflow=$1

needed=$(jq -c 'keys' <<<"$NEEDS")
declared=$(yq -o=json '.jobs | keys' "$workflow" | jq -c '. - ["merge-gate"] | sort')
if [ "$needed" != "$declared" ]; then
  echo "::error file=$workflow::merge-gate must need every other job of the workflow"
  echo "needed:   $needed"
  echo "declared: $declared"
  exit 1
fi

refused=$(jq -r --arg may_skip "${MAY_SKIP:-}" '
  ($may_skip | split(" ")) as $may_skip
  | to_entries[]
  | .key as $job
  | select(.value.result != "success"
      and (.value.result != "skipped" or ($may_skip | index($job)) == null))
  | "\($job): \(.value.result)"
' <<<"$NEEDS")
if [ -n "$refused" ]; then
  echo "::error::this workflow did not pass"
  echo "$refused"
  exit 1
fi

echo "OK: every job of $workflow passed or was skipped on purpose."
jq -r 'to_entries[] | "\(.key): \(.value.result)"' <<<"$NEEDS"
