#!/usr/bin/env bash
# test_lint_chips.sh — #544. Prove tools/lint_chips.sh can SEE: that an S3-only warning turns it
# red, and that an absent toolchain is a SKIP rather than a pass. A green lint run on a clean tree
# shows nothing about whether the arm is looking (gate.sh's header argues this at length; the same
# reason test_byte_free.sh and test_stack_floor.sh exist).
#
#   tools/test_lint_chips.sh [--offline]
#
# Cases:
#   1. no toolchain    — a `rustup` shim lists no `esp`; lint_chips.sh must exit 3 (nothing linted),
#                        print SKIP, and never invoke cargo. No cargo, runs anywhere.
#   2. no toolchain, --require-toolchains — the same, but exit 1: the caller's job IS the toolchain.
#   3. control         — a MIRROR of the tree (tools/ + rust/, provisioned like CI) lints CLEAN on
#                        the S3. Without this, case 4's red could be a broken mirror, not the plant.
#   4. planted         — one unused `let` added to src/s3_oled.rs (compiled ONLY for the S3) in that
#                        mirror; lint_chips.sh must exit 1 and name it.
# 3 and 4 need espup's `+esp`. Without it they are SKIPPED, loudly, and the suite exits 3 — a
# suite that could not run its proof must not read as one that passed. `--offline` runs 1–2 only
# (the host arm of tools/gate.sh; the hand arm, which has espup, runs all four).
#
# The mirror lives in $ROOT/tmp (git-ignored) and the plant never touches your tree. It shares
# CARGO_TARGET_DIR with the real crate so registry deps are not rebuilt; the mirror's path crates
# have their own fingerprints (cargo keys them by path), so the two never clobber each other.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
offline=0
[ "${1:-}" = "--offline" ] && offline=1
pass=0 fail=0 skipped=0
note() { printf '   \033[32mok\033[0m   %s\n' "$1"; pass=$((pass + 1)); }
oops() { printf '   \033[31mFAIL\033[0m %s\n' "$1"; fail=$((fail + 1)); }

mkdir -p "$ROOT/tmp"
work="$(mktemp -d "$ROOT/tmp/test-lint-chips.XXXXXX")" || { echo "cannot create work dir" >&2; exit 2; }
trap 'rm -rf "$work"' EXIT

# ── 1/2: no toolchain ─────────────────────────────────────────────────────────────────────────
shim="$work/shim"; mkdir -p "$shim"
printf '#!/bin/sh\necho "stable-x86_64-unknown-linux-gnu (default)"\n' >"$shim/rustup"
printf '#!/bin/sh\necho called >>"%s"\nexit 0\n' "$work/cargo-called" >"$shim/cargo"
chmod +x "$shim/rustup" "$shim/cargo"

out="$(PATH="$shim:$PATH" CARGO="$shim/cargo" "$ROOT/tools/lint_chips.sh" esp32s3 2>&1)"; rc=$?
if [ "$rc" != 3 ]; then oops "no toolchain: expected exit 3 (nothing linted), got $rc"
elif ! printf '%s' "$out" | grep -q 'SKIP.*esp32s3.*NOT linted'; then oops "no toolchain: no SKIP line for esp32s3"
elif [ -e "$work/cargo-called" ]; then oops "no toolchain: cargo was invoked anyway"
else note "no toolchain — SKIP, exit 3, cargo never invoked"; fi

out="$(PATH="$shim:$PATH" CARGO="$shim/cargo" "$ROOT/tools/lint_chips.sh" --require-toolchains esp32s3 2>&1)"; rc=$?
if [ "$rc" != 1 ]; then oops "--require-toolchains: expected exit 1, got $rc"
elif ! printf '%s' "$out" | grep -q 'FAIL.*esp32s3.*requires it'; then oops "--require-toolchains: no FAIL line"
else note "no toolchain + --require-toolchains — FAIL, exit 1"; fi

# ── 3/4: control + planted, on a mirror ───────────────────────────────────────────────────────
if [ $offline -eq 1 ]; then
  :
elif ! rustup toolchain list 2>/dev/null | grep -qE '^esp( |-|$)'; then
  printf '   \033[33mSKIP\033[0m control + planted S3 warning — toolchain `+esp` not installed (espup)\n'
  skipped=2
else
  m="$work/mirror"; mkdir -p "$m"
  rsync -a --exclude target "$ROOT/tools" "$ROOT/rust" "$m/" || { oops "mirror: rsync failed"; m=""; }
  if [ -n "$m" ] && ! "$m/tools/ci_provision.sh" "$m/rust/clock" >/dev/null 2>&1; then
    oops "mirror: provisioning failed"; m=""
  fi
  if [ -n "$m" ]; then
    export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/rust/clock/target}"
    out="$("$m/tools/lint_chips.sh" esp32s3 2>&1)"; rc=$?
    if [ "$rc" != 0 ]; then
      oops "control: the unplanted mirror is not lint-clean (exit $rc) — case 4 would prove nothing"
      printf '%s\n' "$out" | tail -8 | sed 's/^/        /'
    else
      note "control — unplanted mirror lints clean on the S3"
      f="$m/rust/clock/src/s3_oled.rs"
      # Into the body of `set_pixel`, a function the S3 build compiles and the C3 never sees.
      if ! grep -q 'pub fn set_pixel(&mut self, x: u32, y: u32, on: bool) {' "$f"; then
        oops "planted: anchor \`set_pixel\` not found in s3_oled.rs — update this suite"
      else
        sed -i 's/pub fn set_pixel(&mut self, x: u32, y: u32, on: bool) {/&\n        let lint_chips_planted = 0u8;/' "$f"
        out="$("$m/tools/lint_chips.sh" esp32s3 2>&1)"; rc=$?
        if [ "$rc" != 1 ]; then oops "planted: expected exit 1, got $rc — the arm did not see an S3-only warning"
        elif ! grep -q 'lint_chips_planted' "$m/tmp/lint-chips-esp32s3.log"; then
          oops "planted: red, but not on the plant — $(printf '%s' "$out" | grep -m1 error)"
        else note "planted — an unused variable in S3-only code fails the arm"; fi
      fi
    fi
  fi
fi

printf '\n   %d ok, %d failed, %d skipped\n' "$pass" "$fail" "$skipped"
[ "$fail" -eq 0 ] || exit 1
[ "$skipped" -eq 0 ] || exit 3
exit 0
