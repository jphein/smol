#!/usr/bin/env bash
# test_check_embassy_time_gate.sh — proves tools/check_embassy_time_gate.py can FAIL (#514).
#
# Each arm mutates a COPY of rust/clock/{Cargo.toml,src/main.rs} into one of the shapes that moves
# embassy-time out from under the `wifi` gate (or blinds the checker), and asserts the checker goes
# red FOR THE RIGHT REASON — not merely red. The last arm is a no-false-red arm: a feature that
# enables `wifi` may also name embassy-time.
#
# SAFETY: every arm works on a copy under mktemp; the real tree is never in a writable position.
# TMPDIR defaults to the repo's gitignored tmp/ (JP directive 2026-08-25).
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CHK="$ROOT/tools/check_embassy_time_gate.py"
if [ -z "${TMPDIR:-}" ]; then
  mkdir -p "$ROOT/tmp" && TMPDIR="$ROOT/tmp" && export TMPDIR
fi
pass=0; fail=0
ok(){ pass=$((pass+1)); echo "ok   - $1"; }
no(){ fail=$((fail+1)); echo "FAIL - $1"; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

seed() {
  rm -rf "$work/tree"
  mkdir -p "$work/tree/rust/clock/src"
  cp "$ROOT/rust/clock/Cargo.toml" "$work/tree/rust/clock/Cargo.toml"
  cp "$ROOT/rust/clock/src/main.rs" "$work/tree/rust/clock/src/main.rs"
}

patch1() {   # patch1 <abs-file> <old>TAB<new>
  python3 - "$1" "$2" <<'PY'
import sys
path, spec = sys.argv[1], sys.argv[2]
old, new = spec.split("\t")
s = open(path).read()
if old not in s:
    sys.exit(f"fixture setup failed: {old!r} not found — this test needs updating")
open(path, "w").write(s.replace(old, new, 1))
PY
}

# arm <name> <want-rc> <want-substring> <file-rel-to-rust/clock> <old>TAB<new> [<file> <old>TAB<new>]
arm() {
  local name="$1" want_rc="$2" want="$3"; shift 3
  seed
  while [ $# -ge 2 ]; do
    if ! patch1 "$work/tree/rust/clock/$1" "$2"; then no "$name (fixture setup)"; return; fi
    shift 2
  done
  local out rc
  out="$("$CHK" "$work/tree" 2>&1)"; rc=$?
  if [ "$rc" != "$want_rc" ]; then no "$name: rc $rc, want $want_rc — $out"; return; fi
  case "$out" in *"$want"*) ok "$name (rc=$rc)" ;; *) no "$name: rc right, WRONG REASON — $out" ;; esac
}

T=$'\t'
WIFI_ENTRY='    "dep:embassy-time",'
HW_HEAD='hw = ['
DEP_DECL='embassy-time = { version = "0.5", optional = true, features = ["log"] }'
ENTRY='    embassy_futures::block_on(run(()))'

echo "== baseline: the real tree must satisfy the invariant =="
out="$("$CHK" "$ROOT" 2>&1)"; rc=$?
if [ "$rc" = 0 ]; then ok "unmodified tree: $out"; else no "unmodified tree FAILS: $out"; fi

echo "== hazard arms: embassy-time leaves the wifi gate =="
arm "moved from wifi to hw" 1 "feature \`hw\` activates dep:embassy-time" \
  Cargo.toml "${WIFI_ENTRY}${T}" Cargo.toml "${HW_HEAD}${T}${HW_HEAD}\"dep:embassy-time\", "
arm "added to hw, kept in wifi" 1 "feature \`hw\` activates dep:embassy-time" \
  Cargo.toml "${HW_HEAD}${T}${HW_HEAD}\"dep:embassy-time\", "
arm "non-weak embassy-time/<feat> in hw" 1 "feature \`hw\` activates embassy-time/defmt" \
  Cargo.toml "${HW_HEAD}${T}${HW_HEAD}\"embassy-time/defmt\", "
arm "made unconditional" 1 "is not \`optional = true\`" \
  Cargo.toml "${DEP_DECL}${T}embassy-time = { version = \"0.5\", features = [\"log\"] }"
arm "the reason is printed, not just the rule" 1 "convert that entry point off \`block_on\` first" \
  Cargo.toml "${HW_HEAD}${T}${HW_HEAD}\"dep:embassy-time\", "

echo "== fail-closed arms: the checker cannot see =="
arm "block_on entry gone" 2 "no longer contains \`block_on(run(\`" \
  src/main.rs "${ENTRY}${T}    loop {}"
arm "block_on entry commented out" 2 "no longer contains \`block_on(run(\`" \
  src/main.rs "${ENTRY}${T}    // embassy_futures::block_on(run(()))"
arm "dependency removed" 2 "no \`embassy-time\` dependency found" \
  Cargo.toml "${DEP_DECL}${T}"
arm "wifi no longer lists it" 2 "no longer lists \`dep:embassy-time\`" \
  Cargo.toml "${WIFI_ENTRY}${T}"

echo "== no-false-red arms =="
arm "a feature that implies wifi may name it" 0 "activated only under \`wifi\`" \
  Cargo.toml "espnow = [\"wifi\", ${T}espnow = [\"wifi\", \"embassy-time/defmt\", "
arm "a weak embassy-time?/<feat> outside wifi is not activation" 0 "activated only under \`wifi\`" \
  Cargo.toml "${HW_HEAD}${T}${HW_HEAD}\"embassy-time?/defmt\", "

echo
echo "$pass passed, $fail failed"
[ "$fail" = 0 ]
