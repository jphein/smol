#!/usr/bin/env bash
# test_ota_verify.sh — regression suite for tools/ota_verify.sh.
#
# NO broker, NO hardware, NO cargo. Each case replays a canned MQTT log through the REAL script via
# its OTA_VERIFY_FIXTURE seam, then asserts the verdict AND the specific finding text.
#
# Two properties this suite exists to lock, because both were broken in production:
#
#   1. THE INVARIANT — a verdict may come only from a transition observed LIVE (retain=0) inside the
#      window. `retained_only_ghosts` is the pure form of this: a complete, perfectly consistent OTA
#      story told ENTIRELY by retained messages must NEVER be a PASS.
#   2. NO MASKING — every check is evaluated every poll, so a finding can never delete another. The
#      `n4_cc0_masks_deathpoint` / `n5_retained_atslot_ghost` cases assert that a wrong-or-ambiguous
#      check still prints while the RIGHT verdict is the headline. That slot masked a genuine
#      death-point four separate times before the restructure.
#
# The fixture format is the harness's own log format, `<retain>\t<topic>\t<payload>`, optionally
# prefixed `@<seconds>\t` to be delivered that many seconds in. Unprefixed lines are the
# retained-at-subscribe batch. Timed lines are what make a TRANSITION expressible.
#
# TWO SHARP EDGES FOR FIXTURE AUTHORS:
#
#   1. Replay is SEQUENTIAL, so timestamps must be NON-DECREASING. An unprefixed line placed AFTER an
#      `@5` line lands at t=5, not t=0 — the replayer is already past t=5 and never goes back. Put the
#      whole retained batch first. (Raised by oracle-verify while auditing this seam.)
#   2. ABSENCE-OF-SIGNAL ASSERTIONS ARE THE RACY FAMILY, and they need a margin rule beside them.
#      Presence survives coarse polling — the signal is still there on the next poll. Absence does
#      not: "no retry within N seconds" is answered by which side of a sleep the loop lands on. So for
#      any assertion of the form "X did NOT happen within N", the window must close more than
#      N + poll-jitter after the last relevant event, and N itself must EXCEED the poll interval. The
#      script now REFUSES a threshold at or below POLL (exit 4) so the second half is structural
#      rather than remembered. This case is the cautionary tale: written as RETRY_GRACE=1 with POLL=1
#      and window=8 against retries at t=3,5,7,8, it was measured 60% NON-DETERMINISTIC by an auditor
#      on a frozen tree — the test I had named as the one to beat was itself the least trustworthy
#      thing in the suite.
#
#      THE DETERMINISTIC END STATE, not yet built (oracle-verify's proposal, accepted as the right
#      direction): a VIRTUAL CLOCK — let the replayer own time and have the script read `now()`
#      through a seam, so a fixture timeline is exact and load-independent. That removes this whole
#      class instead of bounding it, which is the same argument this file makes everywhere else.
#      Deliberately NOT done in this pass: it requires two-way coordination between replayer and poll
#      loop, and a subtle bug there makes tests pass FOR THE WRONG REASON — the one outcome worse
#      than flakiness. Until it exists, obey the margin rule above.
#
#   3. A RAW CAPTURE WITH NO `@<elapsed>` PREFIXES UNDERSTATES ITSELF, silently. Every line lands at
#      t=0, so the poll loop only ever observes the FINAL value of each topic. Measured on a real id51
#      capture: raw replay gave `restarts=0 monotonic=yes`, timed replay of the IDENTICAL BYTES gave
#      `restarts=1 monotonic=NO` — four backward offset moves were in the file and none were
#      observable. Dropping a raw capture in as a fixture therefore yields a FALSE GREEN.
#      `tools/ota_capture.sh` emits the prefixes for exactly this reason.
#
#   4. TIME-SCALING A FIXTURE IS UNSAFE for any assertion comparing OUR elapsed clock against a
#      DEVICE-REPORTED duration — `up=`, `tage=`, anything the board measures about itself. Those values
#      live in the PAYLOAD and do not scale when you divide the timeline. The auditor scaled a real
#      capture by 8, left `up=300` untouched, and got a false `F=NO` it nearly reported as a live
#      false negative. If you scale the timeline, scale those fields by the same factor — and say in
#      the fixture header exactly which fields you touched.
#
#   5. Leave GENEROUS margins around anything time-derived. A stall episode is only counted if a poll
#      lands inside the frozen span, and under the suite's own load a poll iteration can stretch well
#      past POLL seconds. `retry_restart_then_pass` originally had a 4 s frozen span with
#      STALL_AFTER=2 and passed on a loaded box while FAILING in a pristine checkout — a flaky
#      assertion, which is worse than no assertion because it REDs a future audit at random. The span
#      is now 9 s. If an assertion depends on a poll landing in an interval, make the interval wide.
#
# Run:  tools/test_ota_verify.sh        (exit 0 = all green)
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPT="$HERE/ota_verify.sh"
CASES="$HERE/test_ota_verify_cases"
# exit 4, not 2: bash itself returns 2 for a syntax error, so a suite that exits 2 is
# indistinguishable from a suite that failed to parse. An auditor hit exactly that ambiguity.
[ -x "$SCRIPT" ] || [ -f "$SCRIPT" ] || { echo "missing $SCRIPT" >&2; exit 4; }
[ -d "$CASES" ] || { echo "missing $CASES" >&2; exit 4; }

