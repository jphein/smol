#!/usr/bin/env bash
# test_check_timer_gate.sh — #514. Prove `tools/check_timer_gate.py` can FAIL, one way at a time,
# and that it fails with the RIGHT finding. A pin that is never seen to refuse is a comment.
#
# Fixtures are tiny synthetic manifests, not copies of rust/clock/Cargo.toml, so they cannot go
# green because the real file changed. The real file is checked once, last, as the live case.
# Text only: no cargo. Exit 0 all arms behaved; 1 otherwise.
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
CK="$HERE/check_timer_gate.py"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
note() { printf '   \033[32mok\033[0m   %s\n' "$1"; pass=$((pass + 1)); }
oops() { printf '   \033[31mFAIL\033[0m %s\n' "$1"; fail=$((fail + 1)); }

# manifest NAME DEP_SPEC  then the [features] body on stdin
manifest() {
  { printf '[package]\nname = "x"\nversion = "0.1.0"\n\n[dependencies]\n%s\n\n[features]\n' "$2"; cat; } > "$TMP/$1.toml"
}
OPT='embassy-time = { version = "0.5", optional = true }'

# expect NAME WANT_RC [SUBSTRING]
expect() {
  local out rc
  out=$(python3 -B "$CK" "$TMP/$1.toml" 2>&1); rc=$?
  if [ "$rc" -ne "$2" ]; then oops "$1: exit $rc, wanted $2 :: $out"; return; fi
  if [ -n "${3:-}" ] && ! printf '%s' "$out" | grep -qF -- "$3"; then oops "$1: no '$3' in :: $out"; return; fi
  note "$1 (exit $rc)"
}

manifest good "$OPT" <<'EOF'
default = ["hw"]
hw = []
wifi = ["hw", "dep:embassy-time"]
espnow = ["wifi", "embassy-time/log"]
EOF
expect good 0 "enabled only under"

manifest moved_to_hw "$OPT" <<'EOF'
default = ["hw"]
hw = ["dep:embassy-time"]
wifi = ["hw"]
EOF
expect moved_to_hw 1 "feature \`hw\` enables"

manifest via_default "$OPT" <<'EOF'
default = ["hw", "dep:embassy-time"]
hw = []
wifi = ["hw", "dep:embassy-time"]
EOF
expect via_default 1 "feature \`default\` enables"

manifest unconditional 'embassy-time = { version = "0.5" }' <<'EOF'
hw = []
wifi = ["hw"]
EOF
expect unconditional 1 "not \`optional = true\`"

manifest bare_version 'embassy-time = "0.5"' <<'EOF'
wifi = []
EOF
expect bare_version 1 "not \`optional = true\`"

manifest slash_activates "$OPT" <<'EOF'
hw = ["embassy-time/log"]
wifi = ["hw", "dep:embassy-time"]
EOF
expect slash_activates 1 "feature \`hw\` enables"

manifest transitive "$OPT" <<'EOF'
io = ["mid"]
mid = ["dep:embassy-time"]
wifi = ["dep:embassy-time"]
EOF
expect transitive 1 "feature \`io\` enables"

manifest question_forwards_only "$OPT" <<'EOF'
hw = ["embassy-time?/log"]
wifi = ["hw", "dep:embassy-time"]
EOF
expect question_forwards_only 0

{ printf '[package]\nname = "x"\nversion = "0.1.0"\n\n[target.riscv32imc-unknown-none-elf.dependencies]\nembassy-time = "0.5"\n\n[features]\nwifi = []\n'; } > "$TMP/target_table.toml"
expect target_table 1 "target.riscv32imc-unknown-none-elf.dependencies"

printf 'not [ toml\n' > "$TMP/broken.toml"
expect broken 2

# The live case: the real manifest holds today.
out=$(python3 -B "$CK" 2>&1); rc=$?
if [ "$rc" -eq 0 ]; then note "rust/clock/Cargo.toml holds"; else oops "rust/clock/Cargo.toml :: $out"; fi

printf '%d ok, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
