#!/usr/bin/env bash
# status_check.sh — re-test the machine-checkable claims in issue #148, and FAIL when the doc
# has rotted. (#148)
#
# WHY THIS EXISTS
#
# #148 is the project status doc. It has been rewritten twice, and each time the previous
# snapshot had gone almost entirely stale — the 2026-08-01 revision opens by saying so about the
# 2026-07-20 one, and was itself found stale 24 days later with five falsifiable claims,
# including a Tier-B queue item instructing readers to redo settled work (`#233 merge (PR #247)`
# when #233 was closed and #247 closed-unmerged).
#
# Twice is a pattern, and the cause is structural rather than anyone's diligence: NOTHING MADE
# THE DOCUMENT FAIL. It rotted silently and was rewritten when a human happened to notice. That
# is this repo's signature defect shape (#371) at the document level, and the same shape #384
# fixed for the vendored sigil corpus — a checker nobody invokes is the same shape as prose.
#
# WHERE THE CLAIMS LIVE, AND WHY NOT HERE
#
# The assertions live in #148's BODY, as `<!-- check: … -->` annotations next to the prose they
# anchor. This script holds NO copy of them. That is deliberate and it is the whole design: a
# script carrying its own list of claims would be two statements of one fact, which is exactly
# the rot that let `mesh_elect`'s tag list and #148 itself go stale. There is one statement, in
# the doc, and this file only evaluates it.
#
# Consequence worth stating plainly: editing the prose without editing its annotation makes this
# script fail. That is the designed outcome, not an incident.
#
# WHAT IT CANNOT DO
#
# It does not keep the prose true — only the mechanically checkable half. A paragraph can be
# beautifully wrong about strategy and pass every check here. The value is narrower and real:
# the factual half is the half that sends people to redo settled work.
#
# CHECK FAMILIES  (kind + args, as they appear in the doc)
#   issue-closed <n>            an issue is closed        (and IS an issue, not a PR)
#   issue-open <n>              an issue is open          (and IS an issue, not a PR)
#   pr-merged <n>               a PR is merged
#   pr-closed-unmerged <n>      a PR is closed and was NOT merged
#   branch-absent <name>        no such branch on origin
#   file-exists <path>          path exists in the repo
#   grep-absent <pattern> <dir> pattern does not occur under dir
#
# EXIT CODES
#   0  every claim held
#   1  at least one claim FAILED — the doc is wrong somewhere
#   2  the script could not run (no gh, no network, unreadable body)
#
# USAGE
#   tools/status_check.sh                  # fetch issue #148's live body and check it
#   tools/status_check.sh --body-file F    # check a local copy (used to prove it can fail)
#   tools/status_check.sh --issue N        # check a different issue's annotations
#   tools/status_check.sh --json [...]     # one JSON object on stdout, same exit codes (#581):
#     {issue, source: live|file, total, passed, failed, error, claims: [{line, kind, args,
#      anchor, ok, reason}]}. For a machine caller (the plan). Exit 2 still prints only to
#     stderr: when the instrument could not run there is no verdict to encode.
set -uo pipefail

ISSUE="${SMOL_STATUS_ISSUE:-148}"
BODY_FILE=""
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PASS=0; FAIL=0
FAILED_CLAIMS=()
JSON=0
SOURCE=live
# #581: one record per claim for --json: line, kind, a1, a2, ok, reason, anchor (\x1f-separated)
RECS=()

while [ $# -gt 0 ]; do
  case "$1" in
    --body-file) BODY_FILE="${2:-}"; shift 2 ;;
    --issue)     ISSUE="${2:-}"; shift 2 ;;
    --json)      JSON=1; shift ;;
    -h|--help)   sed -n '2,/^set -uo pipefail/p' "$0" | sed '$d'; exit 0 ;;
    *)           echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

# rec OK MESSAGE — keep the claim for --json. The reason is the message minus the label: every
# bad() call is `bad "$label  [reason]"`, so the bracket text is the reason, verbatim.
rec() {
  local reason="${2#"$label"}"
  reason="${reason#  [}"; reason="${reason%]}"
  RECS+=("$LINE_NO"$'\x1f'"$kind"$'\x1f'"${a1:-}"$'\x1f'"${a2:-}"$'\x1f'"$1"$'\x1f'"$reason"$'\x1f'"$anchor")
}
say()  { [ "$JSON" -eq 1 ] || echo "$@"; }
ok()   { [ "$JSON" -eq 1 ] || printf '  \033[32mPASS\033[0m  %s\n' "$1"; PASS=$((PASS+1)); rec 1 "$1"; }
bad()  { [ "$JSON" -eq 1 ] || printf '  \033[31mFAIL\033[0m  %s\n' "$1"; FAIL=$((FAIL+1)); FAILED_CLAIMS+=("$1"); rec 0 "$1"; }