pass=0; fail=0; OUT=""; RC=0
# Compressed thresholds so a stall case takes ~3 s instead of ~153 s. These are the only knobs the
# tests move; every code path under test is the shipped one. STALL_AFTER (data plane) and RETRY_GRACE
# (control plane) are separate on purpose — see the header of ota_verify.sh — and the
# `knobs_are_independent` case below proves moving one does not move the other.
export OTA_VERIFY_STALL_AFTER=2 OTA_VERIFY_RETRY_GRACE=2 OTA_VERIFY_POLL=1 OTA_VERIFY_SETTLE=1

run() { # run <case-file> <id> <target> <window>
  # `.mqtt`, not `.log`: the repo's .gitignore has a blanket `*.log`, so fixtures named .log are
  # silently NOT committed — the suite would pass here and be missing its cases for everyone else.
  OUT="$(OTA_VERIFY_FIXTURE="$CASES/$1.mqtt" bash "$SCRIPT" "$2" "$3" "$4" 2>&1)"; RC=$?
  printf '\n── %s (id%s → v%s)\n' "$1" "$2" "$3"
}
ok()   { pass=$((pass+1)); printf '   ok   - %s\n' "$1"; }
bad()  { fail=$((fail+1)); printf '   FAIL - %s\n' "$1"; }
# ── assertions use PURE BASH, no pipelines, and that is a correctness requirement ──────────────
# `printf '%s' "$OUT" | grep -qaF "$pat"` under `pipefail` returns non-zero EVEN WHEN THE PATTERN
# MATCHES: `grep -q` exits on first match without draining, the writer takes EPIPE, and pipefail
# surfaces the WRITER's status as the pipeline's. `case` was 0 in 1500 runs.
#
# THE RULE IS ABSOLUTE, and deliberately simpler than the model behind it:
#   NEVER let `cmd | grep -q` STATUS decide anything under `pipefail` — any size, any match position,
#   any grep implementation.
# It is stated that way because the model went through three wrong versions (one mine, two from the
# auditor who found the real rate), and the rule is invariant to which of them is right.
#
# THE MECHANISM, now RESOLVED — and the variable is BYTES REMAINING AFTER THE MATCH. Not position, not
# load. EPIPE occurs iff the writer still has unwritten bytes when `grep -q` exits, so the rate scales
# with the residual and becomes CERTAIN once more than the pipe buffer remains. Reconciling measurement,
# 263 KB payload, 300 iterations, same box, same minute:
#     match at the TRUE END (0 bytes after)       ugrep 0/300  ·  GNU 3.11 0/300
#     match + ONE trailing line (16 bytes after)  ugrep 1/300  ·  GNU 3.11 9/300
# SIXTEEN BYTES after the match is enough. Three models preceded this one — "position-independent"
# (mine), "position is load-bearing" (the auditor's), "possibly load-dependent" (mine again) — and all
# three were wrong. "Position" was only ever a proxy for the residual, and the proxy broke exactly where
# two probes differed by one trailing line: that single difference is the whole 14/400-vs-0/200
# contradiction we spent a round unable to reconcile. It also explains my 3/1500 at 2.9 KB, which was a
# second-to-last-line match, i.e. a few bytes remaining.
#
# DO NOT read "a match at the end is safe" out of these numbers. That holds only for a match at the
# LITERAL final bytes, which nobody controls in a real log — a log gains trailing output the moment
# anything is appended. It is a WORSE trap than "late is safe" because it is almost true.
#
# THE METHOD LESSON, which outlives the mechanism and is the reason this block is so long.
# Four wrong beliefs were produced during this investigation — "position-independent" (mine),
# "position is load-bearing" (the auditor's), "possibly load-dependent" (mine again), and a false
# `F=NO` from scaling a fixture's timeline while leaving a device-reported `up=` unscaled (the
# auditor's). EVERY ONE was falsified by RE-READING THE FIXTURE, not by collecting more data. More
# iterations would have ENTRENCHED each of them, because each was self-consistent within the probe
# that produced it: a probe whose match sat at the end of its payload genuinely never flakes, and a
# scaled timeline genuinely does fail F. So the operational rule is not "measure more":
#
#     BEFORE YOU BELIEVE A MEASUREMENT, READ THE THING YOU MEASURED.
#
# Which is this file's founding lesson one level up — a summary is not evidence, INCLUDING a summary
# you wrote yourself. The harness learned not to trust a retained value; its authors had to learn not
# to trust their own probes.
#
# A SECOND GENERAL POINT, from the same review: `restarts` and `monotonic` are safe as EVIDENCE and
# were unsafe as a THRESHOLD INPUT — the identical signal, and `+ restarts` for conjunct C would have
# handed back a known false PASS while printing the same number harmlessly in the evidence block.
# WHERE A VALUE IS CONSUMED MATTERS AS MUCH AS WHETHER IT IS TRUE. When adding a field here, ask not
# only "is this correct?" but "what decision will it be allowed to make?"
#
# Also firmly established:
#   * NOT implementation-specific — GNU grep 3.11 (`/usr/bin/grep`) and ugrep 7.5.0 (bare `grep` here)
#     both exhibit it, so the hazard travels to CI. Implementation changes the RATE, not the existence:
#     GNU flaked 9x more often than ugrep at identical residual, so a site that looks clean on this box
#     can be materially worse on a runner.
#   * THE PIPELINE IS THE DEFECT, NOT GREP. The same `grep -qaF` reading a FILE, where EPIPE is
#     impossible: 0/400 here, 0/2000 for the auditor.
#
# At ~124 assertions per run the race alone gave a ~25% chance of at least one PHANTOM FAILURE, which
# is exactly what produced the wandering counts (100/2, 119/4, 122/2, 124/0) across otherwise
# identical runs — including two failures I could not reproduce and briefly suspected in the code under
# test. A flaky assertion is worse than no assertion: it REDs an audit at random and teaches everyone
# to re-run until green.
verdict_is() { # verdict_is <expected>
  local got="${OUT#*VERDICT: }"; got="${got%%[! A-Z]*}"; got="${got%% *}"
  [ "$got" = "$1" ] && ok "verdict $1" || bad "verdict: want $1, got ${got:-<none>}"
}
rc_is()  { [ "$RC" = "$1" ] && ok "exit $1" || bad "exit: want $1, got $RC"; }
has()    { case "$OUT" in *"$2"*) ok "$1";; *) bad "$1 (missing: $2)";; esac; }
hasnt()  { case "$OUT" in *"$2"*) bad "$1 (unexpected: $2)";; *) ok "$1";; esac; }
# A proof conjunct's state, read off the proof block: proof <A|B|C|D|E|F> <yes|NO>
# y() renders 'yes' or 'NO ' (3 chars, padded), so match the padded form exactly.
proof()  { local p="$2"; [ "$p" = NO ] && p="NO "
  case "$OUT" in *"[$p] $1 "*) ok "proof $1=$2";; *) bad "proof $1: want $2";; esac; }

