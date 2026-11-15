#!/usr/bin/env bash
# Tests scripts/check-dco.sh against commits made for the test.
#
#   scripts/check-dco-test.sh
#
# The commits are built with `git commit-tree` on top of HEAD, so no
# branch, index or working file changes. They are left unreferenced, and
# git's garbage collection removes them. Runs under macOS's bash 3.2.
set -euo pipefail

cd "$(dirname "$0")/.."
check="scripts/check-dco.sh"
base="$(git rev-parse HEAD)"
tree="$(git rev-parse 'HEAD^{tree}')"
failures=0

# Prints the SHA of a new commit with the given author and message,
# whose parent is the first argument.
make_commit() {
  local parent="$1" name="$2" email="$3" message="$4"
  GIT_AUTHOR_NAME="$name" GIT_AUTHOR_EMAIL="$email" \
    GIT_COMMITTER_NAME="$name" GIT_COMMITTER_EMAIL="$email" \
    git commit-tree "$tree" -p "$parent" -m "$message"
}

# expect <pass|fail> <test name> <head>: runs the check on base..head.
expect() {
  local want="$1" name="$2" head="$3" got
  if "$check" "$base" "$head" >/dev/null 2>&1; then got=pass; else got=fail; fi
  if [[ "$got" == "$want" ]]; then
    echo "ok   $name"
  else
    echo "FAIL $name: expected $want, got $got"
    failures=$((failures + 1))
  fi
}

# Made-up people. The addresses are placeholders under the reserved
# .invalid domain, which can never receive mail.
ada="Ada Lovelace"
ada_email="ada@example.invalid"
signed="feat: a change

Signed-off-by: $ada <$ada_email>"

# Arrange each case, then act and assert through expect.
one_signed="$(make_commit "$base" "$ada" "$ada_email" "$signed")"
expect pass "passes a commit signed off by its author" "$one_signed"

unsigned="$(make_commit "$base" "$ada" "$ada_email" "feat: a change")"
expect fail "fails a commit with no sign-off" "$unsigned"

other="$(make_commit "$base" "$ada" "$ada_email" "feat: a change

Signed-off-by: Someone Else <else@example.invalid>")"
expect fail "fails a sign-off by someone other than the author" "$other"

in_body="$(make_commit "$base" "$ada" "$ada_email" "feat: a change

Signed-off-by: $ada <$ada_email> is mentioned here mid-paragraph,
and the message goes on after it.")"
expect fail "fails a sign-off that is not a trailer" "$in_body"

case_email="$(make_commit "$base" "$ada" "Ada@Example.Invalid" "$signed")"
expect pass "matches the email without regard to case" "$case_email"

co_author="$(make_commit "$base" "$ada" "$ada_email" "$signed
Co-Authored-By: A Helper <helper@example.invalid>")"
expect pass "passes a sign-off beside other trailers" "$co_author"

second_unsigned="$(make_commit "$one_signed" "$ada" "$ada_email" "fix: a follow-up")"
expect fail "fails when any commit in the range is unsigned" "$second_unsigned"

two_signed="$(make_commit "$one_signed" "$ada" "$ada_email" "$signed")"
expect pass "passes when every commit in the range is signed" "$two_signed"

merge="$(GIT_AUTHOR_NAME="$ada" GIT_AUTHOR_EMAIL="$ada_email" \
  GIT_COMMITTER_NAME="$ada" GIT_COMMITTER_EMAIL="$ada_email" \
  git commit-tree "$tree" -p "$one_signed" -p "$base" -m "Merge main")"
expect pass "skips merge commits" "$merge"

expect fail "fails an empty range" "$base"

if "$check" "$base" >/dev/null 2>&1; then
  echo "FAIL refuses a missing argument: it passed"
  failures=$((failures + 1))
else
  echo "ok   refuses a missing argument"
fi

if [[ "$failures" -ne 0 ]]; then
  echo "$failures test(s) failed" >&2
  exit 1
fi
echo "all DCO check tests passed"
