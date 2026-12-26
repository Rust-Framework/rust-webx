#!/usr/bin/env bash
# -----------------------------------------------------------------------------
# Cross-repo pairing gate: rust-webx x local rust-ef checkout.
#
# Why: rust-ef is released first (2.9.1) and rust-webx 2.9.1 consumes it from
# crates.io. This script proves that the webx workspace and the
# rust-webx-idempotency-ef adapter compile -- and that the adapter's SQLite tests
# pass -- against a *local*
# rust-ef tree before that tree is published. It is intentionally not a
# substitute for CI: it does not check rust-ef's semver gate or the published
# crates.io artifacts, and it does not run Postgres/MySQL (see the real-database
# CI job). The evidence boundary is documented in docs/design/compatibility.md.
#
# Usage:
#   RUST_EF_PATH=/path/to/rust-ef bash scripts/check-pairing-rust-ef.sh
#   bash scripts/check-pairing-rust-ef.sh /path/to/rust-ef
#
# What it does:
#   1. resolves the local rust-ef family manifests (`rust-ef`, `rust-ef-sqlite`,
#      `rust-ef-postgres`, `rust-ef-mysql`, `rust-ef-macros`) and the sibling
#      `rust-core` checkout that the local rust-ef workspace pins by path
#      (`[workspace.dependencies] rust-core = { path = "../rust-dix/crates/core" }`);
#   2. writes a throwaway `[patch.crates-io]` config outside the repository (all
#      family crates plus `rust-core`, so the registry family crates cannot pull a
#      second, registry copy of `rust-ef` / `rust-core`) and reconciles Cargo.lock
#      so the local trees are actually used;
#   3. runs `cargo check --workspace --locked` on the root workspace and
#      `cargo test -p rust-webx-idempotency-ef` for the published
#      `rust-webx-idempotency-ef` adapter (crates/ef/idempotency, a root
#      workspace member since 2.16.0);
#   4. always restores the original Cargo.lock on exit (trap), leaving the
#      working tree byte-identical.
#
# Exit codes: 0 = pairing verified, 2 = usage/precondition error, other = the
# underlying cargo command failed.
# -----------------------------------------------------------------------------
set -euo pipefail
cd "$(dirname "$0")/.."

usage() {
    awk 'NR > 2 && /^#/ { line = $0; sub(/^# ?/, "", line); print line; next } NR > 2 { exit }' "$0"
}

die() {
    echo "check-pairing-rust-ef: $*" >&2
    exit 2
}

case "${1:-}" in
    -h | --help)
        usage
        exit 0
        ;;
esac

RUST_EF_PATH="${1:-${RUST_EF_PATH:-}}"
[ -n "$RUST_EF_PATH" ] || die "set RUST_EF_PATH to the rust-ef repository root (or pass it as the first argument)"
command -v cargo >/dev/null 2>&1 || die "cargo is not on PATH"

# Git Bash hands over Windows-style paths (`D:\...`); convert for `cd` and later
# back to a TOML-friendly form via `cygpath -m`.
if command -v cygpath >/dev/null 2>&1; then
    RUST_EF_PATH="$(cygpath -u "$RUST_EF_PATH")"
fi
[ -d "$RUST_EF_PATH" ] || die "rust-ef checkout not found: $RUST_EF_PATH"
[ -f "$RUST_EF_PATH/Cargo.toml" ] || die "$RUST_EF_PATH has no Cargo.toml -- is it the rust-ef repository root?"

PY=""
for candidate in python3 python; do
    if command -v "$candidate" >/dev/null 2>&1 && "$candidate" -c "import sys, json, tomllib" >/dev/null 2>&1; then
        PY="$candidate"
        break
    fi
