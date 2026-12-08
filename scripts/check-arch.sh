#!/usr/bin/env bash
# Architecture guard for the Duckweed workspace.
#
# The engine/front-end split introduced `duckweed-core`, and left
# `duckweed-cli` as one of two front-ends. These checks keep that
# layering from drifting back: they are cheap, run on every pull request and
# fail with a message that says what to do instead of just "wrong".
set -euo pipefail
cd "$(dirname "$0")/.."

SRC="crates/duckweed-cli/src"
CORE="crates/duckweed-core/src"
CLI_CRATE="crates/duckweed-cli"
CORE_CRATE="crates/duckweed-core"
FILE_LIMIT=1500
FANOUT_LIMIT=12
failed=0

pass() { printf '  ok   %s\n' "$*"; }
fail() { printf '  FAIL %s\n' "$*" >&2; failed=1; }

echo "== 1/12 file size (production lines) =="
for root in "$CORE" "$SRC"; do
    python3 - "$root" "$FILE_LIMIT" <<'PY' || failed=1
import pathlib, sys

src = pathlib.Path(sys.argv[1])
limit = int(sys.argv[2])
# Files that predate the limit. Their budget is frozen at today's size, so they
# may shrink but not grow; split them when they next need a real change.
budgets = {"mcp/oauth.rs": 1950, "skills.rs": 1650}


def production_lines(text: str) -> int:
    lines = text.splitlines()
    for index, line in enumerate(lines):
        if line.strip() != "mod tests {":
            continue
        start = index
        while start > 0 and lines[start - 1].strip().startswith("//"):
            start -= 1
        if start > 0 and lines[start - 1].strip() == "#[cfg(test)]":
            start -= 1
        return start
    return len(lines)


errors = []
for path in sorted(src.rglob("*.rs")):
    if path.name == "tests.rs":  # test-only files have no production code
        continue
    relative = str(path.relative_to(src))
    count = production_lines(path.read_text())
    budget = budgets.get(relative, limit)
    if count > budget:
        errors.append(f"{relative}: {count} production lines (budget {budget})")
if errors:
    print(f"    {src} has oversized files; split them by responsibility:", file=sys.stderr)
    for error in errors:
        print(f"      {error}", file=sys.stderr)
    sys.exit(1)
print(f"    {src}: every file within its budget (limit {limit})")
PY
done

echo "== 2/12 module fan-out =="
for root in "$CORE" "$SRC"; do
    python3 - "$root" "$FANOUT_LIMIT" <<'PY' || failed=1
import pathlib, re, sys

src = pathlib.Path(sys.argv[1])
limit = int(sys.argv[2])


def production_text(path: pathlib.Path) -> str:
    lines = path.read_text().splitlines()
    for index, line in enumerate(lines):
        if line.strip() != "mod tests {":
            continue
        start = index
        while start > 0 and lines[start - 1].strip().startswith("//"):
            start -= 1
        if start > 0 and lines[start - 1].strip() == "#[cfg(test)]":
            start -= 1
        return "\n".join(lines[:start])
    return "\n".join(lines)


errors = []
for path in sorted(src.rglob("*.rs")):
    if path.name == "tests.rs":
        continue
    relative = str(path.relative_to(src))
    text = production_text(path)
    # A front-end reaches the engine through `duckweed_core::`; the engine and
    # the front-end's own modules still use `crate::`. Both count as fan-out.
    modules = {name for name in re.findall(r"(?:crate|duckweed_core)::([a-z_]+)", text)}
    modules.discard(path.stem)
    if len(modules) > limit:
        errors.append(f"{relative}: {len(modules)} modules ({sorted(modules)})")
if errors:
    print(f"    {src} has files depending on too many modules; move orchestration into app/:", file=sys.stderr)
    for error in errors:
        print(f"      {error}", file=sys.stderr)
    sys.exit(1)
print(f"    {src}: every file depends on at most {limit} modules")
PY
done

echo "== 3/12 services are injected, never global =="
if grep -rIn "::current()" "$CORE" "$SRC" --include='*.rs' >/dev/null 2>&1; then
    fail "found a process-wide accessor; take the value from app::Services instead"
    grep -rIn "::current()" "$CORE" "$SRC" --include='*.rs' | sed 's/^/      /' >&2 || true
else
    pass "no ::current() accessors"
fi

echo "== 4/12 no mutable global registries =="
# There is no exemption any more: per-session state belongs to a service in
# app::Services (the MCP read-only hints live on their own McpHub).
if grep -rInE "^static .*(OnceLock|LazyLock)<(Mutex|RwLock)" "$CORE" "$SRC" --include='*.rs' >/dev/null 2>&1; then
    fail "a mutable global registry was added; put it in app::Services instead"
    grep -rInE "^static .*(OnceLock|LazyLock)<(Mutex|RwLock)" "$CORE" "$SRC" --include='*.rs' \
        | sed 's/^/      /' >&2 || true
