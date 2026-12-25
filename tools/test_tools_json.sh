#!/usr/bin/env bash
# test_tools_json.sh — #581. `--json` on the remaining `smol tools` verbs, for the plan's machine
# callers: ota_verify.sh, release_targets.sh (--expected) and ota_publish.sh (legacy-line), plus
# the declared exclusion of gate.sh.
#
# OFFLINE: ota_verify replays a committed fixture (OTA_VERIFY_FIXTURE seam, no broker, no board);
# release_targets --expected only reads targets/*/target.toml; ota_publish legacy-line only reads
# tools/build-matrix.toml. Nothing here builds, publishes, or reads a credential. Each arm asserts
# the exit code AND the JSON fields, and that stdout is ONLY the JSON object. The text forms are
# asserted unchanged.
#
# Exit 0 all arms behaved; 1 otherwise.
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
CASES="$HERE/test_ota_verify_cases"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
ok()  { printf '   \033[32mok\033[0m   %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf '   \033[31mFAIL\033[0m %s\n' "$1"; fail=$((fail + 1)); }

# q FILE PYEXPR — evaluate a Python expression over the parsed JSON object `j` (True/False)
q() { python3 -I -c 'import json,sys; j=json.load(open(sys.argv[1])); print(bool(eval(sys.argv[2])))' "$1" "$2" 2>/dev/null; }
# onejson FILE — the file is exactly one JSON object, no colour codes
onejson() { python3 -I -c 'import json,sys; assert isinstance(json.load(open(sys.argv[1])), dict)' "$1" 2>/dev/null \
              && ! grep -q $'\033' "$1"; }

# Compressed thresholds, as test_ota_verify.sh does.
export OTA_VERIFY_STALL_AFTER=2 OTA_VERIFY_RETRY_GRACE=2 OTA_VERIFY_POLL=1 OTA_VERIFY_SETTLE=1
ov() { # ov <case> <args…> → stdout to $TMP/ov.out, stderr to $TMP/ov.err
  local c="$1"; shift
  OTA_VERIFY_FIXTURE="$CASES/$c.mqtt" bash "$HERE/ota_verify.sh" "$@" > "$TMP/ov.out" 2> "$TMP/ov.err"
}

echo "== ota_verify --json =="
ov pass_peer_sourced 8 907 12 --json; rc=$?
if [ "$rc" -eq 0 ] && onejson "$TMP/ov.out"; then ok "PASS: exit 0, stdout is one JSON object"
else bad "PASS: rc=$rc stdout=$(head -c 200 "$TMP/ov.out")"; fi
[ "$(q "$TMP/ov.out" "j['tool']=='ota_verify' and j['verdict']=='PASS' and j['exit']==0 and j['board_id']=='8' and j['target_build']=='907' and j['window_s']==12 and isinstance(j['headline'],str) and j['headline']")" = True ] \
  && ok "PASS: tool/verdict/exit/board_id/target_build/window_s/headline" || bad "PASS fields: $(head -c 300 "$TMP/ov.out")"
[ "$(q "$TMP/ov.out" "isinstance(j['findings'],list) and all(set(f)=={'severity','code','text'} for f in j['findings'])")" = True ] \
  && ok "findings: list of {severity, code, text}" || bad "findings shape: $(head -c 300 "$TMP/ov.out")"
[ "$(q "$TMP/ov.out" "set(j['proof'])=={'A','B','C','D','E','F'} and all(v in (True,False) for v in j['proof'].values()) and j['proof']['A'] is True")" = True ] \
  && ok "proof: A..F booleans, A (state flip) true on a PASS" || bad "proof shape: $(head -c 300 "$TMP/ov.out")"
grep -q 'VERDICT: PASS' "$TMP/ov.err" && ok "the human report moved to stderr under --json" || bad "no human report on stderr"

ov retained_only_ghosts 8 907 4 --json; rc=$?
[ "$rc" -eq 1 ] && onejson "$TMP/ov.out" && [ "$(q "$TMP/ov.out" "j['verdict']=='UNPROVEN' and j['exit']==1")" = True ] \
  && ok "UNPROVEN: exit 1, verdict UNPROVEN, exit field 1" || bad "UNPROVEN: rc=$rc $(head -c 200 "$TMP/ov.out")"

ov stall_no_retry_is_death 8 907 8 --json; rc=$?
[ "$rc" -eq 1 ] && [ "$(q "$TMP/ov.out" "j['verdict']=='FAIL' and any(f['severity']=='FAIL' for f in j['findings'])")" = True ] \
  && ok "FAIL: exit 1, a FAIL finding carried" || bad "FAIL: rc=$rc $(head -c 300 "$TMP/ov.out")"

ov pass_peer_sourced --json 8 907 12; rc=$?
[ "$rc" -eq 0 ] && onejson "$TMP/ov.out" && ok "--json is accepted before the positionals" || bad "--json first: rc=$rc"

ov pass_peer_sourced 8 907 12; rc=$?
[ "$rc" -eq 0 ] && grep -q 'VERDICT: PASS' "$TMP/ov.out" && grep -q '── ota_verify: id8' "$TMP/ov.out" \
  && ! python3 -I -c 'import json,sys; json.load(open(sys.argv[1]))' "$TMP/ov.out" 2>/dev/null \
  && ok "text form unchanged: report on stdout, not JSON" || bad "text form changed: rc=$rc"

OTA_VERIFY_FIXTURE="$CASES/pass_peer_sourced.mqtt" bash "$HERE/ota_verify.sh" --json > "$TMP/ov.out" 2>&1; rc=$?
[ "$rc" -ne 0 ] && ok "--json alone (no board id) still fails as a bad invocation (rc=$rc)" || bad "missing args accepted"

hdr="$(sed -n '2,/^# ═══/p' "$HERE/ota_verify.sh")"
case "$hdr" in *'--json'*) true ;; *) false ;; esac && ok "ota_verify usage header documents --json" || bad "ota_verify header omits --json"

echo "== release_targets --expected --json =="
bash "$HERE/release_targets.sh" --expected > "$TMP/rt.txt" 2> "$TMP/rt.err"; rc_t=$?
bash "$HERE/release_targets.sh" --expected --json > "$TMP/rt.json" 2> "$TMP/rt.err"; rc=$?
if [ "$rc" -eq 0 ] && [ "$rc_t" -eq 0 ] && onejson "$TMP/rt.json"; then ok "exit 0, stdout is one JSON object"
else bad "rc=$rc rc_t=$rc_t $(head -c 200 "$TMP/rt.json")"; fi
[ -s "$TMP/rt.txt" ] && ok "control: the text form lists images ($(wc -l < "$TMP/rt.txt"))" || bad "control: text form empty, the equality below is vacuous"
python3 -I -c '
import json,sys
j=json.load(open(sys.argv[1])); t=open(sys.argv[2]).read().split()
assert j["tool"]=="release_targets" and j["mode"]=="expected" and j["count"]==len(t)==len(j["expected"]) and j["expected"]==t, (j,t)
' "$TMP/rt.json" "$TMP/rt.txt" 2>/dev/null \
  && ok "expected[] equals the text form, in order; count matches" || bad "expected differs from the text form"
bash "$HERE/release_targets.sh" "$TMP/out" --json > "$TMP/rt2.out" 2>&1; rc=$?
[ "$rc" -eq 2 ] && [ ! -e "$TMP/out" ] && ok "--json on a build run is refused (exit 2), nothing built" || bad "--json build: rc=$rc"
bash "$HERE/release_targets.sh" --expected --json extra > /dev/null 2>&1; rc=$?
[ "$rc" -eq 2 ] && ok "--expected --json with stray args is refused (exit 2)" || bad "stray args: rc=$rc"
hdr="$(sed -n '2,/^set -euo/p' "$HERE/release_targets.sh")"
case "$hdr" in *'--expected --json'*) true ;; *) false ;; esac && ok "usage text documents --expected --json" || bad "usage omits --expected --json"