echo "═══ THE CANONICAL PASS · real fleet bytes, not ours ═══"
# id50 912→913, captured live 2026-07-28 by tools/ota_capture.sh, timeline and `up=` both /8 (see the
# fixture header). This is the ONLY fixture that cannot be wrong about the schema, because the fleet
# produced every field: real truncation (cut=139), real crown churn mid-OTA (MC|5 → MC|51 → MC|8), a
# real post-completion retry artefact, and a real single-boot increment. It certifies a genuine OTA —
# something this harness could not do AT ALL for most of its life, and then refused to do for two
# systematic reasons only a live run exposed.
# Thresholds are scaled with the timeline; RETRY_GRACE=19 is 150/8 and STALL_AFTER=4 is 30/8.
OUT="$(OTA_VERIFY_STALL_AFTER=4 OTA_VERIFY_RETRY_GRACE=19 \
       OTA_VERIFY_FIXTURE="$CASES/live_id50_913.mqtt" bash "$SCRIPT" 50 913 65 2>&1)"; RC=$?
printf '\n── live_id50_913 (id50 → v913, REAL capture)\n'
verdict_is PASS; rc_is 0
proof A yes; proof B yes; proof C yes; proof D yes; proof E yes; proof F yes
has  "a real single-boot increment"          "C boot incr    14 → 15"
has  "real truncation, named as sent-and-lost" "cut=139 bytes"
# The artefact that would have defeated the pre-latch code: `relay-failed retry=1` arrives AFTER the
# completion publish, so the old arm re-armed on a finished transfer.
has  "post-completion retry cannot un-finish it" "live completion already observed"
hasnt "and no death-point on a successful OTA"   "[FAIL   ] DEATH-POINT"

