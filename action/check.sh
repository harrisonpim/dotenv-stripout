#!/usr/bin/env bash
# Run dotenv-stripout with ARGS if given, else check what the event brought in:
# a pull request's commits (BASE..HEAD), a push's (BEFORE..SHA, or the tree of
# SHA when BEFORE is unknown), or else the tree of HEAD.
set -euo pipefail

if [ -n "${ARGS:-}" ]; then
  read -r -d '' -a args <<<"$ARGS" || true
  exec dotenv-stripout "${args[@]}"
fi

has_commit() { git cat-file -e "$1^{commit}" 2>/dev/null; }

# Only the whole history is sure to reach a range's merge base, so unshallow
# rather than guess a depth.
if [ "$(git rev-parse --is-shallow-repository)" = true ]; then
  git fetch --quiet --unshallow --no-tags origin || {
    echo "::error::could not fetch the history to check; check out with fetch-depth: 0"
    exit 3
  }
fi

# Fetch commits no branch reaches, e.g. a pull request's head when
# pull_request_target checks out the base. Best effort: git reports what's
# still missing.
fetch_missing() {
  for commit; do
    has_commit "$commit" || git fetch --quiet --no-tags origin "$commit" || true
  done
}

case "${EVENT_NAME:-}" in
  pull_request | pull_request_target)
    fetch_missing "$BASE" "$HEAD"
    set -- --range "$BASE..$HEAD"
    ;;
  push)
    # BEFORE is all zeros for a new branch, and may be gone after a force push.
    if [[ ! ${BEFORE:-} =~ ^0*$ ]] && fetch_missing "$BEFORE" && has_commit "$BEFORE"; then
      set -- --range "$BEFORE..$SHA"
    else
      set -- --rev "$SHA"
    fi
    ;;
  *) set -- --rev HEAD ;;
esac
# On GitHub Actions, check reports with annotations.
echo "dotenv-stripout check $*"
exec dotenv-stripout check "$@"