# emit_json [ERROR] — the --json verdict: one object on stdout
emit_json() {
  printf '%s\x1e' "${RECS[@]+"${RECS[@]}"}" | python3 -c '
import json, sys
issue, source, err = sys.argv[1:4]
claims = []
for r in sys.stdin.read().split("\x1e"):
    if not r:
        continue
    line, kind, a1, a2, ok, reason, anchor = r.split("\x1f")
    claims.append({"line": int(line), "kind": kind, "args": [a for a in (a1, a2) if a],
                   "anchor": anchor, "ok": ok == "1", "reason": "" if ok == "1" else reason})
passed = sum(c["ok"] for c in claims)
print(json.dumps({"issue": issue, "source": source, "total": len(claims), "passed": passed,
                  "failed": len(claims) - passed, "error": err or None, "claims": claims},
                 ensure_ascii=False))
' "$ISSUE" "$SOURCE" "${1:-}"
}

# ── obtain the body ───────────────────────────────────────────────────────────────────────────
if [ -n "$BODY_FILE" ]; then
  [ -r "$BODY_FILE" ] || { echo "cannot read $BODY_FILE" >&2; exit 2; }
  BODY="$(cat "$BODY_FILE")"
  SOURCE=file
  say "── checking #$ISSUE annotations from LOCAL FILE $BODY_FILE"
else
  command -v gh >/dev/null || { echo "gh CLI not found" >&2; exit 2; }
  BODY="$(gh issue view "$ISSUE" --repo "${SMOL_REPO:-jphein/smol}" --json body --jq '.body' 2>/dev/null)" \
    || { echo "could not fetch issue #$ISSUE body" >&2; exit 2; }
  [ -n "$BODY" ] || { echo "issue #$ISSUE body is empty" >&2; exit 2; }
  say "── checking #$ISSUE annotations (live body)"
fi