echo "== ota_publish legacy-line --json =="
CANON="$("$HERE/build_matrix.py" canonical-chip)"
FOREIGN="$("$HERE/build_matrix.py" chips | grep -v "^${CANON}\$" | head -1)"
bash "$HERE/ota_publish.sh" legacy-line "$CANON" --json > "$TMP/op.json" 2> "$TMP/op.err"; rc=$?
[ "$rc" -eq 0 ] && onejson "$TMP/op.json" \
  && [ "$(q "$TMP/op.json" "j['tool']=='ota_publish' and j['mode']=='legacy-line' and j['chip']=='$CANON' and j['canonical_chip']=='$CANON' and j['legacy_line']==True and j['exit']==0")" = True ] \
  && ok "canonical chip: exit 0, legacy_line true" || bad "canonical: rc=$rc $(head -c 300 "$TMP/op.json")"
bash "$HERE/ota_publish.sh" legacy-line "$FOREIGN" --json > "$TMP/op.json" 2> "$TMP/op.err"; rc=$?
[ "$rc" -eq 1 ] && onejson "$TMP/op.json" && [ "$(q "$TMP/op.json" "j['legacy_line']==False and j['exit']==1 and j['chip']=='$FOREIGN'")" = True ] \
  && ok "foreign chip: exit 1, legacy_line false" || bad "foreign: rc=$rc $(head -c 300 "$TMP/op.json")"
