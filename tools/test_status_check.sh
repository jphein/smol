#!/usr/bin/env bash
# test_status_check.sh — #581. `tools/status_check.sh --json` is the plan-facing form of the #148
# check: one JSON object on stdout, the SAME exit codes as the text form. Offline only: every
# fixture is a --body-file whose checks need no network (file-exists, grep-absent, unknown kind).
#
# Each arm asserts the exit code AND the JSON fields, so a --json that printed nothing, printed
# text, or lost the failing claim's reason goes red here. Exit 0 all arms behaved; 1 otherwise.
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
SC="$HERE/status_check.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
ok()  { printf '   \033[32mok\033[0m   %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf '   \033[31mFAIL\033[0m %s\n' "$1"; fail=$((fail + 1)); }

# q FILE PYEXPR — evaluate a Python expression over the parsed JSON object `j`; prints True/False
q() { python3 -c 'import json,sys; j=json.load(open(sys.argv[1])); print(bool(eval(sys.argv[2])))' "$1" "$2" 2>/dev/null; }

# 1. all claims hold
cat > "$TMP/good.md" <<'EOF'
The checker exists. <!-- check: file-exists tools/status_check.sh -->
This symbol is gone from code. <!-- check: grep-absent NO_SUCH_SYMBOL_581 rust/clock/src -->
EOF
"$SC" --json --body-file "$TMP/good.md" > "$TMP/good.json" 2> "$TMP/good.err"; rc=$?
if [ "$rc" -eq 0 ] && [ "$(q "$TMP/good.json" "j['total']==2 and j['passed']==2 and j['failed']==0 and all(c['ok'] for c in j['claims'])")" = True ]; then
  ok "all hold: exit 0, total 2, passed 2"
else bad "all hold: rc=$rc json=$(head -c 300 "$TMP/good.json")"; fi
[ "$(q "$TMP/good.json" "j['claims'][0]['kind']=='file-exists' and j['claims'][0]['args']==['tools/status_check.sh'] and j['claims'][0]['line']==1 and j['claims'][0]['anchor']=='The checker exists.'")" = True ] \
  && ok "claim fields: kind, args, line, anchor" || bad "claim fields wrong: $(head -c 300 "$TMP/good.json")"
[ "$(q "$TMP/good.json" "j['source']=='file' and j['issue']=='148'")" = True ] \
  && ok "source=file, issue=148" || bad "source/issue wrong"

# 2. one claim fails: exit 1, the failing claim carries its reason
cat > "$TMP/badfile.md" <<'EOF'
Holds. <!-- check: file-exists tools/status_check.sh -->
Rotted. <!-- check: file-exists tools/no_such_file_581.sh -->
EOF
"$SC" --json --body-file "$TMP/badfile.md" > "$TMP/bad.json" 2>/dev/null; rc=$?
if [ "$rc" -eq 1 ] && [ "$(q "$TMP/bad.json" "j['failed']==1 and j['passed']==1 and [c for c in j['claims'] if not c['ok']][0]['reason']=='missing from the tree'")" = True ]; then
  ok "one rotted: exit 1, reason 'missing from the tree'"
else bad "one rotted: rc=$rc json=$(head -c 300 "$TMP/bad.json")"; fi

# 3. unknown kind is a hard fail in JSON too
printf 'Typo. <!-- check: fiel-exists x -->\n' > "$TMP/typo.md"
"$SC" --json --body-file "$TMP/typo.md" > "$TMP/typo.json" 2>/dev/null; rc=$?
[ "$rc" -eq 1 ] && [ "$(q "$TMP/typo.json" "j['failed']==1 and 'UNKNOWN' in j['claims'][0]['reason']")" = True ] \
  && ok "unknown kind: exit 1 with the UNKNOWN reason" || bad "unknown kind: rc=$rc"

# 4. no checks at all: exit 1, total 0, an error field
printf 'No annotations here.\n' > "$TMP/none.md"
"$SC" --json --body-file "$TMP/none.md" > "$TMP/none.json" 2>/dev/null; rc=$?
[ "$rc" -eq 1 ] && [ "$(q "$TMP/none.json" "j['total']==0 and 'NO CHECKS' in j['error']")" = True ] \
  && ok "no checks: exit 1, total 0, error says so" || bad "no checks: rc=$rc json=$(head -c 200 "$TMP/none.json")"

# 4b. branch-absent: "git could not read the remote" is a failed claim that says so, never "absent" (realmwatch#996 review)
mkdir -p "$TMP/bin"
cat > "$TMP/bin/git" <<'EOF'
#!/bin/sh
case "$*" in *ls-remote*) printf "%s" "$STUB_OUT"; exit "$STUB_RC" ;; esac
exit 99
EOF
chmod +x "$TMP/bin/git"
printf 'Deleted. <!-- check: branch-absent feat/gone -->\n' > "$TMP/branch.md"
branch() { # STUB_OUT STUB_RC WANT_EXIT PYEXPR NAME
  STUB_OUT="$1" STUB_RC="$2" PATH="$TMP/bin:$PATH" "$SC" --json --body-file "$TMP/branch.md" > "$TMP/branch.json" 2>/dev/null; rc=$?
  [ "$rc" -eq "$3" ] && [ "$(q "$TMP/branch.json" "$4")" = True ] && ok "$5" || bad "$5: rc=$rc json=$(head -c 300 "$TMP/branch.json")"
}
branch '' 0 0 "j['passed']==1" "branch-absent: no such branch on the remote holds"
branch 'abc123 refs/heads/feat/gone' 0 1 "'still exists' in j['claims'][0]['reason']" "branch-absent: a branch that is there fails"
branch '' 128 1 "j['claims'][0]['reason'].startswith('could not check ')" "branch-absent: a remote it cannot read is not 'absent'"

# 5. stdout is ONLY the JSON object (no PASS lines, no colour codes)
python3 -c 'import json,sys; json.load(open(sys.argv[1]))' "$TMP/bad.json" 2>/dev/null \
  && ! grep -q $'\033' "$TMP/bad.json" && ok "stdout parses as one JSON object" || bad "stdout is not pure JSON"

# 6. unreadable body: exit 2 (the instrument could not run), never 0 or 1
"$SC" --json --body-file "$TMP/absent.md" > /dev/null 2>&1; rc=$?
[ "$rc" -eq 2 ] && ok "unreadable body: exit 2" || bad "unreadable body: rc=$rc"

# 7. the text form is unchanged
out=$("$SC" --body-file "$TMP/badfile.md" 2>&1); rc=$?
[ "$rc" -eq 1 ] && grep <<<"$out" -q "1/2 claims hold." && grep <<<"$out" -q "THE DOC IS WRONG" \
  && ok "text form: exit 1, '1/2 claims hold.'" || bad "text form changed: rc=$rc"

# 8. --help still reaches the USAGE block (the header grew)
grep <<<"$("$SC" --help 2>&1)" -q -- "--json" && ok "--help lists --json" || bad "--help does not list --json"

printf '%d ok, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