else
    pass "services live in app::Services"
fi

echo "== 5/12 the TUI does not own session state =="
if grep -rInE "self\.(api_messages|streaming|compacting|abort|pending_tool_calls|steer|run_seq)\b" \
    "$SRC/tui" --include='*.rs' | grep -v "tests.rs" >/dev/null 2>&1; then
    fail "the TUI touched session state; use self.session.* instead"
    grep -rInE "self\.(api_messages|streaming|compacting|abort|pending_tool_calls|steer|run_seq)\b" \
        "$SRC/tui" --include='*.rs' | grep -v "tests.rs" | sed 's/^/      /' >&2 || true
else
    pass "session state only lives in app::session"
fi

echo "== 6/12 features do not depend on the TUI =="
if grep -rIn "crate::tui" "$CORE" "$SRC" --include='*.rs' | grep -v "^$SRC/tui/" | grep -v "$SRC/main.rs" >/dev/null 2>&1; then
    fail "a module outside tui/ imported it; depend on app/ instead"
    grep -rIn "crate::tui" "$CORE" "$SRC" --include='*.rs' | grep -v "^$SRC/tui/" | sed 's/^/      /' >&2 || true
else
    pass "the TUI is a leaf"
fi

echo "== 7/12 tool schemas are declared in one place =="
owners=$(grep -rIl "ToolDefinition::new" "$CORE" "$SRC" --include='*.rs' | wc -l | tr -d ' ')
if [ "$owners" -gt 4 ]; then
    fail "tool schemas spread over $owners files; built-in tools belong in tools/registry.rs"
else
    pass "built-in schemas stay in tools/ (plus MCP, plugins and the compactor)"
fi

echo "== 8/12 extension changes go through app::extensions =="
# Plugins feed hooks, skills and MCP servers at once. Mutating the registry (or
# reading the contributed server set) from a front-end is how the panel and
# `/plugin enable` drifted apart: the panel forgot to re-sync the MCP hub.
if grep -rInE "plugins::(set_enabled_in|remove_from|install_from_source|reload)\b|\.mcp_servers\(" \
    "$SRC/tui" "$SRC/plain.rs" --include='*.rs' | grep -v "tui/tests.rs" >/dev/null 2>&1; then
    fail "a front-end mutated plugins or read their MCP servers; call duckweed_core::app::extensions"
    grep -rInE "plugins::(set_enabled_in|remove_from|install_from_source|reload)\b|\.mcp_servers\(" \
        "$SRC/tui" "$SRC/plain.rs" --include='*.rs' | grep -v "tui/tests.rs" | sed 's/^/      /' >&2 || true
else
    pass "plugin and trust changes use app::extensions"
fi

echo "== 9/12 feature writes go through app use cases =="
# The front-ends render; the app layer owns the order of state updates. Reads
# (list, show, search) are allowed to call the feature directly.
WRITE_CALLS="skills::(install_from_url|install_from_path|set_env|rescan_default)\b|memory::tool_(save|remove)\b|trust::forget\b|\.connect(_all)?\(|\.(memory|search|plugins|trust|hooks)\.(update|set)\("
if grep -rInE "$WRITE_CALLS" "$SRC/tui" "$SRC/plain.rs" --include='*.rs' \
    | grep -v "tui/tests.rs" >/dev/null 2>&1; then
    fail "a front-end called a feature write; these belong in app/ use cases (see app/extensions.rs)"
    grep -rInE "$WRITE_CALLS" "$SRC/tui" "$SRC/plain.rs" --include='*.rs' \
        | grep -v "tui/tests.rs" | sed 's/^/      /' >&2 || true
else
    pass "feature writes go through app/ use cases"
fi

echo "== 10/12 the engine has no front-end dependency =="
# The terminal UI and the future web UI sit at the same layer. Anything visual
# that leaks into the engine would have to be duplicated by the other front-end.
# Scan the whole crate, not just *.rs: a front-end crate can also enter through
# `Cargo.toml`.
if grep -rInE "ratatui|crossterm" "$CORE_CRATE" >/dev/null 2>&1; then
    fail "duckweed-core referenced a terminal crate; the engine must stay front-end agnostic"
    grep -rInE "ratatui|crossterm" "$CORE_CRATE" | sed 's/^/      /' >&2 || true
else
    pass "no front-end dependency: duckweed-core references neither ratatui nor crossterm"
fi

