#!/usr/bin/env bash
# Decides which CI jobs run (.github/workflows/ci.yml, job `changes`), and
# writes `rust=` and `docs=` to $GITHUB_OUTPUT:
#   rust=true  the full Rust jobs (fmt, clippy, coverage, deny, MSRV, first run)
#   docs=true  only the docs scans (the change touches documentation alone)
#   both false a draft pull request: neither runs until it is ready for review
#
# Inputs, from the environment: GITHUB_EVENT_NAME, DRAFT ("true" for a draft
# pull request), BEFORE (a push's previous tip). Run from the checkout:
# HEAD is the commit under test (for a pull request, the merge of its head
# into the base, so HEAD^1 is the base).
#
# Anything this can't classify runs everything: an event other than a pull
# request or a push, a push with no usable BEFORE (empty, all zeros, missing
# from the clone, or not an ancestor of HEAD), a path git quotes, a file
# outside the documentation. A failed diff exits non-zero, which fails `ci`.
# scripts/ci-changes-test.sh tests it.
set -euo pipefail

out="${GITHUB_OUTPUT:?GITHUB_OUTPUT is not set}"
event="${GITHUB_EVENT_NAME:?GITHUB_EVENT_NAME is not set}"
draft="${DRAFT:-false}"
before="${BEFORE:-}"

emit() {
  echo "Full Rust jobs run: $1; docs scans run: $2"
  {
    echo "rust=$1"
    echo "docs=$2"
  } >> "$out"
}

base=""
case "$event" in
  pull_request)
    if [ "$draft" = true ]; then
      echo "Draft pull request: no Rust jobs until it is marked ready for review."
      emit false false
      exit 0
    fi
    base="HEAD^1"
    ;;
  push)
    if [ -n "$before" ] \
      && ! [[ "$before" =~ ^0+$ ]] \
      && git cat-file -e "$before^{commit}" 2>/dev/null \
      && git merge-base --is-ancestor "$before" HEAD; then
      base="$before"
    else
      echo "No usable previous commit for this push: everything runs."
    fi
    ;;
  *)
    echo "Event $event: everything runs."
    ;;
esac

if [ -z "$base" ]; then
  emit true false
  exit 0
fi

rust=false
# --no-renames: a move lists the old path as deleted and the new one as
# added, so code moved into docs/ still counts as code.
files="$(git diff --no-renames --name-only "$base" HEAD)"
while IFS= read -r file; do
  [ -n "$file" ] || continue
  echo "changed: $file"
  case "$file" in
    # tests/it/admin_api/spec.rs compares the route table with it.
    docs/admin-api.openapi.yaml) rust=true ;;
    docs/* | assets/* | .claude/* | *.md) ;;
    *) rust=true ;;
  esac
done <<< "$files"

if [ "$rust" = true ]; then
  emit true false
else
  emit false true
fi