# ── parse ─────────────────────────────────────────────────────────────────────────────────────
#
# INLINE CODE SPANS ARE STRIPPED FIRST, and this is load-bearing rather than tidiness. #148's own
# opening paragraph explains the convention to the reader by quoting it:
#
#     every factual claim that CAN be machine-checked carries a `<!-- check: … -->` annotation
#
# That is a backticked EXAMPLE, not a claim. A parser that does not strip code spans either fails
# the doc on an unparseable kind ("…") or, worse, counts it as a check that trivially passes —
# and the document would then be teaching its own convention in a way that breaks the tool that
# reads it. Markdown already means "this is an example, not a directive" with backticks; honour it.
#
# After stripping, an unknown kind is a HARD FAIL, not a skip: a typo'd annotation that silently
# passes is precisely the failure this file exists to prevent.
LINE_NO=0
while IFS= read -r line; do
  LINE_NO=$((LINE_NO+1))
  stripped="$(printf '%s' "$line" | sed 's/`[^`]*`//g')"
  case "$stripped" in *'<!-- check:'*) ;; *) continue ;; esac

  # The prose this line anchors — trimmed, for the report. Readers need to know WHICH sentence
  # is wrong, not merely that check #7 failed.
  anchor="$(printf '%s' "$stripped" | sed 's/<!-- check:[^>]*-->//g; s/^[[:space:]-]*//; s/[[:space:]]*$//' | cut -c1-72)"

  while IFS= read -r ann; do
    [ -n "$ann" ] || continue
    kind="$(printf '%s' "$ann" | awk '{print $1}')"
    a1="$(printf '%s' "$ann" | awk '{print $2}')"
    a2="$(printf '%s' "$ann" | awk '{print $3}')"
    label="L$LINE_NO $kind ${a1:-}${a2:+ $a2}  — $anchor"

    case "$kind" in
      issue-closed|issue-open)
        json="$(gh api "repos/${SMOL_REPO:-jphein/smol}/issues/$a1" --jq '{s:.state,p:(.pull_request!=null)}' 2>/dev/null)"
        if [ -z "$json" ]; then bad "$label  [could not read issue $a1]"; continue; fi
        state="$(printf '%s' "$json" | sed -n 's/.*"s":"\([a-z]*\)".*/\1/p')"
        ispr="$(grep <<<"$json" -q '"p":true' && echo yes || echo no)"
        want="${kind#issue-}"
        if [ "$ispr" = yes ]; then bad "$label  [#$a1 is a PR, not an issue]"
        elif [ "$state" = "$want" ]; then ok "$label"
        else bad "$label  [is '$state', expected '$want']"; fi ;;
      pr-merged|pr-closed-unmerged)
        json="$(gh api "repos/${SMOL_REPO:-jphein/smol}/pulls/$a1" --jq '{s:.state,m:.merged}' 2>/dev/null)"
        if [ -z "$json" ]; then bad "$label  [could not read PR $a1]"; continue; fi
        state="$(printf '%s' "$json" | sed -n 's/.*"s":"\([a-z]*\)".*/\1/p')"
        merged="$(grep <<<"$json" -q '"m":true' && echo yes || echo no)"
        if [ "$kind" = pr-merged ]; then
          [ "$merged" = yes ] && ok "$label" || bad "$label  [not merged; state '$state']"
        else
          { [ "$state" = closed ] && [ "$merged" = no ]; } && ok "$label" \
            || bad "$label  [state '$state', merged=$merged]"
        fi ;;
      branch-absent)
        # an unread remote prints nothing, as an absent branch does: only git's exit code tells them apart
        if ! heads="$(git -C "$REPO_ROOT" ls-remote --heads origin "$a1" 2>/dev/null)"; then
          bad "$label  [could not check '$a1' on origin — a vacuous pass is not a pass]"
        elif [ -n "$heads" ]; then
          bad "$label  [branch still exists on origin]"
        else ok "$label"; fi ;;
      file-exists)
        [ -e "$REPO_ROOT/$a1" ] && ok "$label" || bad "$label  [missing from the tree]" ;;
      grep-absent)
        # #426 — ASK ABOUT CODE, NOT PROSE. This used to `grep -rq` the raw source, and it cost a
        # real false RED: `grep-absent ELECT_ENFORCE rust/clock/src` failed #148 because the symbol
        # survives as PROSE in `net.rs:121` and `net/election.rs:143` describing the WATCH's flag.
        # The claim was true; the check was reading comments. A grep cannot tell a live symbol from
        # a sentence about one.
        #
        # Delegated to `tools/rust_comments.py --grep` rather than re-implemented in awk here: one
        # implementation of comment-stripping, two callers, one of them across a process boundary.
        # A second copy in shell is the duplication that module exists to end.
        #   rc 0 = present in CODE · 1 = absent from code · 2 = could not check (never "absent")
        python3 "$REPO_ROOT/tools/rust_comments.py" --grep "$a1" "$REPO_ROOT/$a2" >/dev/null 2>&1
        case $? in
          0) bad "$label  [still present in CODE under $a2]" ;;
          1) ok "$label" ;;
          *) bad "$label  [could not check '$a2' — a vacuous pass is not a pass]" ;;
        esac ;;
      *)
        bad "$label  [UNKNOWN check kind '$kind' — a check nobody can evaluate is not a check]" ;;
    esac
  done < <(grep <<<"$stripped" -o '<!-- check:[^>]*-->' \
             | sed 's/<!-- check:[[:space:]]*//; s/[[:space:]]*-->//')
done <<< "$BODY"

# ── verdict ───────────────────────────────────────────────────────────────────────────────────
TOTAL=$((PASS+FAIL))
if [ "$JSON" -eq 1 ]; then
  if [ "$TOTAL" -eq 0 ]; then
    emit_json "NO CHECKS FOUND in #$ISSUE: the annotations were removed, or the parser is broken."; exit 1
  fi
  emit_json; [ "$FAIL" -eq 0 ] || exit 1; exit 0
fi
echo
if [ "$TOTAL" -eq 0 ]; then
  echo "NO CHECKS FOUND in #$ISSUE — the annotations were removed, or the parser is broken." >&2
  echo "Either way this tool is no longer guarding anything, so that is a failure, not a pass." >&2
  exit 1
fi
echo "$PASS/$TOTAL claims hold."
if [ "$FAIL" -gt 0 ]; then
  echo
  echo "THE DOC IS WRONG in $FAIL place(s):"
  for c in "${FAILED_CLAIMS[@]}"; do echo "  • $c"; done
  echo
  echo "Fix the prose AND its annotation together — they are one statement. If a claim has"
  echo "simply moved on, that is the doc rotting exactly as designed to be caught."
  exit 1
fi
echo "#$ISSUE's machine-checkable half is intact."