echo "== 11/12 the engine does not reach back into a front-end =="
# `duckweed_cli` must not appear on either side (it is a binary crate), and the
# engine must not know the TUI's module path.
if grep -rIn "duckweed_cli" "$CORE_CRATE" "$CLI_CRATE" >/dev/null 2>&1; then
    fail "a crate named a front-end crate; front-ends and the engine stay independent"
    grep -rIn "duckweed_cli" "$CORE_CRATE" "$CLI_CRATE" | sed 's/^/      /' >&2 || true
elif grep -rIn "crate::tui" "$CORE_CRATE" >/dev/null 2>&1; then
    fail "duckweed-core referenced crate::tui; the engine does not know any front-end"
    grep -rIn "crate::tui" "$CORE_CRATE" | sed 's/^/      /' >&2 || true
else
    pass "neither crate reaches back into a front-end"
fi

echo "== 12/12 the testing feature stays test-only =="
# The five test-only constructors/mutators bypass the trust gate and the run
# state; a normal dependency (or a feature forwarding `dep/testing`) that
# enabled `testing` would ship them. Two checks: `cargo metadata` classifies
# manifest forms (quotes, table form, `target.` prefixes) and gives precise
# diagnostics for direct/forwarded enabling; `cargo tree` adds the resolved
# feature sets, catching indirect enabling through a feature alias the
# metadata view cannot see. `cargo tree` without `--target` covers the host
# platform only; that limitation is accepted (the CI runners are the targets
# this guard protects).
if python3 - <<'PY'
import json
import subprocess
import sys

result = subprocess.run(
    ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
    capture_output=True,
    text=True,
)
if result.returncode != 0:
    sys.stderr.write(result.stderr)
    print("    cargo metadata failed; the testing feature gate cannot be verified", file=sys.stderr)
    sys.exit(1)

metadata = json.loads(result.stdout)
packages = {package["name"]: package for package in metadata["packages"]}
problems = []
for package in metadata["packages"]:
    name = package["name"]
    for dependency in package.get("dependencies", []):
        kind = dependency.get("kind") or "normal"
        if kind != "dev" and "testing" in (dependency.get("features") or []):
            problems.append(f"{name} -> {dependency['name']} ({kind})")
    for feature, values in package.get("features", {}).items():
        for value in values:
            # `dependency/testing`, `dependency?/testing` and nested feature
            # forwards all end in `/testing`.
            if value.endswith("/testing"):
                problems.append(f"{name} feature {feature} forwards {value}")


def expand_features(package):
    """Every feature enabled by `default`, following intra-package forwards."""
    enabled = set()
    stack = list(package.get("features", {}).get("default", []))
    while stack:
        value = stack.pop()
        if value in enabled:
            continue
        enabled.add(value)
        if "/" not in value and value in package.get("features", {}):
            stack.extend(package["features"][value])
    return enabled


core = packages.get("duckweed-core")
if core is None:
    problems.append("duckweed-core package not found")
else:
    for value in sorted(expand_features(core)):
        if value == "testing" or value.endswith("/testing"):
            problems.append(f"duckweed-core default feature enables {value}")

# Resolved dependency graph: normal + build edges are what a release build
# carries (dev edges excluded). This sees indirect enabling through aliases.
tree = subprocess.run(
    [
        "cargo", "tree", "--workspace", "--locked", "-e", "normal,build",
        "--prefix", "none", "-f", "{p}|{f}",
    ],
    capture_output=True,
    text=True,
)
if tree.returncode != 0:
    sys.stderr.write(tree.stderr)
    print("    cargo tree failed; resolved features cannot be verified", file=sys.stderr)
    sys.exit(1)
workspace_names = set(packages)
for line in tree.stdout.splitlines():
    line = line.strip()
    if "|" not in line:
        continue
    head, features = line.rsplit("|", 1)
    name = head.split(" v", 1)[0].strip()
    if name not in workspace_names:
        continue
    features = features.strip()
    if features.endswith(" (*)"):
        features = features[: -len(" (*)")].rstrip()
    values = {value.strip() for value in features.split(",") if value.strip()}
    if "testing" in values:
        problems.append(f"{name} resolves testing")

if problems:
    print("    the testing feature is test-only and may not ship in a normal dependency:", file=sys.stderr)
    for problem in problems:
        print(f"      {problem}", file=sys.stderr)
    sys.exit(1)
PY
then
    pass "the testing feature is only enabled from [dev-dependencies]"
else
    fail "the testing feature escaped [dev-dependencies]; it is test-only"
fi

if [ "$failed" -ne 0 ]; then
    echo
    echo "Architecture guard failed. See docs-public/development.md for how to run the checks." >&2
    exit 1
fi
echo
echo "Architecture guard passed."
