#!/usr/bin/env bash
# lint_chips.sh — #544. `cargo clippy -D warnings` on every NON-CANONICAL chip that
# `tools/build-matrix.toml` declares `checks = true`, from the same manifest feed check_chips.sh
# reads (`build_matrix.py chip-checks`).
#
# ── THE QUESTION THIS ANSWERS, AND THE ONE IT DOES NOT ────────────────────────────────────────
# "Does code that only a non-canonical chip compiles carry a warning?" — and nothing else.
#
# Two arms already existed, each correct, and neither could see that:
#   * `tools/gate.sh fw` runs `clippy -D warnings` crossed with every tier, on the CANONICAL chip
#     only (#343). Code behind `#[cfg(feature = "esp32s3")]` is not compiled there at all.
#   * `tools/check_chips.sh` compiles every chip, with `cargo check` and NO `-D warnings`. Its
#     question is "does the source compile for this chip", and it deliberately stays that way: a
#     lint and a compile error are two different answers, and one exit code cannot carry both.
# So an S3-only warning was in nobody's field of view. Found as `unused import: time::Rate`
# (src/main.rs) sitting in a `checks = true` chip that PARITY.md records booting on real hardware,
# while the same import on the C3 would have been a hard gate failure.
#
# The canonical chip is NOT linted here: `gate.sh fw` already does it, across every tier. Only the
# chip's `chip-checks` feature set is linted (one tier per chip, the same one check_chips.sh
# compiles) — S3-only code behind a further tier gate (e.g. `tapstone`) is compiled by
# `tools/build_hand.sh` but linted by nothing yet.
#
# ⚠️ The S3 is linted by ITS toolchain's clippy — espup's fork, pinned OLDER than `stable` (see
# rust/clock/rust-toolchain.toml). Shared code can therefore trip a lint here that the canonical
# chip's newer clippy does not fire: on first run, `nonminimal_bool` (sigil.rs) and
# `collapsible_match` (familiar/mod.rs) alongside the two genuinely S3-only warnings. That is still
# a warning in the S3 build; rewrite the code so both clippys accept it.
#
# RETIRED BY: `[chip.esp32s3] builds = true` (its `blocked_on` names the CI-runner toolchain as the
# only remaining blocker). Once a chip is in CI's tier matrix it is linted there and leaves this arm.
#
# ── SKIP IS NOT PASS ──────────────────────────────────────────────────────────────────────────
# A chip whose toolchain is not installed (the S3's `+esp`, from espup) is SKIPPED and printed in
# yellow — the instrument is absent, which is not a defect in the tree and not a clean lint either.
# Exit codes are kept apart so a caller cannot confuse the two:
#     0  every chip that ran linted clean (some may have SKIPPED — they are printed)
#     1  a chip has a warning/error, or its .cargo/config.toml is stale (#280)
#     2  setup error (no crate dir, no manifest)
#     3  NOTHING was linted — every requested chip's toolchain is absent
# `--require-toolchains` turns a SKIP into a failure, for a caller whose job IS to have the
# toolchain (`tools/gate.sh hand`, the serialhub merge-gate arm that has espup): there, absence is a defect.
#
# Proof the arm can see: tools/test_lint_chips.sh plants an S3-only warning and asserts this script
# goes red on it (and skips, not passes, when `+esp` is absent).
#
# USAGE:  tools/lint_chips.sh [--require-toolchains] [chip ...]   # default: every non-canonical
#                                                                 # `checks = true` chip
# Env:    CARGO (default cargo), CARGO_TARGET_DIR honoured.
# ⚠️ Heavy (one clippy per chip, strictly one at a time — see check_chips.sh's header for why).
set -uo pipefail   # NOT -e: a failing clippy is DATA here.

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CRATE="$ROOT/rust/clock"
MATRIX="$ROOT/tools/build_matrix.py"
CARGO="${CARGO:-cargo}"
# shellcheck source=/dev/null
. "$ROOT/tools/assert_cargo_config.sh"

require=0
[ "${1:-}" = "--require-toolchains" ] && { require=1; shift; }
want=("$@")

LINT_TMP="$ROOT/tmp"   # in the repo, never /tmp (JP 2026-08-25); git-ignored
mkdir -p "$LINT_TMP" || { echo "lint_chips: cannot create $LINT_TMP" >&2; exit 2; }
export TMPDIR="$LINT_TMP"

canon="$("$MATRIX" canonical-chip 2>/dev/null)" || canon=""
[ -n "$canon" ] || { echo "lint_chips: could not resolve meta.canonical_chip" >&2; exit 2; }
rows="$("$MATRIX" chip-checks)" || { echo "lint_chips: build_matrix.py chip-checks failed" >&2; exit 2; }