echo
echo "═══ PASS must be REACHABLE (synthetic supplement) ═══"
run pass_peer_sourced 8 907 12
verdict_is PASS; rc_is 0
proof A yes; proof B yes; proof C yes; proof D yes; proof E yes
has "reports the live flip"      "state 906→907"
has "reports the slot flip"      "slot 0→1"
has "credits the peer holder"    "PEER-SOURCED"

echo
echo "═══ N1 · an EMPTY baseline must not satisfy 'baseline != TARGET' ═══"
run n1_no_baseline_state 8 907 4
verdict_is UNPROVEN; rc_is 1
proof A NO
hasnt "no false 'real OTA' claim" "over the air"
# The first thing ever observed IS the live 907, so there is no prior version to flip FROM. The
# harness must say that, not invent a baseline — the old code read the empty baseline as
# "!= TARGET" and printed `v? → v907 … real OTA-over-WiFi`.
has   "no baseline to flip from"  "already on v907 at our FIRST observation"
# ...and when the operand truly never arrives, it must print `unknown`, never a value.
run n1b_state_never_arrives 8 907 4
verdict_is UNPROVEN; rc_is 1
proof A NO
has   "absent operand prints unknown" "A state flip   unknown → unknown"
hasnt "and is never a verdict"        "over the air"

echo
echo "═══ N2 · a PERSISTENT ota=confirmed must not read as this run's proof ═══"
echo "     (rtc_fast survives sw/wdt/panic/brownout resets AND a usb-jtag reflash)"
run n2_persistent_confirmed 9 907 4
verdict_is UNPROVEN; rc_is 1
proof B NO; proof C NO
has "no slot flip is the catch"  "B slot flip    1 → 1"
# D is now the VALUE, not the transition (firmware c5a2f47 build-scopes it), so `confirmed → confirmed`
# no longer refuses. Oracle verified B and C carry this fixture without D.
proof D yes
has "B and C refuse it without D"  "delta 2, want EXACTLY 1"
run n2b_usb_reflash 8 907 4
verdict_is UNPROVEN; rc_is 1
proof E NO
has "usb-jtag disqualifies"      "rst=usb-jtag"

echo
echo "═══ N4 · cc=0 is not proof of off-channel, and must mask nothing ═══"
run n4_cc0_masks_deathpoint 8 907 8
verdict_is FAIL; rc_is 1
has "DEATH-POINT is the headline" "VERDICT: FAIL"
has "death-point fired"           "offset frozen at 720000/1440528"
has "cc=0 reported, not acted on" "AMBIGUOUS, so no verdict"
hasnt "no off-channel verdict"    "[FAIL   ] OFF-CHANNEL"
run n4b_cc0_associated_offchannel 8 907 4
verdict_is FAIL; rc_is 1
has "fires when association IS proven" "cc=0 AND ap=1"
has "names whose association it is"    "OWN association"
run n4c_cc2_not_associated 8 907 4
has "cc=2 is not a verdict"       "NOT ASSOCIATED"
hasnt "and never a FAIL"          "[FAIL"
run n4d_heap_not_a_channel 8 907 4
hasnt "heap= is never read as ap=" "[FAIL"
has  "off-channel stays inapplicable" "INAPPLICABLE"

echo
echo "═══ N5 · a retained at=slot ghost must not condemn a successful OTA ═══"
run n5_retained_atslot_ghost 8 907 8
verdict_is PASS; rc_is 0
has "ghost printed, not obeyed"   "RETAINED ota/diag carries at=slot"
run n5b_live_atslot 8 907 4
verdict_is FAIL; rc_is 1
has "a LIVE at=slot still fires"  "a LIVE ota/diag reports at=slot"

echo
echo "═══ N6 · a check that cannot work must SAY so ═══"
run n6_truncated_cut 50 907 4
has "truncation is explicit"      "cut=75 bytes"
has "operands were sent and lost" "SENT and LOST"
run pass_peer_sourced 8 907 12
has "leaf inapplicability is printed" "CANNOT FIRE"

