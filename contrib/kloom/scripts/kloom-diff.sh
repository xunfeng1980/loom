#!/usr/bin/env bash
# Check the K corpus against its expected results and compare a cursor
# program with the Rust interpreter. Missing K tools or divergence fail CI.

set -euo pipefail

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "${REPO_ROOT}"

# Ensure K tools are on PATH (nix profile or system).
if [ -f /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh ]; then
    . /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh
fi

KLOOM_DIR="${REPO_ROOT}/contrib/kloom"
REFERENCE_MANIFEST="${REPO_ROOT}/contrib/l2core-reference/Cargo.toml"
KLOOM_SRC="${KLOOM_DIR}/src/kloom.k"
KLOOM_DEF="${KLOOM_DIR}/.build"
TEST_DIR="${KLOOM_DIR}/tests/semantics"
TMPDIR="${KLOOM_DIR}/.tmp"

if [ -t 1 ] && command -v tput >/dev/null 2>&1; then
    GRN="$(tput setaf 2)"
    RED="$(tput setaf 1)"
    RST="$(tput sgr0)"
else
    GRN=""
    RED=""
    RST=""
fi

ok() { echo "${GRN}[PASS]${RST} $*"; }
fail() { echo "${RED}[FAIL]${RST} $*" >&2; exit 1; }
info() { echo "[INFO] $*"; }

mkdir -p "${TMPDIR}"

# ---------------------------------------------------------------------------
# Step 0: Verify K tools are available
# ---------------------------------------------------------------------------
if ! command -v kompile >/dev/null 2>&1; then
    fail "kompile not found. Install K Framework (e.g. nix profile install nixpkgs#kframework)"
fi
if ! command -v krun >/dev/null 2>&1; then
    fail "krun not found. Install K Framework."
fi

# ---------------------------------------------------------------------------
# Step 1: kompile kloom.k if needed
# ---------------------------------------------------------------------------
if [ ! -d "${KLOOM_DEF}" ] || [ "${KLOOM_SRC}" -nt "${KLOOM_DEF}/timestamp" ]; then
    info "kompile ${KLOOM_SRC} (Haskell backend) ..."
    kompile "${KLOOM_SRC}" --backend haskell -o "${KLOOM_DEF}"
    touch "${KLOOM_DEF}/timestamp"
    ok "kompile"
else
    ok "kloom definition up to date"
fi

# ---------------------------------------------------------------------------
# Step 2: Run krun on each semantics test, extract K trace
# ---------------------------------------------------------------------------
info "Running kloom semantics tests ..."
results="${TMPDIR}/semantics.results"
: > "$results"
for testfile in "${TEST_DIR}"/*.kloom; do
    [ -f "$testfile" ] || continue
    basename="$(basename "$testfile" .kloom)"
    ktrace="${TMPDIR}/${basename}.k.trace"

    if krun "$testfile" --definition "${KLOOM_DEF}" \
        --output pretty \
        > "${TMPDIR}/${basename}.krun.out" 2>/dev/null; then
        # Extract trace from <events> cell in pretty output.
        awk '
            /<events>/{in_events=1; next}
            /<\/events>/{in_events=0; next}
            in_events {
                gsub(/^ *ListItem \( /, "");
                gsub(/ \)$/, "");
                gsub(/ : /, ":");
                print;
            }
        ' "${TMPDIR}/${basename}.krun.out" > "$ktrace"

        # krun can exit successfully with an unfinished or rejected program.
        status=$(awk '/<status>/ {getline; print $1}' "${TMPDIR}/${basename}.krun.out")
        appends=$(awk '/^append-(value|null):/ {n++} END {print n+0}' "$ktrace")
        printf '%s %s %s\n' "$basename" "$status" "$appends" >> "$results"
    else
        fail "${basename} — krun failed"
    fi
done
LC_ALL=C sort -o "$results" "$results"
diff -u "$TEST_DIR/expected.txt" "$results" || fail "unexpected K status or append count"
ok "K corpus status and append counts"

# ---------------------------------------------------------------------------
# Step 3: Compare K with the explicitly selected legacy reference crate.
# This gate does not require LLVM or make the reference a production dependency.
# ---------------------------------------------------------------------------
if [[ ! -f "${REFERENCE_MANIFEST}" ]]; then
    fail "TODO: contrib/l2core-reference/Cargo.toml is required; K/Rust differential tests were not run"
fi
cargo test --manifest-path "${REFERENCE_MANIFEST}" --release --locked --no-default-features --lib kloom_harness
cargo test --manifest-path "${REFERENCE_MANIFEST}" --release --locked --no-default-features --test verified_loops -- --include-ignored
info "Comparing K traces with the reference Substrait Kernel corpus ..."
LOOM_PARITY=k cargo test --manifest-path "${REFERENCE_MANIFEST}" --locked --release --no-default-features --test semantic_parity
ok "kloom reference differential gate completed"
