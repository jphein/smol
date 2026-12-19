#!/usr/bin/env bash
# test_tapstone_vendor.sh — prove `tools/tapstone_vendor.sh --check` layer 2 (the tag diff) keeps
# its three outcomes apart: MATCH, DRIFT, and UNREAD (the instrument could not read a file).
#
# ── WHY ───────────────────────────────────────────────────────────────────────
# fw gate, 2026-12-19, one commit: the three jobs that run this check each printed
# "DRIFT: <file> differs from tapstone-game rules-v0.2.3", each naming a DIFFERENT file, while
# every fingerprint matched and a rerun was green. The clone was blobless, so each diffed file's
# bytes came from a separate on-demand fetch, and `git show ... 2>/dev/null | diff -q -` read a
# failed fetch as an empty file: an instrument error printed as drift. A second bug hid behind it:
# under `set -eo pipefail`, the bare `diff -u | head` after a REAL drift ended the script at the
# first drifted file, so the rest went unchecked.
#
# ── ARMS ──────────────────────────────────────────────────────────────────────
#   A  a full clone of the real upstream: green, no DRIFT, no UNREAD.
#   B  a BLOBLESS clone whose on-demand fetches are refused (GIT_ALLOW_PROTOCOL=none): red, UNREAD,
#      and ZERO DRIFT lines. (Before the fix: one DRIFT, then the script stopped.)
#   C  a copy of this tree with one byte appended to a vendored file of the FIRST crate: red,
#      DRIFT names that file, and the LAST crate still gets its LAYER-2 verdict (the run did not
#      stop). Layer 1's "ok: <crate> matches its committed fingerprint" does not count: it is
#      printed before layer 2 starts.
#
# Needs the network once (one ~12 MB clone of the public repo). Without it: SKIP, exit 0, loudly;
# the gate's live check prints its own "could not fetch" in that case too.
#
# Exit 0 all arms behaved (or skipped); 1 otherwise.
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
URL="https://github.com/jphein/tapstone-game"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
fails=0
pass() { echo "  pass: $1"; }
fail() { echo "  FAIL: $1"; fails=$((fails + 1)); }

if ! git clone --quiet --bare "$URL" "$T/full.git" 2>/dev/null; then
  echo "SKIP: could not clone $URL (no network?): test_tapstone_vendor did not run"
  exit 0
fi

# ── A: full clone, the real tree ───────────────────────────────────────────────
out="$("$ROOT/tools/tapstone_vendor.sh" --check --tapstone-dir "$T/full.git" 2>&1)"; rc=$?
if [[ $rc -eq 0 ]] && ! grep -q -E '^(DRIFT|UNREAD)' <<<"$out"; then
  pass "A full clone: green, no DRIFT/UNREAD"
else
  fail "A full clone: rc=$rc"; sed 's/^/      /' <<<"$out" | head -20
fi

# ── B: blobless clone, on-demand fetches refused ───────────────────────────────
git -C "$T/full.git" config uploadpack.allowFilter true
git clone --quiet --bare --filter=blob:none "file://$T/full.git" "$T/lazy.git" 2>/dev/null \
  || { fail "B setup: blobless local clone"; }
git -C "$T/lazy.git" remote set-url origin "$URL"
out="$(GIT_ALLOW_PROTOCOL=none "$ROOT/tools/tapstone_vendor.sh" --check --tapstone-dir "$T/lazy.git" 2>&1)"; rc=$?
nd=$(grep -c '^DRIFT' <<<"$out"); nu=$(grep -c '^UNREAD' <<<"$out")
if [[ $rc -ne 0 && $nd -eq 0 && $nu -gt 0 ]]; then
  pass "B unreadable upstream: red, $nu UNREAD line(s), 0 DRIFT"
else
  fail "B unreadable upstream: rc=$rc DRIFT=$nd UNREAD=$nu (want rc!=0, DRIFT=0, UNREAD>0)"
  sed 's/^/      /' <<<"$out" | head -20
fi

# ── C: a real drift in the first crate; the last crate must still be judged ────
mkdir -p "$T/tree"
# tar, not `git ls-files`: this must also run from a copy that is not a checkout.
tar -C "$ROOT" --exclude=target --exclude=.git -cf - tools rust | tar -C "$T/tree" -xf - \
  || fail "C setup: copy tools/ and rust/"
victim="rust/tapstone-rules/src/cards.rs"
printf '\n' >> "$T/tree/$victim"
out="$("$T/tree/tools/tapstone_vendor.sh" --check --tapstone-dir "$T/full.git" 2>&1)"; rc=$?
if [[ $rc -ne 0 ]] && grep -q '^DRIFT: tapstone-rules/src/cards.rs differs' <<<"$out" \
   && grep -q -E '^ok: tapstone-decks matches tapstone-game at |^(DRIFT|UNREAD): tapstone-decks/' <<<"$out"; then
  pass "C planted drift: named, and the last crate (tapstone-decks) still judged"
else
  fail "C planted drift: rc=$rc"; sed 's/^/      /' <<<"$out" | head -20
fi

echo "$((3 - fails)) passed, $fails failed"
[[ $fails -eq 0 ]]