echo
echo "═══ N7 · the second producer (esp32c6-watch constant DIAG) ═══"
run n7_c6_constant_diag 236 907 4
verdict_is UNPROVEN; rc_is 1
has "not reported as a failure"   "UNPROVABLE BY THIS HARNESS, not failed"
has "names the producer"          "esp32c6-watch"
has "explains unreachability"     "STRUCTURALLY UNREACHABLE"

echo
echo "═══ ROLLED BACK · in-window transition vs a persistent marker ═══"
run rollback_inwindow 8 907 4
verdict_is FAIL; rc_is 1
has "reports it as a transition"  "TRANSITION observed live in-window: ota=none → rolled-back"
run rollback_stale_marker 8 907 4
has "stale marker is not proof"   "may predate this run"
hasnt "not claimed as in-window"  "TRANSITION observed live in-window"

echo
echo "═══ THE INVARIANT · retained-only evidence can never be a verdict ═══"
run retained_only_ghosts 8 907 4
verdict_is UNPROVEN; rc_is 1
proof A NO; proof B NO; proof C NO; proof D NO; proof E NO
hasnt "no PASS from ghosts alone" "over the air"
run deathpoint_retained_ghost 8 907 6
hasnt "a retained frozen offset is not a death-point" "[FAIL"
has   "and says why"              "ghost of an earlier attempt"

echo
echo "═══ TIME AXIS · a stall is a RETRY, not a death ═══"
echo "     A real 907 install on id8 SUCCEEDED and this harness reported FAIL DEATH-POINT: it broke"
echo "     out of a 600 s window at ~60 s and never saw the PASS that landed 3.5 min later. The stall"
echo "     reading was right; treating a stall as TERMINAL was wrong. No failure ends the run now."
run retry_restart_then_pass 8 907 14
verdict_is PASS; rc_is 0
has  "a stall then a restart still PASSes" "over the air"
has  "restart from 0 is not corruption"    "monotonic=yes"
has  "the restart is counted"              "restarts from a lower offset=1"
has  "the stall episode is on the record"  "stall episodes=1"
run stall_no_retry_is_death 8 907 8
verdict_is FAIL; rc_is 1
has  "a stall with NO retry signal is a death" "NO retry signal inside the"
has  "and names the grace it measured against" "grace (last retry signal: NONE seen this run;"
has  "and says it was not terminal to the run" "NOT terminal to this run"
# Grace 30, not the suite default 2 (#613): this fixture's retries are 2 s apart, so with grace=2 any
# replay or poll lag made a live retry look stale, and a loaded host read DEATH-POINT 10 runs in 10.
# The case asserts that a retry IS seen, so a wide grace costs it nothing; the narrow half is below.
OTA_VERIFY_RETRY_GRACE=30 run stall_with_retry_not_death 8 907 8
verdict_is UNPROVEN; rc_is 1
hasnt "a retrying transfer is NOT a death-point" "] DEATH-POINT  offset frozen"
has   "prefers the board's own signal"           "the board has NOT given up"
has   "tells the operator to extend the window"  "Re-run with a longer window"
run total_change_resets_hwm 8 907 6
has   "a changed total resets the HWM"  "live progress HWM 100000/1440528"
has   "and is counted as a new image"   "images seen=2"
hasnt "no HWM carried across images"    "HWM 1277952"
run midstream_regression 8 907 6
has   "a regression with no retry is still flagged" "monotonic=NO"
hasnt "and is not excused as a restart"             "restarts from a lower offset=1"

echo
echo "═══ knobs_are_independent · THE TWO THRESHOLDS ARE SEPARATE KNOBS ═══"
echo "     One knob with two semantics is the conflation pattern behind most of this file's defects"
echo "     (cc=0 = off-channel OR unassociated; ota=confirmed = a build OR THIS build). Each was"
echo "     harmless until the two meanings diverged. These must move independently."
# Same fixture, same STALL_AFTER: a WIDE retry-grace forgives the stall (still retrying), a NARROW
# one calls it dead. Only RETRY_GRACE moved, so only the control-plane arm may change.
#
# THE NARROW HALF IS AN ABSENCE-OF-SIGNAL ASSERTION, which is the racy family: presence survives
# coarse polling (the signal is still there next poll), absence does not. It was written as
# RETRY_GRACE=1 with POLL=1 and window=8 against retries at t=3,5,7,8 — sub-poll, and oracle-verify
# measured it 60% NON-DETERMINISTIC (3/5 wrong). Two changes, both removing the mechanism rather than
# lowering the odds: grace=3 is above POLL (the script now REFUSES grace <= POLL outright), and
# window=14 puts the window's close 6 s past the last retry, which is > grace + any plausible jitter.
OUT="$(OTA_VERIFY_RETRY_GRACE=30 OTA_VERIFY_FIXTURE="$CASES/stall_with_retry_not_death.mqtt" \
       bash "$SCRIPT" 8 907 14 2>&1)"; RC=$?
