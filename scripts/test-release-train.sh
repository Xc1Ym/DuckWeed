#!/usr/bin/env bash
# Regression tests for scripts/release-train.sh.
#
# Every case builds a throwaway git repository, because the script always works
# on the repository that contains it. CI runs this on Linux; it needs only git
# and bash.
set -euo pipefail
cd "$(dirname "$0")/.."

SCRIPT="$PWD/scripts/release-train.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

failed=0
pass() { printf '  ok   %s\n' "$*"; }
fail() { printf '  FAIL %s\n' "$*" >&2; failed=1; }

# new_repo <dir>: a clean repository whose manifest says 0.1.0 and whose tip is
# tagged v0.1.0, with the release train script committed like the real repo.
new_repo() {
    local dir="$1"
    mkdir -p "$dir/scripts"
    cp "$SCRIPT" "$dir/scripts/release-train.sh"
    cat >"$dir/Cargo.toml" <<'EOF'
[workspace.package]
version = "0.1.0"
EOF
    git -C "$dir" init -q -b main
    git -C "$dir" config user.name test
    git -C "$dir" config user.email test@example.com
    git -C "$dir" add -A
    git -C "$dir" commit -q -m initial
    git -C "$dir" tag -a v0.1.0 -m v0.1.0
}

# merge_pr <dir> <number>: land a throwaway branch with the merge commit a pull
# request merge creates on main.
merge_pr() {
    local dir="$1" number="$2"
    git -C "$dir" checkout -q -b "pr-$number" main
    git -C "$dir" commit -q --allow-empty -m "feat: change $number"
    git -C "$dir" checkout -q main
    git -C "$dir" merge -q --no-ff "pr-$number" \
        -m "Merge pull request #$number from test/pr-$number"
}

plan() { bash "$1/scripts/release-train.sh" plan; }

echo "== merge counting =="
dir="$TMP/inner"
new_repo "$dir"
# A pull request branch that merged main into itself adds a merge commit to the
# graph, but not to the first-parent line of main.
git -C "$dir" checkout -q -b pr-1 main
git -C "$dir" commit -q --allow-empty -m "feat: one"
git -C "$dir" checkout -q main
git -C "$dir" commit -q --allow-empty -m "docs: main moves on"
git -C "$dir" checkout -q pr-1
git -C "$dir" merge -q --no-ff main -m "Merge branch 'main' into pr-1"
git -C "$dir" checkout -q main
git -C "$dir" merge -q --no-ff pr-1 -m "Merge pull request #1 from test/pr-1"
out="$(plan "$dir")"
if grep -qx 'merges=1' <<<"$out"; then
    pass "a merge inside a pull request branch is not counted"
else
    fail "a merge inside a pull request branch is not counted (got: $out)"
fi

dir="$TMP/ten"
new_repo "$dir"
for number in $(seq 1 10); do
    merge_pr "$dir" "$number"
done
out="$(plan "$dir")"
if grep -qx 'merges=10' <<<"$out"; then
    pass "ten merged pull requests are counted"
else
    fail "ten merged pull requests are counted (got: $out)"
fi
if grep -qx 'next_version=0.1.1' <<<"$out"; then
    pass "the next version bumps the patch number"
else
    fail "the next version bumps the patch number (got: $out)"
fi

echo "== guards =="
dir="$TMP/drift"
new_repo "$dir"
sed -i.bak 's/^version = "0.1.0"/version = "0.2.0"/' "$dir/Cargo.toml" &&
    rm -f "$dir/Cargo.toml.bak"
if plan "$dir" >/dev/null 2>&1; then
    fail "a manifest that disagrees with the last tag is rejected"
else
    pass "a manifest that disagrees with the last tag is rejected"
fi

dir="$TMP/taken"
new_repo "$dir"
git -C "$dir" checkout -q -b side main
git -C "$dir" tag -a v0.1.1 -m v0.1.1
git -C "$dir" checkout -q main
if plan "$dir" >/dev/null 2>&1; then
    fail "an already existing next tag is rejected"
else
    pass "an already existing next tag is rejected"
fi

dir="$TMP/dirty"
new_repo "$dir"
touch "$dir/untracked.txt"
if bash "$dir/scripts/release-train.sh" bump 0.1.1 >/dev/null 2>&1; then
    fail "bump refuses a dirty tree"
else
    pass "bump refuses a dirty tree"
fi

if [ "$failed" -ne 0 ]; then
    echo "release train tests failed" >&2
    exit 1
fi
echo "release train tests passed"