done
[ -n "$PY" ] || die "python3 (3.11+, for tomllib) is required to read cargo metadata and Cargo.lock"

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/rust-webx-pairing.XXXXXX")" || die "cannot create a temporary directory"
LOCK_BACKUP=""
cleanup() {
    if [ -n "$LOCK_BACKUP" ] && [ -f "$LOCK_BACKUP" ]; then
        cp "$LOCK_BACKUP" Cargo.lock
        echo "check-pairing-rust-ef: restored the original Cargo.lock"
    elif [ -f Cargo.lock ]; then
        # The workspace had no lockfile before this run; do not leave the
        # reconciliation behind.
        rm -f Cargo.lock
    fi
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

if [ -f Cargo.lock ]; then
    cp Cargo.lock "$TMP_DIR/Cargo.lock.original"
    LOCK_BACKUP="$TMP_DIR/Cargo.lock.original"
fi

WEBX_VERSION="$(sed -n -E 's/^version = "(.*)"/\1/p' Cargo.toml | head -1 | tr -d '\r')"
[ -n "$WEBX_VERSION" ] || die "cannot read the workspace version from rust-webx/Cargo.toml"

# -- 1. Locate the rust-ef family and rust-core manifests ---------------------
if ! cargo metadata --manifest-path "$RUST_EF_PATH/Cargo.toml" --no-deps --format-version 1 \
    > "$TMP_DIR/ef-metadata.json" 2> "$TMP_DIR/ef-metadata.err"; then
    cat "$TMP_DIR/ef-metadata.err" >&2
    die "cargo metadata failed for $RUST_EF_PATH"
fi
if ! "$PY" - "$TMP_DIR/ef-metadata.json" "$RUST_EF_PATH" > "$TMP_DIR/ef-paths.txt" <<'PY'; then
import json
import sys
import tomllib
from pathlib import Path

meta = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
ef_root = Path(sys.argv[2])
packages = {package["name"]: package for package in meta.get("packages", [])}
family = [
    "rust-ef",
    "rust-ef-sqlite",
    "rust-ef-postgres",
    "rust-ef-mysql",
    "rust-ef-macros",
]
missing = [name for name in family if name not in packages]
if missing:
    sys.exit("missing workspace package(s): " + ", ".join(missing))
print(packages["rust-ef"]["version"])
for name in family:
    print(f"{name}={Path(packages[name]['manifest_path']).parent}")
# The local rust-ef workspace pins `rust-core` to the sibling rust-dix checkout
# by path; patching only the registry rust-core would leave two `rust_core`
# copies in the graph and break the webx error conversions.
workspace = tomllib.loads((ef_root / "Cargo.toml").read_text(encoding="utf-8"))
core = workspace.get("workspace", {}).get("dependencies", {}).get("rust-core", {})
core_path = core.get("path") if isinstance(core, dict) else None
if core_path:
    resolved = (ef_root / core_path).resolve()
    if not (resolved / "Cargo.toml").is_file():
        sys.exit(f"rust-core path {core_path} from {ef_root}/Cargo.toml does not exist ({resolved})")
    print(f"rust-core={resolved}")
PY
    die "$RUST_EF_PATH does not look like the rust-ef workspace (need rust-ef and its provider/macros crates)"
fi

# Convert a path to a TOML-friendly form (forward slashes, escaped quotes).
toml_path() {
    local path="$1"
    if command -v cygpath >/dev/null 2>&1; then
        path="$(cygpath -m "$path")"
    fi
    printf '%s' "$path" | sed -e 's|\\|/|g' -e 's|"|\\"|g'
}

# First line is the rust-ef version; each following line is `crate=path`.
EF_VERSION=""
PATCH_NAMES=()
PATCH_ENTRIES=""
while IFS= read -r line; do
    line="${line%$'\r'}"
    [ -n "$line" ] || continue
    if [ -z "$EF_VERSION" ]; then
        EF_VERSION="$line"
        continue
    fi
    name="${line%%=*}"
    path="${line#*=}"
    PATCH_NAMES+=("$name")
    PATCH_ENTRIES+="$(printf '%s = { path = "%s" }' "$name" "$(toml_path "$path")")"$'\n'
done < "$TMP_DIR/ef-paths.txt"
[ -n "$EF_VERSION" ] && [ "${#PATCH_NAMES[@]}" -gt 0 ] \
    || die "could not resolve rust-ef package paths from $RUST_EF_PATH"

# -- 2. Throwaway [patch.crates-io] config (never written into the repo) -----
{
    echo "[patch.crates-io]"
    printf '%s' "$PATCH_ENTRIES"
} > "$TMP_DIR/patch.toml"

PATCH_CONFIG="$TMP_DIR/patch.toml"
cat <<EOF
check-pairing-rust-ef: pairing rust-ef $EF_VERSION (local) with rust-webx $WEBX_VERSION
  patched crates : ${PATCH_NAMES[*]}
  patch config   : $PATCH_CONFIG (temporary; Cargo.lock is restored on exit)
EOF
if [ "$EF_VERSION" != "$WEBX_VERSION" ]; then
    echo "check-pairing-rust-ef: note: version skew (rust-ef $EF_VERSION vs rust-webx $WEBX_VERSION); releases are paired 1:1 (rust-ef 2.9.1 -> rust-webx 2.9.1)."
fi

# -- 3. Reconcile Cargo.lock, then require the patch to be in the graph ------
# Cargo.lock is shared by every cargo invocation in this working tree (other
# builds included). Snapshot the reconciled lock and restore it before each
# `--locked` step so a concurrent re-resolve cannot invalidate the run; the trap
# still restores the caller's original lock on exit.
PAIRED_LOCK="$TMP_DIR/Cargo.lock.paired"

# Succeeds when every patched crate resolves to a path package (no registry
# copy left in the lock) and `rust-ef` carries the local checkout's version.
lock_is_paired() {
    "$PY" - "$1" "$EF_VERSION" "${PATCH_NAMES[@]}" <<'PY'
import sys
import tomllib
from pathlib import Path

lock = tomllib.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
version = sys.argv[2]
wanted = set(sys.argv[3:])
found = set()
for package in lock.get("package", []):
    name = package.get("name")
    if name not in wanted:
        continue
    if "source" in package:
        raise SystemExit(1)
    if name == "rust-ef" and package.get("version") != version:
        raise SystemExit(1)
    found.add(name)
if not wanted.issubset(found):
    raise SystemExit(1)
PY
}

seed_paired_lock() {
    local attempt args=() name
    for name in "${PATCH_NAMES[@]}"; do
        args+=(-p "$name")
    done
    for attempt in 1 2 3; do
        if cargo --config "$PATCH_CONFIG" update "${args[@]}" \
            > "$TMP_DIR/update.log" 2>&1 && lock_is_paired Cargo.lock; then
            cp Cargo.lock "$PAIRED_LOCK"
            return 0
        fi
        sleep 1
    done
    return 1
}

# Run a cargo command that must see the reconciled lock. A concurrent cargo
# invocation can rewrite Cargo.lock between steps, so restore the snapshot and
# retry a few times before treating the failure as real.
run_locked() {
    local attempt
    for attempt in 1 2 3; do
        cp "$PAIRED_LOCK" Cargo.lock
        if "$@"; then
            return 0
        fi
        echo "check-pairing-rust-ef: cargo failed; Cargo.lock may have been re-resolved concurrently -- retrying (${attempt}/3)" >&2
        sleep 2
    done
    return 1
}

echo "check-pairing-rust-ef: [1/3] reconciling Cargo.lock with the local patch"
if ! seed_paired_lock; then
    if [ -f "$TMP_DIR/update.log" ]; then
        cat "$TMP_DIR/update.log" >&2
    fi
    die "cargo update failed or the [patch.crates-io] entries were not used; an offline machine must prime the registry cache first (run 'cargo fetch' once)"
fi

echo "check-pairing-rust-ef: [2/3] cargo check --workspace --locked"
if ! run_locked cargo --config "$PATCH_CONFIG" check --workspace --locked; then
    die "cargo check --workspace --locked failed (see the cargo output above)"
fi

# `rust-webx-idempotency-ef` is a root workspace member (crates/ef/idempotency);
# resolve the patched graph for it there.
if ! run_locked cargo --config "$PATCH_CONFIG" tree \
    -p rust-webx-idempotency-ef --depth 1 \
    > "$TMP_DIR/tree.txt" 2> "$TMP_DIR/tree.err"; then
    cat "$TMP_DIR/tree.err" >&2
    die "cargo tree failed for rust-webx-idempotency-ef"
fi
if grep -q "was not used in the crate graph" "$TMP_DIR/tree.err"; then
    cat "$TMP_DIR/tree.err" >&2
    die "the [patch.crates-io] entries were not used -- rust-webx is not actually built against the local rust-ef tree"
fi
if ! grep -Fq "rust-ef v$EF_VERSION (" "$TMP_DIR/tree.txt"; then
    cat "$TMP_DIR/tree.txt" >&2
    die "rust-webx-idempotency-ef does not resolve the local rust-ef@$EF_VERSION (patch not applied)"
fi

# -- 4. Adapter tests against the patched ORM -------------------------------
echo "check-pairing-rust-ef: [3/3] cargo test -p rust-webx-idempotency-ef"
if ! run_locked cargo --config "$PATCH_CONFIG" test -p rust-webx-idempotency-ef; then
    die "cargo test -p rust-webx-idempotency-ef failed (see the cargo output above)"
fi

echo "check-pairing-rust-ef: pairing verified -- rust-webx $WEBX_VERSION compiles against rust-ef $EF_VERSION and rust-webx-idempotency-ef tests pass."
echo "check-pairing-rust-ef: evidence boundary: local rust-ef source tree only; crates.io artifacts, rust-ef's semver gate and real Postgres/MySQL are covered by other CI jobs."
