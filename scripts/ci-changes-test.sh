#!/usr/bin/env bash
# Tests scripts/ci-changes.sh in a throwaway repository under a temporary
# directory, removed on exit; the checkout is never touched. Runs under
# macOS's bash 3.2.
#
#   scripts/ci-changes-test.sh
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/ci-changes.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
failures=0

git_() {
  GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid \
    GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid \
    git -C "$work/repo" "$@"
}

# commit <path>: adds or changes a file, commits, prints the new SHA.
commit() {
  mkdir -p "$work/repo/$(dirname "$1")"
  echo "$RANDOM" >> "$work/repo/$1"
  git_ add -- "$1"
  git_ commit -q -m "change $1"
  git_ rev-parse HEAD
}

# merge_pr <base> <path...>: a pull request's checkout, the merge of a branch
# changing those paths into <base> (so HEAD^1 is the base).
merge_pr() {
  local base="$1"; shift
  git_ checkout -q --detach "$base"
  git_ checkout -q -b "pr$RANDOM"
  local p
  for p in "$@"; do commit "$p" > /dev/null; done
  local head; head="$(git_ rev-parse HEAD)"
  git_ checkout -q --detach "$base"
  git_ merge -q --no-ff --no-edit "$head"
}

# expect <name> <want "rust docs"> <env...>: runs the script from the
# repository with the given environment and compares its outputs.
expect() {
  local name="$1" want="$2"; shift 2
  local outfile="$work/out" got status=0
  : > "$outfile"
  (cd "$work/repo" && env GITHUB_OUTPUT="$outfile" "$@" "$script" > /dev/null 2>&1) || status=$?
  if [ "$status" -ne 0 ]; then
    got="exit $status"
  else
    got="$(sed -n 's/^rust=//p' "$outfile") $(sed -n 's/^docs=//p' "$outfile")"
  fi
  if [ "$got" = "$want" ]; then
    echo "ok   $name"
  else
    echo "FAIL $name: expected '$want', got '$got'"
    failures=$((failures + 1))
  fi
}

mkdir -p "$work/repo"
git_ init -q -b main
root="$(commit README.md)"
code="$(commit src/lib.rs)"

# Pull requests.
merge_pr "$code" docs/guide.md README.md
expect "docs-only pull request runs the docs scans" "false true" GITHUB_EVENT_NAME=pull_request DRAFT=false
merge_pr "$code" docs/guide.md src/main.rs
expect "pull request with code runs the Rust jobs" "true false" GITHUB_EVENT_NAME=pull_request DRAFT=false
merge_pr "$code" docs/admin-api.openapi.yaml
expect "the OpenAPI spec counts as code" "true false" GITHUB_EVENT_NAME=pull_request DRAFT=false
merge_pr "$code" .github/workflows/ci.yml
expect "a workflow counts as code" "true false" GITHUB_EVENT_NAME=pull_request
merge_pr "$code" "docs/odd name é.md"
expect "a path git quotes counts as code" "true false" GITHUB_EVENT_NAME=pull_request
# A rename lists both paths, so code moved into docs/ is still code.
git_ checkout -q --detach "$code"
git_ checkout -q -b "pr$RANDOM"
mkdir -p "$work/repo/docs"
git_ mv src/lib.rs docs/lib.md
git_ commit -q -m "move code into docs"
moved="$(git_ rev-parse HEAD)"
git_ checkout -q --detach "$code"
git_ merge -q --no-ff --no-edit "$moved"
expect "code moved into docs/ counts as code" "true false" GITHUB_EVENT_NAME=pull_request DRAFT=false
merge_pr "$code" src/main.rs
expect "a draft runs neither" "false false" GITHUB_EVENT_NAME=pull_request DRAFT=true

# Pushes to main.
git_ checkout -q --detach "$code"
before="$(git_ rev-parse HEAD)"
merge_pr "$before" docs/a.md assets/x.svg .claude/plans/p.md
expect "docs-only push runs the docs scans" "false true" GITHUB_EVENT_NAME=push BEFORE="$before"
merge_pr "$before" docs/a.md Cargo.toml
expect "push with code runs the Rust jobs" "true false" GITHUB_EVENT_NAME=push BEFORE="$before"
merge_pr "$before" docs/a.md
expect "push from an empty before runs everything" "true false" GITHUB_EVENT_NAME=push BEFORE=
expect "push from an all-zero before runs everything" "true false" GITHUB_EVENT_NAME=push BEFORE=0000000000000000000000000000000000000000
expect "push from an unknown before runs everything" "true false" GITHUB_EVENT_NAME=push BEFORE=1234567890abcdef1234567890abcdef12345678
# A force-push: the old tip is not an ancestor of the new one.
git_ checkout -q --detach "$root"
gone="$(commit docs/b.md)"
git_ checkout -q --detach "$code"
commit docs/c.md > /dev/null
expect "push whose before is not an ancestor runs everything" "true false" GITHUB_EVENT_NAME=push BEFORE="$gone"
expect "a draft flag on a push is ignored" "true false" GITHUB_EVENT_NAME=push BEFORE="$gone" DRAFT=true

# Other events and missing inputs.
expect "another event runs everything" "true false" GITHUB_EVENT_NAME=workflow_dispatch
expect "no event name fails" "exit 1" GITHUB_EVENT_NAME=

if [ "$failures" -ne 0 ]; then
  echo "$failures failed"
  exit 1
fi
echo "all passed"