printf '\n── stall_with_retry_not_death · RETRY_GRACE=30 (wide)\n'
verdict_is UNPROVEN
has "a wide retry-grace forgives the stall" "the board has NOT given up"
OUT="$(OTA_VERIFY_RETRY_GRACE=3 OTA_VERIFY_FIXTURE="$CASES/stall_with_retry_not_death.mqtt" \
       bash "$SCRIPT" 8 907 14 2>&1)"; RC=$?
printf '── stall_with_retry_not_death · RETRY_GRACE=3 (narrow), STALL_AFTER unchanged\n'
verdict_is FAIL
has "a narrow retry-grace calls the same stall dead" "NO retry signal inside the 3s grace"
has "and the stall threshold did NOT move with it"   ">= 2s stall-after"
# The retired single knob must fail LOUDLY, not be silently ignored — a caller who sets it believes
# they changed a threshold, and getting the default instead is exactly the class of silent-wrong-answer
# this file exists to prevent.
OUT="$(OTA_VERIFY_STALE=2 OTA_VERIFY_FIXTURE="$CASES/pass_peer_sourced.mqtt" \
       bash "$SCRIPT" 8 907 4 2>&1)"; RC=$?
printf '── the retired OTA_VERIFY_STALE knob\n'
# 2, not 3: a renamed knob is the CALLER's mistake. Sharing code 3 with "could not source mqtt
# password" made an audit read a TEST failure as an ENVIRONMENT failure.
rc_is 4
has "refuses to run rather than ignore it" "OTA_VERIFY_STALE is retired"
has "and names both replacements"          "OTA_VERIFY_RETRY_GRACE"

echo
echo "═══ AUDIT ROUND 2 · findings from oracle-verify ═══"
# O6 — at=slot is the more specific root cause and carries a DIFFERENT instruction (USB-flash it), so
# a death-point CAUSED BY a failed otadata write must not headline as a generic death-point.
run atslot_outranks_deathpoint 8 907 8
verdict_is FAIL; rc_is 1
has   "at=slot headlines over the stall"  "VERDICT: FAIL"
has   "and names the otadata cause first" "AT-SLOT"
has   "the stall still prints underneath" "720000/1440528"
# O4 — trying forever, arriving nowhere. Neither DEATH-POINT (stopped trying) nor STALLED (still
# trying) catches it, and without an arm the board reports extend-the-window forever.
OUT="$(OTA_VERIFY_RETRY_GRACE=30 OTA_VERIFY_FIXTURE="$CASES/retry_loop_no_progress.mqtt" \
       bash "$SCRIPT" 8 907 20 2>&1)"; RC=$?
printf '\n── retry_loop_no_progress · RETRY_GRACE=30 (retries stay fresh)\n'
verdict_is FAIL; rc_is 1
has   "a barren retry loop FAILS"            "RETRY-LOOP"
has   "and says extending has not helped"    "Extending the window has NOT helped"
has   "while owning that it is a so-far claim" "a claim about the run SO FAR"
has   "high-water never advanced"            "NO high-water advance"
hasnt "not left as extend-the-window"        "Re-run with a longer window"
# O5 residual — two gateway caches with different freshness gates (STAT 45 s vs DIAG_FRESH_MS 150 s)
# can hand us a stale ota=none then a fresh confirmed, which LOOKS like an in-window transition for an
# OTA that finished before we subscribed. up= proves whether the BOOT was ours.
run stale_cache_confirmed 8 907 6
verdict_is UNPROVEN; rc_is 1
proof A yes; proof B yes; proof C yes; proof D yes; proof E yes
proof F NO
has   "A-E can all hold and it still is not a PASS" "F boot in-window"
hasnt "no over-claim of having watched it"          "over the air"

# The guard that makes absence-assertions safe by construction: a threshold at or below the poll
# interval is decided by scheduling jitter, so it is refused rather than tolerated.
OUT="$(OTA_VERIFY_RETRY_GRACE=1 OTA_VERIFY_POLL=1 OTA_VERIFY_FIXTURE="$CASES/pass_peer_sourced.mqtt" \
       bash "$SCRIPT" 8 907 4 2>&1)"; RC=$?
printf '── a threshold at or below POLL is refused, not tolerated\n'
rc_is 4
has "names the jitter reason" "decided by scheduling jitter"
has "names the offending knob" "RETRY_GRACE=1 must be GREATER than POLL=1"

