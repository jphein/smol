#!/usr/bin/env bash
# release_host.sh — release-targets.yml's work on a lane host, off GitHub Actions (JP 2026-12-15: Actions off on
# jphein repos; Flow 0d3d5064). It replaces the RUNNER and nothing else:
#   * the builds are tools/release_targets.sh with the workflow's three target groups, each staged in its own
#     set directory as the build jobs' upload-artifact steps did (riscv-artifacts, riscv-gui-artifacts,
#     s3-artifact), the GUI credential assertion sabotage-tested first as that job did;
#   * the publish is tools/publish_nightly.sh, unchanged: the same asset names, the per-run
#     SHA256SUMS-<date>-g<hash> manifest and the plain SHA256SUMS copy (docs/RELEASES.md). A release has no atomic
#     swap, so a killed publish can leave images without a manifest; a set counts as published only when its
#     manifest exists, and that is written after every image is verified (test_publish_nightly.sh kills it before
#     every change to the release).
# Run it through the heavy-job queue on a gate host (serialhub):
#   ~/Projects/dreamteam/scripts/heavy-run.sh --who <lane> -- bash tools/host/at_canonical.sh bash tools/release_host.sh
#
# MAIN ONLY (#571). It publishes the PUBLIC nightly, so it refuses unless HEAD is exactly the main that
# RELEASE_REMOTE (origin) has when the run starts (fetched here, never a stale local ref), and again right
# before the publish unless the built commit is still on origin's main. Main moving on during a build does
# not stop the publish of the commit it started from, as with the workflow (which published the commit it
# checked out); main rewritten away from it does. What follows from that: if main reverts a bad commit while that
# commit is building, tonight's nightly still carries it and the next one does not. To pull it sooner, run this
# again on the new main. The working tree must be clean,
# untracked files included: release_targets.sh reads the targets/ manifests and runs the tools/ scripts from
# this tree, not from the archive. --stage-only DIR builds and stages into DIR (new or empty) and never
# publishes, from any ref: that is how a build change is tried.
#
# TOOLCHAINS, checked before any build (the workflow's pins): espflash at ESPFLASH_PIN (the workflow took
# "latest", which was 4.7.0 on 2026-12-22; pinned here so a host build is repeatable), the riscv32imc and
# riscv32imac rustup targets, and 'rustc +esp' at tools/build_hand.sh's XTENSA_PIN after sourcing ESP_EXPORT.
#
# Usage: tools/host/at_canonical.sh bash tools/release_host.sh [--stage-only DIR]   (it runs only at CANON_ROOT)
# Env: RELEASE_REMOTE (origin), GH_REPO (jphein/smol), ESP_EXPORT (~/export-esp.sh), TMPDIR.
# Exit: 0 published (or staged) · 1 a build or the publish failed (publish_nightly commits nothing on failure)
#       · 2 refused, nothing published (lock, ref, tree, toolchain, usage; or HEAD, the tree or main changed
#       during the build).
set -euo pipefail
# A caller's GIT_* could point git at another repository or index; nothing here needs one.
unset "${!GIT_@}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
ESPFLASH_PIN="4.7.0"
REMOTE="${RELEASE_REMOTE:-origin}"
ESP_EXPORT="${ESP_EXPORT:-$HOME/export-esp.sh}"
export GH_REPO="${GH_REPO:-jphein/smol}"
refuse() { echo "release_host: REFUSING: $* (nothing published)" >&2; exit 2; }
say() { echo "release_host: $*"; }

# ── the canonical build path (Flow 0d3d5064) ──────────────────────────────────────
# The image is a function of the ABSOLUTE path the tree is built at: rust/clock's path dependencies carry it
# into cargo's SourceId and from there into unit hashes and the layout (tools/repro_at_canonical.sh, #327).
# Actions built every published nightly at /home/runner/work/smol/smol, so every build here runs at that same
# path, with the clone BIND-MOUNTED there (a symlink does not count: cargo canonicalizes, and so does pwd -P).
# tools/host/at_canonical.sh does the bind, for this run only (a private mount namespace: nothing to unmount), and
# reads the path from the line below. The unit uses it, and so does a run by hand (passwordless sudo, as on serialhub).
# Checked before anything else, the lock included: a build anywhere else refuses.
CANON_ROOT="/home/runner/work/smol/smol"
real="$(pwd -P)" || refuse "cannot read the physical path of $ROOT"
[ "$real" = "$CANON_ROOT" ] || refuse "this tree is at $real, not at the canonical build path $CANON_ROOT: run it through tools/host/at_canonical.sh (a symlink does not count); a build anywhere else is not the published bytes"

