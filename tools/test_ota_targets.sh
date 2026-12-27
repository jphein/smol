#!/usr/bin/env bash
# test_ota_targets.sh — #610: prove each arm of tools/check_ota_targets.py can fail.
# Every case edits a copy of the real files in a temp directory, never the working tree.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CHECK="$ROOT/tools/check_ota_targets.py"
SRC=targets/c6-watch/src/net/ota_http.rs
PROTO=targets/c6-watch/crates/ota-proto/src/lib.rs

TMPROOT="${TMPDIR:-/var/tmp}"; case "$TMPROOT" in /tmp|/tmp/*) TMPROOT=/var/tmp ;; esac
W="$(mktemp -d "$TMPROOT/otatargets-XXXXXX")" || exit 2
trap 'rm -rf "$W"' EXIT
trap 'exit 130' INT TERM

pass=0; fail=0
# t NAME WANT_RC WANT_TEXT FILE SED — a fresh copy, one edit that must change FILE, then the verdict
t() {
  local d="$W/t" out rc
  rm -rf "$d"; mkdir -p "$d"
  (cd "$ROOT" && cp --parents targets/*/target.toml "$SRC" "$PROTO" "$d/") || exit 2
  if [ -n "$4" ]; then
    sed -i -E "$5" "$d/$4"
    if cmp -s "$ROOT/$4" "$d/$4"; then
      fail=$((fail+1)); echo "FAIL - $1: the edit changed nothing"; return
    fi
  fi
  out="$(python3 "$CHECK" "$d" 2>&1)"; rc=$?
  if [ "$rc" = "$2" ] && grep -qF -- "$3" <<<"$out"; then pass=$((pass+1)); echo "ok   - $1"
  else fail=$((fail+1)); echo "FAIL - $1: want rc $2 with [$3], got rc $rc: $out"; fi
}

t "the real tree agrees"            0 "3 OTA target ids agree" "" ""
t "firmware id drifts"              1 "OTA_TARGET says 'c6watch'"  "$SRC" 's/(OTA_TARGET: &str = )"c6-watch"/\1"c6watch"/'
t "two boards swap an id"           1 "OTA_TARGET says 's3-cyd'"   "$SRC" 's/(OTA_TARGET: &str = )"c5-cyd"/\1"s3-cyd"/'
t "manifest renamed"                1 "the folder is 'c5-cyd'"     targets/c5-cyd/target.toml 's/^name = .*/name = "c5-cyd2"/'
t "manifest moves to another board" 1 "target.toml says None"      targets/c5-cyd/target.toml 's/^gui_board = .*/gui_board = "board-new"/'
t "two manifests claim one board"   1 "is already the board of"    targets/s3-cyd/target.toml 's/^gui_board = .*/gui_board = "board-cyd-c5"/'
t "a target stops shipping a GUI"   1 "target.toml says None"      targets/s3-cyd/target.toml 's/^gui_artifact = true/gui_artifact = false/'
t "a new GUI target has no arm"     1 "OTA_TARGET says None"       targets/c3/target.toml '$a gui_artifact = true\ngui_board = "board-new"'
t "an arm for an unknown board"     1 "target.toml says None"      "$SRC" '$a #[cfg(feature = "board-new")]\nconst OTA_TARGET: \&str = "new";'
t "two arms for one board"          1 "two OTA_TARGET arms"        "$SRC" '$a #[cfg(feature = "board-cyd-c5")]\nconst OTA_TARGET: \&str = "c5-cyd";'
t "an id that no longer fits"       1 "at most 7 bytes"            "$PROTO" 's/(SIGNED_MSG_MAX: usize = )96;/\194;/'
t "a commented-out arm is no arm"   1 "OTA_TARGET says None"       "$SRC" 's,^(const OTA_TARGET: &str = "c5-cyd";),/* \1 */,'
t "an arm in a form it cannot read" 2 "CANNOT CHECK"               "$SRC" 's/^(const OTA_TARGET: )&str( = "c5-cyd")/\1\&'"'"'static str\2/'
t "no arms at all"                  2 "CANNOT CHECK"               "$SRC" 's/OTA_TARGET/OTA_ID/g'
t "a manifest without a gui_board"  2 "CANNOT CHECK"               targets/c5-cyd/target.toml '/^gui_board/d'
t "the parser gets another id"      1 "called with '\"zz\"'"       "$SRC" 's/(parse_signed_manifest_body\()OTA_TARGET,/\1"zz",/'
t "the parser call is gone"         2 "CANNOT CHECK"               "$SRC" 's/parse_signed_manifest_body\(/parse_other(/'
t "the call is only in a comment"   2 "CANNOT CHECK"               "$SRC" 's,^( *let m = ota_proto::parse_signed_manifest_body),// \1,'
t "a manifest that is not UTF-8"    2 "CANNOT CHECK"               targets/c3/target.toml '$a # \xff'
t "a name that is not a string"     2 "CANNOT CHECK"               targets/c5-cyd/target.toml 's/^name = .*/name = 5/'
t "a board that is not a string"    2 "CANNOT CHECK"               targets/c5-cyd/target.toml 's/^gui_board = .*/gui_board = ["board-cyd-c5"]/'
t "gui_artifact in quotes"          2 "CANNOT CHECK"               targets/c5-cyd/target.toml 's/^gui_artifact = true/gui_artifact = "true"/'
t "a manifest that is not TOML"     2 "CANNOT CHECK"               targets/c3/target.toml '$a = ='

echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ]