echo
echo "═══ AUDIT ROUND 4 · two attacks built by oracle-verify, kept verbatim ═══"
# Q1 — the false PASS that defeated conjunct F. The gateway stops republishing a leaf's diag once its
# cache entry ages out, so the retained topic holds the PRE-OTA record indefinitely; the OTA then
# completes unobserved and any later unrelated reboot (wdt here) resets `up=` while ota=confirmed
# survives in rtc_fast, making F pass again. A-B-D-E-F all hold. Only the BOOT DELTA gives it away:
# 492→495 is three boots, and one in-window OTA reboot is exactly one.
run stale_cache_plus_reboot 8 907 5
verdict_is UNPROVEN; rc_is 1
proof A yes; proof B yes; proof D yes; proof E yes; proof F yes
proof C NO
has   "the boot delta is the tell"      "delta 3, want EXACTLY 1"
hasnt "and it is never a PASS"          "over the air"
# The unreported second attack in the same directory: a BARREN retry sequence that then SUCCEEDS.
# `barren` is history; the RETRY-LOOP verdict is a claim about NOW. Before the fix, a completed OTA
# still carried barren=2 at the final poll and reported CONFLICT with exit 1 — the same "reporting
# failure on an OTA that worked" family as the original death-point bug, in the arm added to fix it.
OUT="$(OTA_VERIFY_RETRY_GRACE=30 OTA_VERIFY_FIXTURE="$CASES/barren_then_success.mqtt" \
       bash "$SCRIPT" 8 907 34 2>&1)"; RC=$?
printf '\n── barren_then_success · RETRY_GRACE=30 (a barren streak that then completes)\n'
verdict_is PASS; rc_is 0
hasnt "a later advance clears the barren streak" "[FAIL   ] RETRY-LOOP"
has   "and it is reported as retrying-AND-progressing" "the high-water advanced between them"
hasnt "and it is not a CONFLICT"                 "CONFLICT"
has   "the stall history is still reported"      "stall episodes=3"

echo
echo "═══ THE RESIDUAL, PINNED · these are DOCUMENTATION tests, not bug tests ═══"
# What survives conjunct C's exactly-one-boot rule plus F: an OTA that completed shortly BEFORE the run,
# seen through a cache exactly one boot stale. The bound is F's slack (30 s + SETTLE + 2·POLL), and it is
# intended. Pinning both sides means a future slack change shows up as a test diff rather than as a
# silently wider hole. Fixtures built by oracle-verify to measure the bound, kept verbatim.
run delta1_up30 8 907 4
verdict_is PASS; rc_is 0
has  "inside the slack, F holds"   "F boot in-window  up=30s"
run delta1_up45 8 907 4
verdict_is UNPROVEN; rc_is 1
proof A yes; proof B yes; proof C yes; proof D yes; proof E yes
proof F NO
has  "outside the slack, F refuses" "F boot in-window  up=45s"

echo
echo "═══ THE LIVE PATH · findings no fixture could produce ═══"
echo "     The lead ran this against a REAL in-flight OTA (id8 → 913, success independently confirmed)."
echo "     144 fixture assertions had passed; the live run found two systematic FALSE NEGATIVES."
# T1 — the headline said the transfer DIED while the evidence said HWM == total. `hwm` is live-only, so
# hwm == total proves the board published completion; a later lower publish re-armed the stall arm.
# Mirror of the barren bug: that used history where NOW was meant, this uses NOW where the historical
# maximum was meant. The tense of the operand is the recurring defect in this file.
run completion_then_lower_publish 8 907 6
hasnt "a later lower publish cannot un-finish a transfer" "[FAIL   ] DEATH-POINT"
has   "completion is latched and says so"                 "live completion already observed"
# The live case, reconstructed from that run's own report (the raw log had been deleted — hence T4).
# window 30, not 12: the real run had elapsed=540s against up=56s. F's slack is
# 30 + SETTLE + 2*POLL, so a short window would refuse F for a reason that has nothing to do
# with what this case exists to test. Keeping `up=56` faithful and widening the window instead.
run live_id8_913_reconstructed 8 913 30
verdict_is PASS; rc_is 0
proof A yes; proof B yes; proof C yes; proof D yes; proof E yes; proof F yes
has  "D passes on the fleet's normal confirmed→confirmed" "D ota token    confirmed → confirmed"
# #323 moved the guarantee from "build-scoped in firmware, trust it" to "build-scoped ON THE WIRE,
# read it", so the D line now cites the target it checked against instead of the commit that made
# the claim credible. A bare `confirmed` (this fixture, a pre-#323 image) must still PASS — refusing
# it would turn a firmware-age difference into a verification failure.
has  "and says the scope was implied, not read"           "scope IMPLIED (pre-#323 image"
hasnt "no death-point on a completed transfer"            "[FAIL   ] DEATH-POINT"
# #323 · the capability the 9 bytes bought: a `confirmed` that vouches for a DIFFERENT build. Before
# #323 this was structurally invisible — confirmed-for-912 and confirmed-for-913 were the same six
# characters, so the harness could only trust the firmware's internal scoping. Now D reads it.
echo
echo "═══ #323 · ota=confirmed:<build> — the scope is READ, not trusted ═══"
run scoped_confirmed_match 8 913 30
verdict_is PASS; rc_is 0
proof D yes
has  "D reads the build off the wire"      "scope READ FROM THE WIRE (#323): vouches for 913"
run scoped_confirmed_mismatch 8 913 30
proof D NO
has  "a token vouching for another build is refused" "SCOPE MISMATCH"
has  "and names both builds"                         "vouches for build 912, not the target 913"
# NOT a `hasnt` on the D marker: `y()` emits `yes`/`NO `, so a `hasnt "[ok ] D ota token"` would be
# unfalsifiable — it asserts the absence of a string this tool never prints. `proof D NO` above is
# the real check on the marker; this asserts the consequence, which is the point of the conjunct.
verdict_is FAIL; rc_is 1