stage_only=""
case "$#:${1:-}" in
  0:) ;;
  2:--stage-only) stage_only="$2" ;;
  *) refuse "usage: tools/release_host.sh [--stage-only DIR]" ;;
esac

# ── one run per clone ──────────────────────────────────────────────────────────────────────────────
# The host units take this lock BEFORE their fetch and checkout and hand the locked descriptor down
# (SMOL_PUBLISH_LOCK_FD; tools/host/*.service), so no checkout can move this tree under a run. A handed-down
# descriptor must be this lock file, and flock on that same open file succeeds only for its holder: another
# holder makes it fail. A run by hand takes the lock here; a second run refuses.
lock="$(git rev-parse --absolute-git-dir)/smol-publish.lock" || refuse "cannot find the git dir"
if [ -n "${SMOL_PUBLISH_LOCK_FD:-}" ]; then
  [[ $SMOL_PUBLISH_LOCK_FD =~ ^[3-8]$ ]] || refuse "SMOL_PUBLISH_LOCK_FD must be a descriptor from 3 to 8"
  [ -e "$lock" ] && [ "$(stat -L -c %d:%i "/proc/self/fd/$SMOL_PUBLISH_LOCK_FD" 2>/dev/null)" = "$(stat -c %d:%i "$lock")" ] \
    || refuse "descriptor $SMOL_PUBLISH_LOCK_FD is not $lock"
  flock -n "$SMOL_PUBLISH_LOCK_FD" || refuse "another publish run holds $lock"
else
  exec 8>>"$lock"
  flock -n 8 || refuse "another publish run holds $lock"
fi

# ── ref and tree ────────────────────────────────────────────────────────────────────────────────────
head="$(git rev-parse --verify -q HEAD)" || refuse "cannot read HEAD"
clean() { # the tree is exactly HEAD: no tracked change, no untracked file whatever status.showUntrackedFiles says
  local st; st="$(git status --porcelain --untracked-files=all)" || return 2
  [ -z "$st" ]
}
clean || refuse "the working tree is not clean or cannot be read (git status); the scripts and manifests run from it"
if [ -z "$stage_only" ]; then
  git fetch -q "$REMOTE" refs/heads/main || refuse "cannot fetch $REMOTE main"
  main="$(git rev-parse --verify -q FETCH_HEAD)" || refuse "no FETCH_HEAD after the fetch"
  [ "$head" = "$main" ] || refuse "HEAD is ${head:0:12}, $REMOTE main is ${main:0:12}: the nightly publishes only from main (#571); use --stage-only to try a build"
fi

