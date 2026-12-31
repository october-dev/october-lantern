#!/usr/bin/env bash
# Prints changed=true when a pull request touches the Mac or desktop UI, so CI renders the `screens`
# artifact (#23). CI checks out the merge commit and its parent; the first parent is the base branch.
set -euo pipefail
cd "$(dirname "$0")/.."
changed=false
if [[ "${GITHUB_EVENT_NAME:-}" == pull_request ]] &&
  ! git diff --quiet HEAD^1 HEAD -- macos desktop scripts/screens-side-by-side.py scripts/ci-ui-changed.sh .github/workflows/ci.yml; then
  changed=true
fi
echo "changed=$changed"
