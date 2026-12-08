#!/usr/bin/env bash
# Release train helpers for the patch releases described in
# docs-public/development.md: count the merges that queued up since the last
# `v<version>` tag and apply the version bump release.yml expects.
#
# .github/workflows/release-train.yml drives these commands; the same commands
# work locally for a dry run:
#
#   bash scripts/release-train.sh plan        # merges, current version, next version
#   bash scripts/release-train.sh bump 0.1.6  # apply the bump (writes the tree)
#
# The counting rule is first-parent merge commits, which is what merging a pull
# request creates on `main`: a pull request branch that merged main into itself
# adds a merge commit to the graph but must not inflate the count. Squash and
# rebase merges create no merge commit, so the count would stall if the
# repository switched merge strategy.
set -euo pipefail
cd "$(dirname "$0")/.."

MANIFEST="Cargo.toml"
LOCKFILE="Cargo.lock"
# Every tracked place that spells the current version out. README.md is left
# alone on purpose: it must not be edited without an explicit request.
DOC_FILES=(docs-public/development.md docs-public/usage.md)
WORKSPACE_CRATES=(duckweed-cli duckweed-core harness-llm)

die() {
    printf 'release-train: %s\n' "$*" >&2
    exit 1
}

workspace_version() {
    sed -n 's/^version = "\(.*\)"/\1/p' "$MANIFEST" | head -n 1
}

last_release_tag() {
    local ref="${1:-HEAD}"
    git describe --tags --abbrev=0 --match 'v[0-9]*' "$ref" 2>/dev/null ||
        die "no v<version> tag is reachable from $ref"
}

bump_patch() {
    local major minor patch
    IFS=. read -r major minor patch <<<"$1"
    [[ "$major" =~ ^[0-9]+$ && "$minor" =~ ^[0-9]+$ && "$patch" =~ ^[0-9]+$ ]] ||
        die "version $1 is not a plain major.minor.patch number"
    printf '%s.%s.%s\n' "$major" "$minor" "$((patch + 1))"
}

# plan [<ref>]: print the release train state as `key=value` lines. Fails when
# the manifest and the last tag disagree, because that state needs a human.
cmd_plan() {
    local ref="${1:-HEAD}" tag current next merges
    tag="$(last_release_tag "$ref")"
    current="$(workspace_version)"
    [ "v$current" = "$tag" ] ||
        die "workspace version $current does not match the latest tag $tag"
    next="$(bump_patch "$current")"
    if git rev-parse -q --verify "refs/tags/v$next" >/dev/null; then
        die "tag v$next already exists"
    fi
    merges="$(git rev-list --count --first-parent --merges "$tag..$ref")"
    printf 'merges=%s\nlast_tag=%s\ncurrent_version=%s\nnext_version=%s\n' \
        "$merges" "$tag" "$current" "$next"
}

# bump <version>: rewrite the workspace version and refresh Cargo.lock. cargo
# owns the lock file, so only the workspace members are re-resolved and the
# dependency versions the release was tested against stay pinned.
cmd_bump() {
    local next="${1:-}" current file crate
    [ -n "$next" ] || die "usage: release-train.sh bump <version>"
    current="$(workspace_version)"
    [ "$next" != "$current" ] || die "workspace version is already $current"
    [ -z "$(git status --porcelain)" ] || die "working tree is not clean"
    if git rev-parse -q --verify "refs/tags/v$next" >/dev/null; then
        die "tag v$next already exists"
    fi

    # The version lives in the workspace manifest and in two documentation
    # examples; bump all of them so the docs cannot drift from the tag.
    perl -pi -e "s/^version = \"\Q$current\E\"/version = \"$next\"/" "$MANIFEST"
    for file in "${DOC_FILES[@]}"; do
        perl -pi -e "s/v\Q$current\E/v$next/g" "$file"
    done
    cargo update --workspace --quiet
    for crate in "${WORKSPACE_CRATES[@]}"; do
        block="$(grep -A1 "^name = \"$crate\"\$" "$LOCKFILE")"
        case "$block" in
        *"version = \"$next\""*) ;;
        *) die "$LOCKFILE still has the old $crate version" ;;
        esac
    done

    printf 'bumped %s -> %s\n' "$current" "$next"
    git diff --stat
}

case "${1:-}" in
plan)
    shift
    cmd_plan "${1:-HEAD}"
    ;;
bump)
    shift
    cmd_bump "${1:-}"
    ;;
*)
    die "usage: release-train.sh plan [<ref>] | bump <version>"
    ;;
esac