bash "$HERE/ota_publish.sh" --json legacy-line "$FOREIGN" > /dev/null 2>&1; rc=$?
[ "$rc" -ne 0 ] && ok "--json before the mode is not a mode (rc=$rc)" || bad "--json before mode accepted"
bash "$HERE/ota_publish.sh" legacy-line "$CANON" > "$TMP/op.txt" 2>&1; rc=$?
[ "$rc" -eq 0 ] && grep -q '^legacy-line: YES' "$TMP/op.txt" && ok "text form unchanged" || bad "text form changed: $(head -c 200 "$TMP/op.txt")"
# stage / install have no preview: --json there would mean "publish and report", so it is refused
# BEFORE any credential, git or broker work. The vault CLI, mosquitto_pub, ssh and scp are stubbed
# to leave a marker, so any attempt to use them is both harmless and visible.
stub="$TMP/stub"; mkdir -p "$stub"
for c in bw mosquitto_pub ssh scp; do printf '#!/bin/sh\ntouch "%s/used-%s"\nexit 1\n' "$TMP" "$c" > "$stub/$c"; chmod +x "$stub/$c"; done
PATH="$stub:$PATH" bash "$HERE/ota_publish.sh" install 8 --json > "$TMP/op.out" 2>&1; rc=$?
[ "$rc" -eq 22 ] && grep -q 'NOTHING WAS PUBLISHED' "$TMP/op.out" && ok "install --json refused: exit 22, nothing published" || bad "install --json: rc=$rc $(head -c 200 "$TMP/op.out")"
PATH="$stub:$PATH" bash "$HERE/ota_publish.sh" stage --json > "$TMP/op.out" 2>&1; rc=$?
[ "$rc" -eq 22 ] && grep -q 'NOTHING WAS PUBLISHED' "$TMP/op.out" && ok "stage --json refused: exit 22, nothing published" || bad "stage --json: rc=$rc $(head -c 200 "$TMP/op.out")"
ls "$TMP"/used-* >/dev/null 2>&1 && bad "a credential/broker/ssh stub was touched" || ok "no vault/mosquitto_pub/ssh/scp call was made"
# (captured, not piped to grep -q: under pipefail a matching grep -q can fail the pipeline via EPIPE)
help="$(bash "$HERE/ota_publish.sh" 2>&1)"
case "$help" in *'legacy-line <chip> [--json]'*) ok "usage text documents legacy-line --json" ;; *) bad "usage omits legacy-line --json" ;; esac

echo "== gate.sh: intentionally NO --json =="
bash "$HERE/gate.sh" --json > "$TMP/g.out" 2> "$TMP/g.err"; rc=$?
[ "$rc" -eq 2 ] && [ ! -s "$TMP/g.out" ] && grep -q 'intentionally' "$TMP/g.err" \
  && ok "gate.sh --json: exit 2, stderr explains the exclusion, stdout empty" || bad "gate.sh --json: rc=$rc err=$(head -c 200 "$TMP/g.err")"
bash "$HERE/gate.sh" --help > "$TMP/g.out" 2>&1; rc=$?
[ "$rc" -eq 0 ] && grep -q 'NO --json' "$TMP/g.out" && ok "gate.sh --help states why there is no --json" || bad "gate.sh --help: rc=$rc"

printf '%d ok, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