# Oracle's Q1/Q2 — a rollback-then-recover is a legitimate success, and the rollback must leave a trace.
run rollback_then_recover 8 907 8
verdict_is PASS; rc_is 0
proof C yes
has  "both rollback boots are accounted for" "want EXACTLY 3 = 1 OTA boot + 2 per observed rollback episode, 1 seen"
has  "and the rollback is REPORTED"        "rollback episode(s) OBSERVED LIVE in-window"
# T4 — a non-PASS keeps its raw capture and prints the path.
run stale_cache_plus_reboot 8 907 5
has  "a non-PASS keeps its evidence"       "raw capture KEPT for audit:"

echo
echo "═══ INTEROP · tools/ota_capture.sh output must replay VERBATIM ═══"
# The capture tool writes `@<elapsed_s>\t<retain>\t<topic>\t<payload>` plus a `# format:` header, which
# is this seam's format exactly. Asserted so the two tools cannot drift apart silently — a captured
# fixture that fails to parse would look like a harness bug, and a captured fixture whose header lines
# leaked into the log would only be harmless by accident (they happen not to contain a topic pattern).
# Also the reason the capture tool exists at all: an UNTIMED replay of real bytes understates itself —
# the lead measured restarts=0/monotonic=yes on a raw replay vs restarts=1/monotonic=NO on a timed
# replay of the SAME capture, with four backward offset moves present and none observable.
run capture_tool_format 51 913 6
verdict_is PASS; rc_is 0
has "comment header is skipped, not ingested" "A state flip   912 → 913"
has "and the capture's own boot delta reads"  "41 → 42"

echo
echo "═══ A SOURCE SWITCH IS NOT A DATA REGRESSION ═══"
# Found by oracle-verify on a real id51 capture: `1450320|relayfetch` → `294912|self`, i.e. the board
# stopped being relay-fed and started self-fetching. The offset legitimately restarts and the reason is
# IN THE PAYLOAD — `phase` changed. Without reading it, this landed as monotonic=NO, which then got
# quoted inside the DEATH-POINT text as corroborating evidence: a healthy re-source reading as
# corruption. `midstream_regression` is the control — same shape of drop, phase UNCHANGED, still NO.
# This fixture also carries the live-payload field collisions oracle confirmed (`dedup=36` vs `up=`,
# `brst=608:3102:f` vs `rst=`), so the anchored reads are exercised against the real hazard: an
# unanchored `up=` would grab `dedup=36` and hand conjunct F a garbage operand.
run phase_switch_not_regression 51 913 7
has   "a phase change counts as a restart"          "restarts from a lower offset=1"
hasnt "and is NOT called a regression"              "monotonic=NO"
has   "anchored up= ignores dedup=36"               "up=3000s"
run midstream_regression 8 907 6
has   "the control: no phase change, still flagged" "monotonic=NO"

printf '\n════════════════════════════════════════════\n'
printf '  %d passed · %d failed\n' "$pass" "$fail"
printf '════════════════════════════════════════════\n'
[ "$fail" = 0 ] || exit 1
