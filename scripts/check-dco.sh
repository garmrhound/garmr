#!/usr/bin/env bash
# Checks that every commit in a range carries a Developer Certificate of
# Origin sign-off from its author: a `Signed-off-by: Name <email>`
# trailer that matches the commit's author (`git commit -s` adds it).
# Merge commits are skipped. CI runs this on every pull request.
#
#   scripts/check-dco.sh BASE HEAD     # checks BASE..HEAD
#   scripts/check-dco.sh main HEAD     # before you open a pull request
#
# It prints only commit SHAs, never names or messages: in a CI log, text
# from a commit could be read as a workflow command. Runs under bash 3.2.
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "usage: scripts/check-dco.sh BASE HEAD" >&2
  exit 2
fi

# Resolves a commit, refusing anything that isn't one.
resolve() {
  git rev-parse --verify --quiet --end-of-options "$1^{commit}" || {
    echo "FAIL: not a commit: $2" >&2
    exit 2
  }
}

lower() { tr '[:upper:]' '[:lower:]'; }

base="$(resolve "$1" BASE)"
head="$(resolve "$2" HEAD)"

commits="$(git rev-list --no-merges "$base..$head")"
if [[ -z "$commits" ]]; then
  echo "FAIL: no commits to check in BASE..HEAD" >&2
  exit 1
fi

missing=0
checked=0
for commit in $commits; do
  checked=$((checked + 1))
  author="$(git log -1 --format='%an <%ae>' "$commit" | lower)"
  signoffs="$(git log -1 --format='%(trailers:key=Signed-off-by,valueonly,unfold)' "$commit" | lower)"
  if ! printf '%s\n' "$signoffs" | grep -qxF -- "$author"; then
    echo "missing sign-off: $commit" >&2
    missing=$((missing + 1))
  fi
done

if [[ "$missing" -ne 0 ]]; then
  cat >&2 <<'EOF'

Each commit needs a sign-off matching its author's name and email.
Sign the last commit with `git commit --amend -s --no-edit`, or every
commit on your branch with `git rebase --signoff main`, then force-push.
See CONTRIBUTING.md, "Developer Certificate of Origin".
EOF
  echo "FAIL: $missing of $checked commit(s) not signed off" >&2
  exit 1
fi
echo "ok: $checked commit(s) signed off"