# ── toolchains ──────────────────────────────────────────────────────────────────────────────────────
XTENSA_PIN="$(sed -n 's/^XTENSA_PIN="\([^"]*\)"$/\1/p' tools/build_hand.sh)"
[ -n "$XTENSA_PIN" ] || refuse "cannot read XTENSA_PIN from tools/build_hand.sh"
ef="$(espflash --version 2>/dev/null | awk 'NR==1 {print $2}')" || ef=""
[ "$ef" = "$ESPFLASH_PIN" ] || refuse "espflash reports '${ef:-none}', pinned is $ESPFLASH_PIN"
installed="$(rustup target list --installed 2>/dev/null)" || refuse "cannot list rustup targets"
for t in riscv32imc-unknown-none-elf riscv32imac-unknown-none-elf; do
  grep -qx "$t" <<<"$installed" || refuse "rustup target $t is not installed"
done
[ -r "$ESP_EXPORT" ] || refuse "no esp export file at $ESP_EXPORT (espup install --export-file)"
# Sourced in a fresh 'bash -e', so a failing line anywhere in the export file stops it (errexit is not
# suspended there, as it would be in a sourcing on the left of ||).
# The fork's version is the parenthesised last field of the first line ('rustc 1.95.0-nightly (95e5bda86
# 2026-04-15) (1.95.0.0)'; its release: line says 1.95.0-nightly), read exactly as tools/build_hand.sh reads it.
esp="$(bash -e -c 'set +u; . "$1" >/dev/null 2>&1; set -u; rustc +esp -vV 2>/dev/null' _ "$ESP_EXPORT" \
  | sed -n 's/.*(\(1\.[0-9.]*\))$/\1/p' | tail -1)" || refuse "sourcing $ESP_EXPORT or running rustc +esp failed"
[ "$esp" = "$XTENSA_PIN" ] || refuse "rustc +esp reports '${esp:-unreadable}', pinned is $XTENSA_PIN"
say "ref ${head:0:12}, espflash $ef, esp $esp, riscv targets present"

# ── stage ───────────────────────────────────────────────────────────────────────────────────────────
work="$(mktemp -d "${TMPDIR:-/var/tmp}/release-host.XXXXXX")"
trap 'rm -rf "$work"' EXIT
if [ -n "$stage_only" ]; then
  mkdir -p "$stage_only"
  [ -z "$(ls -A "$stage_only")" ] || refuse "--stage-only $stage_only is not empty"
  S="$(cd "$stage_only" && pwd)"
else
  S="$work/staged"; mkdir -p "$S"
fi
# release_targets.sh builds at ${TMPDIR:-$ROOT/tmp}/release-targets-canon, and that path being CONSTANT is what
# makes two runs byte-identical (its header); heavy-run gives every run a private TMPDIR, so the builds run with
# TMPDIR unset: $ROOT/tmp (gitignored) under $CANON_ROOT, the path the Actions runner built at (TMPDIR unset there).
build() { # set-name, then the command that fills $S/set-name
  local set="$1"; shift
  mkdir -p "$S/$set"
  if ! "$@"; then echo "release_host: FAIL $set (build)" >&2; exit 1; fi
  compgen -G "$S/$set/*.bin" >/dev/null || { echo "release_host: FAIL $set (built nothing)" >&2; exit 1; }
  say "PASS $set: $(cd "$S/$set" && ls | tr '\n' ' ')"
}
build riscv-artifacts env -u TMPDIR bash tools/release_targets.sh "$S/riscv-artifacts" c3
# The GUI job's sabotage test of the credential assertion, on an archive copy: the selftest writes and then
# deletes targets/c6-watch/.cargo/config.toml, which on a developer's tree holds real credentials.
mkdir -p "$work/gui"
git archive "$head" targets/c6-watch | tar -x -C "$work/gui"
CI_PROVISION_GUI_SELFTEST=1 bash tools/ci_provision_gui.sh "$work/gui/targets/c6-watch" riscv32imac-unknown-none-elf \
  || { echo "release_host: FAIL riscv-gui-artifacts (the credential assertion selftest)" >&2; exit 1; }
build riscv-gui-artifacts env -u TMPDIR bash tools/release_targets.sh "$S/riscv-gui-artifacts" c6-watch c5-cyd
build s3-artifact bash -e -c 'set +u; . "$1" >/dev/null; set -u; shift; exec env -u TMPDIR bash "$@"' _ "$ESP_EXPORT" \
  tools/release_targets.sh "$S/s3-artifact" s3-cyd

if [ -n "$stage_only" ]; then say "staged in $S (--stage-only: nothing published)"; exit 0; fi

# ── publish: the workflow's publish job, the same script ──────────────────────────────────────────
# Again, right before the write: HEAD is still the commit that was built, the tree is still clean, and that
# commit is still on origin's main (main may have moved on during a long build; a commit main no longer
# contains, after a force-push, is refused).
[ "$(git rev-parse --verify -q HEAD)" = "$head" ] || refuse "HEAD moved during the build"
clean || refuse "the working tree changed during the build"
git fetch -q "$REMOTE" refs/heads/main || refuse "cannot re-fetch $REMOTE main before publishing"
now="$(git rev-parse --verify -q FETCH_HEAD)" || refuse "no FETCH_HEAD before publishing"
git merge-base --is-ancestor "$head" "$now" || refuse "${head:0:12} is no longer on $REMOTE main (${now:0:12}); not publishing"
if ! bash tools/publish_nightly.sh "$S"; then echo "release_host: FAIL publish (publish_nightly)" >&2; exit 1; fi
say "published the nightly from ${head:0:12} to $GH_REPO"