# rust-toolchain.toml resolves by DIRECTORY (check_chips.sh's header): every cargo runs in the crate.
cd "$CRATE" || { echo "lint_chips: no crate dir at $CRATE" >&2; exit 2; }

pass=0 fail=0 skip=0 linted=0
while IFS=$'\t' read -r chip target expect toolchain build_std opt_level features; do
    [ -n "$chip" ] || continue
    [ "$toolchain" = "-" ] && toolchain=""
    [ "$build_std" = "-" ] && build_std=""
    [ "$opt_level" = "-" ] && opt_level=""
    if [ ${#want[@]} -gt 0 ]; then
        found=0
        for w in "${want[@]}"; do [ "$w" = "$chip" ] && found=1; done
        [ $found -eq 1 ] || continue
    elif [ "$chip" = "$canon" ]; then
        continue   # gate.sh fw lints it, across every tier
    fi
    # A chip declared `checks = false` does not compile; there is nothing to lint. check_chips.sh
    # owns asserting that it still fails.
    [ "$expect" = "check" ] || continue

    # Same toolchain probe as check_chips.sh, including its END-OF-LINE case (espup installs a bare
    # `esp` with no host-triple suffix).
    if [ -n "$toolchain" ] && ! rustup toolchain list 2>/dev/null | grep -qE "^${toolchain}( |-|\$)"; then
        if [ $require -eq 1 ]; then
            printf '  \033[31mFAIL\033[0m %-9s %s — toolchain `+%s` not installed, and this caller requires it\n' \
                   "$chip" "$target" "$toolchain"
            fail=$((fail + 1))
        else
            printf '  \033[33mSKIP\033[0m %-9s %s — toolchain `+%s` not installed (espup): NOT linted\n' \
                   "$chip" "$target" "$toolchain"
            skip=$((skip + 1))
        fi
        continue
    fi

    if ! assert_cargo_config "$chip"; then
        printf '  \033[31mFAIL\033[0m %-9s %s — .cargo/config.toml is stale for this chip (#280)\n' \
               "$chip" "$target"
        fail=$((fail + 1)); continue
    fi

    # The invocation is check_chips.sh's, with `clippy --release … -- -D warnings` in place of
    # `check`: --release because that is the profile gate.sh's clippy loop lints the canonical chip
    # under (cfg(debug_assertions) code differs), --locked for #526. Env (SMOL_CHIP, build-std,
    # opt_level) is env-scoped per invocation for check_chips.sh's reasons.
    args=(clippy --release --locked --no-default-features --features "${chip},${features}" --target "$target")
    [ -n "$toolchain" ] && args=("+${toolchain}" "${args[@]}")
    run_env=(SMOL_CHIP="$chip")
    [ -n "$opt_level" ] && run_env+=(CARGO_PROFILE_RELEASE_OPT_LEVEL="$opt_level")
    if [ -n "$build_std" ]; then
        # shellcheck disable=SC1090
        [ -f "$HOME/export-esp.sh" ] && . "$HOME/export-esp.sh" >/dev/null 2>&1
        run_env+=(CARGO_UNSTABLE_BUILD_STD="$build_std")
    fi

    log="$LINT_TMP/lint-chips-${chip}.log"
    printf '  .... %-9s %s\033[2K\r' "$chip" "$target"
    env "${run_env[@]}" "$CARGO" "${args[@]}" -- -D warnings >"$log" 2>&1
    rc=$?
    linted=$((linted + 1))
    if [ $rc -eq 0 ]; then
        printf '  \033[32mok  \033[0m %-9s %s — clippy -D warnings clean\n' "$chip" "$target"
        pass=$((pass + 1))
    else
        n=$(grep -E '^error' "$log" | grep -vc 'could not compile')
        printf '  \033[31mFAIL\033[0m %-9s %s — %d diagnostic(s) under -D warnings: %s\n' \
               "$chip" "$target" "$n" "$log"
        grep -E -A2 '^error' "$log" | grep -v 'could not compile' | head -12 | sed 's/^/         /'
        fail=$((fail + 1))
    fi
done <<< "$rows"

echo "  chip lint: $pass clean · $fail wrong · $skip skipped (toolchain absent) · $linted actually linted"
[ $fail -eq 0 ] || exit 1
if [ $linted -eq 0 ]; then
    if [ $skip -gt 0 ]; then
        echo "  nothing was linted — every requested chip's toolchain is absent (SKIP, not a pass)" >&2
        exit 3
    fi
    echo "  nothing to lint — no matching non-canonical \`checks = true\` chip; refusing to report success" >&2
    exit 1
fi
exit 0
