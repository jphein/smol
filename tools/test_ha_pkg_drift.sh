#!/usr/bin/env bash
# test_ha_pkg_drift.sh — prove `ha_deploy.sh packages` (#575) can fail, in every arm, without the HA VM.
#
# WHY. #575: smol_mesh.yaml and smol_telemetry.yaml sat committed-but-undeployed for weeks because the
# only drift report (`status`) always exits 0. `packages` is the exit-coded check; a check whose red
# has never been seen is indistinguishable from one that is always green, so each arm is observed.
#
# HOW. HA_SSH=local + HA_REMOTE_DIR point the script's remote calls at a scratch copy of the repo's
# packages (READ-ONLY on the repo; nothing is sent anywhere). Scratch lives under $TMPDIR / ~/.cache,
# never /tmp (this repo's hookify rule), and is removed on exit.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 2
SH=./tools/ha_deploy.sh
base="${RUNNER_TEMP:-${TMPDIR:-$HOME/.cache}}"; mkdir -p "$base"
live="$(mktemp -d -p "$base" ha-pkg-drift.XXXXXX)"; live2=""; stub=""
# no `set -e` here, so a failed mktemp would leave $live empty and reset() would aim rm/cp at "/" (xreview #576 r1 #3)
[ -n "$live" ] && [ -d "$live" ] || { echo "could not make a scratch dir under $base" >&2; exit 2; }
jl=""; trap 'rm -rf "$live" "$live.out" "$live.err"; [ -n "$jl" ] && rm -rf -- "$jl"; [ -n "${sshstub:-}" ] && rm -rf -- "$sshstub"; [ -n "${gen:-}" ] && rm -rf -- "$gen"; [ -n "${repo2:-}" ] && rm -rf -- "$repo2"; [ -n "${sshdown:-}" ] && rm -rf -- "$sshdown"; [ -n "${ad:-}" ] && { chmod 700 "$ad/shut" 2>/dev/null; rm -rf -- "$ad"; }; [ -n "$live2" ] && rm -rf "$live2"; [ -n "$stub" ] && rm -rf "$stub"' EXIT
pass=0; fail=0
run() { HA_SSH=local HA_REMOTE_DIR="$1" "$SH" packages >"$live.out" 2>&1; echo $?; }
runp() { PATH="$2:$PATH" HA_SSH=local HA_REMOTE_DIR="$1" "$SH" packages >"$live.out" 2>&1; echo $?; }   # with a stub dir first on PATH
expect() { # $1 name, $2 want rc, $3 got rc, $4 optional grep the output must contain
  if [ "$3" = "$2" ] && { [ -z "${4:-}" ] || grep -q -- "$4" "$live.out"; }; then
    pass=$((pass+1)); printf '  ok   %s\n' "$1"
  else
    fail=$((fail+1)); printf '  FAIL %s (rc %s, want %s)\n' "$1" "$3" "$2"; sed 's/^/       /' "$live.out"
  fi
}
reset() { rm -f "$live"/*.yaml; cp ha/packages/*.yaml "$live/"; }

reset;                                     expect "identical copy is in sync"         0 "$(run "$live")"
reset; echo "# live edit" >> "$live/smol_mesh.yaml"
                                           expect "a live-only line is drift"         1 "$(run "$live")" "smol_mesh.yaml *DIFFERS"
reset; sed -i '1d' "$live/smol_telemetry.yaml"
                                           expect "a repo-only line is drift"         1 "$(run "$live")" "smol_telemetry.yaml *DIFFERS"
reset; rm "$live/smol_bard.yaml";          expect "a package missing on live"         1 "$(run "$live")" "smol_bard.yaml *MISSING"
reset; echo "x: 1" > "$live/smol_extra.yaml"
                                           expect "a live-only package"               1 "$(run "$live")" "LIVE-ONLY smol_extra.yaml"
                                           expect "an unreachable live dir is 2, never 'in sync'" 2 "$(run "$live/nope")"
# Arms added after the post-merge review of #576: each was a way to return 0 without having checked.
# /homeassistant/packages is shared (Sen 2026-12-15 08:15): a live-only package that is not smol*.yaml is counted,
# never drift; a live-only smol*.yaml still is, and one of each together is still drift.
reset; echo "x: 1" > "$live/other.yaml"
                                           expect "a live-only package not named smol* is shared: 0, counted"  0 "$(run "$live")" "shared: 1 live package(s) not smol's"
if grep -q 'LIVE-ONLY' "$live.out"; then fail=$((fail+1)); echo "  FAIL a shared package is not reported LIVE-ONLY"; else pass=$((pass+1)); echo "  ok   a shared package is not reported LIVE-ONLY"; fi
reset; echo "x: 1" > "$live/other.yaml"; echo "x: 1" > "$live/smol_extra.yaml"
                                           expect "a live-only smol* beside a shared one is still drift"  1 "$(run "$live")" "LIVE-ONLY smol_extra.yaml"
                                           expect "  ... and the shared one is still counted"  1 "$(run "$live")" "shared: 1 live package(s)"
reset;                                     expect "in sync reports shared: 0"  0 "$(run "$live")" "shared: 0 live package(s)"
# xreview #593 r1 #4: a shared file never masks a missing or different smol package; ownership needs no underscore
reset; echo "x: 1" > "$live/other.yaml"; rm "$live/smol_bard.yaml"
                                           expect "a shared file beside a missing smol package is still drift"  1 "$(run "$live")" "smol_bard.yaml *MISSING"
reset; echo "x: 1" > "$live/other.yaml"; echo "# live edit" >> "$live/smol_mesh.yaml"
                                           expect "a shared file beside a differing smol package is still drift"  1 "$(run "$live")" "smol_mesh.yaml *DIFFERS"
reset; echo "x: 1" > "$live/smolExtra.yaml"
                                           expect "a live-only smolExtra.yaml (no underscore) is smol's: drift"  1 "$(run "$live")" "LIVE-ONLY smolExtra.yaml"
reset; : > "$live/smol_bard.yaml"; empty="$(mktemp -d -p "$base" ha-pkg-empty.XXXXXX)" && [ -d "$empty" ] || { echo "could not make a scratch dir under $base" >&2; exit 2; }; cp "$live"/*.yaml "$empty/"
       : > "$empty/smol_bard.yaml"
                                           expect "two identical empty files are in sync (not MISSING)" 0 "$(HA_LOCAL_DIR=$empty run "$live")"
rm -rf "$empty"
nopk="$(mktemp -d -p "$base" ha-pkg-none.XXXXXX)" && [ -d "$nopk" ] || { echo "could not make a scratch dir under $base" >&2; exit 2; }
reset;                                     expect "an empty repo package list is 2, never 'in sync'" 2 "$(HA_LOCAL_DIR=$nopk run "$live")"
rm -rf "$nopk"
reset; echo "x: 1" > "$live/.hidden.yaml";  expect "a hidden live-only package is listed and counted (shared)"   0 "$(run "$live")" "shared: 1 live package(s)"
reset;                                     expect "a nonexistent repo package dir is 2"  2 "$(HA_LOCAL_DIR=$live/nowhere run "$live")"
sp="$(mktemp -d -p "$base" "ha pkg sp.XXXXXX")" && [ -d "$sp" ] || { echo "could not make a scratch dir under $base" >&2; exit 2; }; cp ha/packages/*.yaml "$sp/"
                                           expect "a live dir path with a space is in sync" 0 "$(run "$sp")"
rm -rf "$sp"
ap="$(mktemp -d -p "$base" "ha-pkg-it's.XXXXXX")" && [ -d "$ap" ] || { echo "could not make a scratch dir under $base" >&2; exit 2; }; cp ha/packages/*.yaml "$ap/"
                                           expect "a live dir path with an apostrophe is in sync" 0 "$(run "$ap")"
rm -rf "$ap"
nl="$(mktemp -d -p "$base" ha-pkg-nl.XXXXXX)" && [ -d "$nl" ] || { echo "could not make a scratch dir under $base" >&2; exit 2; }; cp ha/packages/*.yaml "$nl/"; cp "$nl/smol_bard.yaml" "$nl/a.yaml
smol_bard.yaml"
reset;                                     expect "a package name with a newline is refused (2)" 2 "$(HA_LOCAL_DIR=$nl run "$live")"
rm -rf "$nl"
reset; cp "$live/smol_bard.yaml" "$live/junk
smol_bard.yaml";                           expect "a live file name with a newline is refused (2)" 2 "$(run "$live")"
reset; cp "$live/smol_bard.yaml" "$live/zzzz
";                                         expect "a live name ending in a newline is refused (2)" 2 "$(run "$live")"
reset;                                     expect "a failed scratch mktemp is 2"         2 "$(TMPDIR=$live/no-such-tmp run "$live")"
if [ "$(id -u)" != 0 ]; then
  reset; chmod 000 "$live/smol_mesh.yaml";  expect "an unreadable live file is 2, not drift"  2 "$(run "$live")"
  chmod 644 "$live/smol_mesh.yaml"
  reset; chmod 111 "$live";                 expect "a live dir that exists but cannot be listed is 2" 2 "$(run "$live")"
  chmod 755 "$live"
  lo="$(mktemp -d -p "$base" ha-pkg-lo.XXXXXX)" && [ -d "$lo" ] || { echo "could not make a scratch dir under $base" >&2; exit 2; }; cp ha/packages/*.yaml "$lo/"; chmod 000 "$lo/smol_bard.yaml"
  reset;                                   expect "an unreadable repo file is 2, not drift"  2 "$(HA_LOCAL_DIR=$lo run "$live")"
  chmod 644 "$lo/smol_bard.yaml"; rm -rf "$lo"
else
  echo "  skip the three permission arms (running as root)"
fi
rm -f "$live.out"
printf '%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
# Fault injection (xreview backfill of #580, 2026-11-16): the live-side stages must fail closed one by one. A fresh
# live copy (earlier arms leave permission/newline fixtures behind) and stubs first on PATH that fail ONLY on the live
# side: `find` when run from the live dir (the remote enumeration cd's there; the repo listing does not), `cat` on a
# live path, `cmp` always (the only cmp is the live comparison). `sh` here is /bin/sh (dash on Ubuntu: no pipefail).
live2="$(mktemp -d -p "$base" ha-pkg-fault.XXXXXX)" && [ -d "$live2" ] || { echo "could not make a scratch dir under $base" >&2; exit 2; }; cp ha/packages/*.yaml "$live2/"
stub="$(mktemp -d -p "$base" ha-pkg-stub.XXXXXX)" && [ -d "$stub" ] || { echo "could not make a scratch dir under $base" >&2; exit 2; }
# the live find prints the complete listing and THEN fails (a stat error on an entry): the count matches the listing,
# only find's status says the enumeration failed; a pipeline would have hidden it behind wc's 0
printf '#!/bin/sh\nif [ "$PWD" = "%s" ]; then /usr/bin/find "$@"; exit 1; fi\nexec /usr/bin/find "$@"\n' "$live2" > "$stub/find"; chmod 700 "$stub/find"
                                           expect "a live find that lists everything and then fails is 2, never 'in sync'"  2 "$(runp "$live2" "$stub")" "could not count"
rm -f "$stub/find"; printf '#!/bin/sh\ncase "$1" in "%s"/*) exit 1;; esac\nexec /bin/cat "$@"\n' "$live2" > "$stub/cat"; chmod 700 "$stub/cat"
                                           expect "a failing fetch (cat) of a live file is 2"             2 "$(runp "$live2" "$stub")" "could not read"
rm -f "$stub/cat"; printf '#!/bin/sh\nexit 3\n' > "$stub/cmp"; chmod 700 "$stub/cmp"
                                           expect "a comparison error (cmp exit 3) is 2, never drift or in sync" 2 "$(runp "$live2" "$stub")" "could not compare"
# a tr that fails after find succeeded (a read error on the scratch file): still 2, the stage is not hidden behind wc
rm -f "$stub/cmp"; printf '#!/bin/sh\nexit 1\n' > "$stub/tr"; chmod 700 "$stub/tr"
                                           expect "a failing tr in the live count is 2 (no pipeline hides it)"  2 "$(runp "$live2" "$stub")" "could not count"
# mktemp failing on the live side: 2, and an unrelated file named .c beside the packages survives (nothing is removed
# that was not made)
rm -f "$stub/tr"; printf '#!/bin/sh\n[ "$PWD" = "%s" ] && exit 1\nexec /usr/bin/mktemp "$@"\n' "$live2" > "$stub/mktemp"; chmod 700 "$stub/mktemp"; printf 'keep\n' > "$live2/.c"
                                           expect "a failing mktemp on the live side is 2"  2 "$(runp "$live2" "$stub")" "could not count"
[ "$(cat "$live2/.c" 2>/dev/null)" = keep ] && { pass=$((pass+1)); printf '  ok   %s\n' "a stray .c beside the packages survives a failed count"; } || { fail=$((fail+1)); printf '  FAIL %s\n' "the stray .c was removed or changed"; }
rm -f "$stub/mktemp" "$live2/.c"
# the last stage: a wc that prints a plausible count and then fails (live side only) is 2, never a count
printf '#!/bin/sh\nif [ "$PWD" = "%s" ]; then echo 4; exit 1; fi\nexec /usr/bin/wc "$@"\n' "$live2" > "$stub/wc"; chmod 700 "$stub/wc"
                                           expect "a wc that prints a count and then fails is 2"  2 "$(runp "$live2" "$stub")" "could not count"
rm -f "$stub/wc"
# --- --json (#581): the same verdicts as one object, the same exit codes ------------------------
if command -v jq >/dev/null; then
  jrun() { HA_SSH=local HA_REMOTE_DIR="$1" "$SH" "$2" --json >"$live.out" 2>"$live.err"; echo $?; }
  jexpect() { # $1 name, $2 want rc, $3 got rc, $4 jq filter that must be true on stdout
    if [ "$3" = "$2" ] && jq -e "$4" "$live.out" >/dev/null 2>&1; then pass=$((pass+1)); printf '  ok   %s\n' "$1"
    else fail=$((fail+1)); printf '  FAIL %s (rc %s, want %s)\n' "$1" "$3" "$2"; sed 's/^/       /' "$live.out" "$live.err" | head -12; fi
  }
  # A directory of its own: the cases above leave names with newlines and a dotfile in $live that reset's
  # `*.yaml` glob does not remove, and those are (correctly) refusals here.
  jl="$(mktemp -d -p "$base" ha-pkg-json.XXXXXX)" && [ -d "$jl" ] || { echo "could not make a scratch dir" >&2; exit 2; }
  jreset() { rm -rf -- "$jl" && mkdir "$jl" && cp ha/packages/*.yaml "$jl/"; }
  jreset
  npk="$(ls ha/packages/*.yaml | wc -l)"
  jexpect "packages --json, in sync: 0, every package in_sync" 0 "$(jrun "$jl" packages)" \
    ".mode == \"packages\" and .state == \"in_sync\" and (.packages | length) == $npk and all(.packages[]; .state == \"in_sync\")"
  # THROUGH ssh, not HA_SSH=local: a stub ssh that drains its stdin the way the real one does, then runs the
  # command here. Without rsh's </dev/null the first `cat` ate the loop's package list (live, 2026-12-15), and
  # HA_SSH=local could never show it because `sh -c` does not read stdin.
  sshstub="$(mktemp -d -p "$base" ha-pkg-ssh.XXXXXX)" && [ -d "$sshstub" ] || { echo "could not make a scratch dir" >&2; exit 2; }
  printf '#!/bin/sh\ncat > /dev/null\nfor a; do last="$a"; done\nexec sh -c "$last"\n' > "$sshstub/ssh"; chmod 700 "$sshstub/ssh"
  r=0; PATH="$sshstub:$PATH" HA_SSH=stubhost HA_REMOTE_DIR="$jl" "$SH" packages --json < /dev/null >"$live.out" 2>"$live.err" || r=$?
  jexpect "packages --json over ssh: all $npk packages compared, none skipped by an ssh eating stdin" 0 "$r" \
    "(.packages | length) == $npk and all(.packages[]; .state == \"in_sync\")"
  printf '# drift\n' >> "$jl/smol_bard.yaml"; rm -f "$jl/smol_notify.yaml"; printf 'x: 1\n' > "$jl/smol_extra.yaml"
  jexpect "packages --json, drift: 1, differs + missing + live-only named" 1 "$(jrun "$jl" packages)" \
    '.state == "drift" and any(.packages[]; .name == "smol_bard.yaml" and .state == "differs" and .live_only_lines == 1)
     and any(.packages[]; .name == "smol_notify.yaml" and .state == "missing_on_live")
     and any(.packages[]; .name == "smol_extra.yaml" and .state == "live_only")'
  jreset; printf 'x: 1\n' > "$jl/other.yaml"; printf 'x: 1\n' > "$jl/ember_x.yaml"
  jexpect "packages --json, shared only: 0, in_sync, shared_live 2, nothing live_only" 0 "$(jrun "$jl" packages)" \
    '.state == "in_sync" and .shared_live == 2 and all(.packages[]; .state == "in_sync")'
  jreset
  jexpect "packages --json, in sync: shared_live is 0, not null" 0 "$(jrun "$jl" packages)" '.shared_live == 0'
  printf 'x: 1\n' > "$jl/other.yaml"; printf 'x: 1\n' > "$jl/smol_extra.yaml"
  jexpect "packages --json, drift beside a shared file: 1, live_only named, shared_live 1" 1 "$(jrun "$jl" packages)" \
    '.state == "drift" and .shared_live == 1 and any(.packages[]; .name == "smol_extra.yaml" and .state == "live_only")
     and all(.packages[]; .name != "other.yaml")'
  jreset
  jexpect "packages --json, unreachable: shared_live is null (never a count it did not make)" 2 "$(jrun "$jl/nope" packages)" \
    '.shared_live == null'
  jexpect "packages --json, unreachable: 2, could_not_check with the reason" 2 "$(jrun "$jl/nope" packages)" \
    '.state == "could_not_check" and (.messages | length) > 0'
  # The generator itself: a missing module and an unknown flag are broken runs (2), never 1 (= drift).
  # CI has no websockets; before this, the import failed with 1 and dash reported DRIFT (smol#591 CI).
  shadow="$(mktemp -d -p "$base" ha-pkg-shadow.XXXXXX)" && [ -d "$shadow" ] || { echo "could not make a scratch dir under $base" >&2; exit 2; }
  # Each case names the failure it injects and greps for it, so an earlier failure cannot pass it (r9 #2, #3):
  # $shadow/ok holds empty stand-ins for yaml and websockets, so the import passes on any runner;
  # $shadow/bad adds a websockets that raises.
  mkdir -p "$shadow/ok" "$shadow/bad" && : > "$shadow/ok/yaml.py" && : > "$shadow/ok/websockets.py" \
    && : > "$shadow/bad/yaml.py" && printf 'raise ImportError("shadowed for the test")\n' > "$shadow/bad/websockets.py" \
    || { echo "could not write the shadow modules" >&2; exit 2; }
  gen() { ( cd ha/dashboard && env -u HA_TOKEN PYTHONPATH="$1" ${2:+HA_TOKEN="$2"} python3 -B build_control_room.py "${@:3}" ) > "$live.out" 2>&1; }
  r=0; gen "$shadow/bad" tok --check || r=$?
  expect "generator, websockets missing: 2, not 1 (drift)" 2 "$r" "shadowed for the test"
  r=0; gen "$shadow/ok" tok --chek || r=$?
  expect "generator, unknown flag: 2, not 1 (drift)" 2 "$r" "unknown argument(s): --chek"
  r=0; gen "$shadow/ok" "" --check || r=$?
  expect "generator, HA_TOKEN unset: 2, not 1 (drift)" 2 "$r" "HA_TOKEN is not set"
  rm -rf -- "$shadow"
  jexpect "dash --json, HA unreachable: 2, could_not_check (never in_sync)" 2 \
    "$(HA_TOKEN=not-a-token HA_WS_URI=ws://127.0.0.1:9/api/websocket jrun "$jl" dash)" \
    '.mode == "dash" and .state == "could_not_check" and (.report | length) > 0'
  jexpect "status --json: 0, packages in sync but dash unreachable is unverified, not clean" 0 \
    "$(HA_TOKEN=not-a-token HA_WS_URI=ws://127.0.0.1:9/api/websocket jrun "$jl" status)" \
    '.mode == "status" and .packages.state == "in_sync" and .dash.state == "could_not_check" and .unverified == true'
  r=0; HA_SSH=local HA_REMOTE_DIR="$jl" "$SH" pull --json >"$live.out" 2>&1 || r=$?
  expect "--json on a writing mode is refused, nothing runs" 1 "$r" "is for status"
  # A later --json must not slip past to a writing mode (xreview #591 r1 #2): refused, and the repo's packages
  # are untouched (pull would have overwritten them from the scratch "live" side, which differs here).
  printf '# would be pulled\n' >> "$jl/smol_bard.yaml"
  repo2="$(mktemp -d -p "$base" ha-pkg-repo.XXXXXX)" && [ -d "$repo2" ] || { echo "could not make a scratch dir" >&2; exit 2; }
  cp ha/packages/*.yaml "$repo2/"
  r=0; PATH="$sshstub:$PATH" HA_SSH=stubhost HA_LOCAL_DIR="$repo2" HA_REMOTE_DIR="$jl" "$SH" pull extra --json \
    < /dev/null >"$live.out" 2>&1 || r=$?
  [ "$r" = 1 ] && grep -q "is for status" "$live.out" && diff -rq ha/packages "$repo2" >/dev/null \
    && { pass=$((pass+1)); printf '  ok   %s\n' "pull with a later --json is refused and writes nothing (scratch repo, real ssh path)"; } \
    || { fail=$((fail+1)); printf '  FAIL %s (rc %s)\n' "pull with a later --json is refused and writes nothing" "$r"; }
  rm -rf -- "$repo2"
  jreset
  r=0; HA_SSH=local HA_REMOTE_DIR="$jl" "$SH" status extra --json >"$live.out" 2>&1 || r=$?
  expect "a read-only mode with --json and another argument is refused" 1 "$r" "takes no other arguments"

  # dash: every generator exit code maps the same in JSON as in text, and a SKIPPED dash is never in_sync.
  gen="$(mktemp -d -p "$base" ha-pkg-gen.XXXXXX)" && [ -d "$gen" ] || { echo "could not make a scratch dir" >&2; exit 2; }
  printf 'import os, sys\nprint("stub generator")\nsys.exit(int(os.environ["STUB_RC"]))\n' > "$gen/gen.py"
  for c in 0:in_sync 1:live_only_cards 2:could_not_check 3:dead_rows 5:uncovered_nodes 7:could_not_check; do
    want="${c%%:*}"; st="${c#*:}"
    t=0; STUB_RC=$want HA_TOKEN=not-a-token HA_DASH_GEN="$gen/gen.py" HA_SSH=local "$SH" dash >/dev/null 2>&1 || t=$?
    jexpect "dash --json, generator exit $want: text exits $t, json says $st" "$t" \
      "$(STUB_RC=$want HA_TOKEN=not-a-token HA_DASH_GEN="$gen/gen.py" jrun "$jl" dash)" ".rc == $want and .state == \"$st\""
  done
  jexpect "dash --json, no generator: 0 as text, but state skipped (never in_sync)" 0 \
    "$(HA_TOKEN=not-a-token HA_DASH_GEN="$gen/none.py" jrun "$jl" dash)" '.state == "skipped"'
  jexpect "status --json with a skipped dash is unverified" 0 \
    "$(HA_TOKEN=not-a-token HA_DASH_GEN="$gen/none.py" jrun "$jl" status)" '.dash.state == "skipped" and .unverified == true'
  jexpect "status --json with dead rows (3) is drift" 0 \
    "$(STUB_RC=3 HA_TOKEN=not-a-token HA_DASH_GEN="$gen/gen.py" jrun "$jl" status)" '.dash.rc == 3 and .drift == true'
  rm -rf -- "$gen"
  # assets, OFFLINE through the stub ssh: the live theme/www paths do not exist on this host, so md5sum
  # prints nothing and exits 1 and every asset is MISSING: drift (1) in text and in JSON alike.
  t=0; PATH="$sshstub:$PATH" HA_SSH=stubhost "$SH" assets < /dev/null >/dev/null 2>&1 || t=$?
  r=0; PATH="$sshstub:$PATH" HA_SSH=stubhost "$SH" assets --json < /dev/null >"$live.out" 2>"$live.err" || r=$?
  jexpect "assets --json via ssh, nothing live: 1 as text ($t), drift" 1 "$r" '.state == "drift"'
  [ "$t" = 1 ] && { pass=$((pass+1)); printf '  ok   %s\n' "assets text via ssh, nothing live: 1"; } \
    || { fail=$((fail+1)); printf '  FAIL %s (rc %s)\n' "assets text via ssh, nothing live: 1" "$t"; }
  # An ssh that fails AS ssh (255): could not check (2), never drift, in text and JSON; status --json unverified.
  sshdown="$(mktemp -d -p "$base" ha-pkg-sshdown.XXXXXX)" && [ -d "$sshdown" ] || { echo "could not make a scratch dir" >&2; exit 2; }
  printf '#!/bin/sh\necho "ssh: connect to host stubhost port 22: Connection refused" >&2\nexit 255\n' > "$sshdown/ssh"; chmod 700 "$sshdown/ssh"
  t=0; PATH="$sshdown:$PATH" HA_SSH=stubhost "$SH" assets < /dev/null >/dev/null 2>&1 || t=$?
  r=0; PATH="$sshdown:$PATH" HA_SSH=stubhost "$SH" assets --json < /dev/null >"$live.out" 2>"$live.err" || r=$?
  jexpect "assets, ssh unreachable: 2 in JSON (text $t), could_not_check" 2 "$r" '.state == "could_not_check"'
  [ "$t" = 2 ] && { pass=$((pass+1)); printf '  ok   %s\n' "assets text, ssh unreachable: 2, never drift"; } \
    || { fail=$((fail+1)); printf '  FAIL %s (rc %s)\n' "assets text, ssh unreachable: 2, never drift" "$t"; }
  # Not only ssh's own 255: no md5sum on the far side (127) and an unreadable file (md5sum fails, mapped to 3)
  # are "could not check" too, never "MISSING" (xreview #591 r3 #1).
  for code in 127 3; do
    printf '#!/bin/sh\nexit %s\n' "$code" > "$sshdown/ssh"; chmod 700 "$sshdown/ssh"
    t=0; PATH="$sshdown:$PATH" HA_SSH=stubhost "$SH" assets < /dev/null >/dev/null 2>&1 || t=$?
    [ "$t" = 2 ] && { pass=$((pass+1)); printf '  ok   %s\n' "assets, far side exits $code: 2, never drift"; } \
      || { fail=$((fail+1)); printf '  FAIL %s (rc %s)\n' "assets, far side exits $code: 2, never drift" "$t"; }
  done
  # The remote loop itself, on real directories through the draining stub (r4 #1): ASSETS is read from the
  # script, so the loop is lifted out and fed two paths of our own.
  loop="$(sed -n '/^assets_live_md5() {/,/^}/p' "$SH")"
  defs="$(grep -E '^q\(\) \{' "$SH"; sed -n '/^asset_fields() {/,/^}/p' "$SH")"   # the script's own, not copies
  if [ -n "$loop" ] && [ "$(id -u)" != 0 ]; then
    ad="$(mktemp -d -p "$base" ha-pkg-assets.XXXXXX)" && [ -d "$ad" ] && mkdir -p "$ad/open" "$ad/shut/inner" \
      || { echo "could not make the assets scratch tree under $base" >&2; exit 2; }
    echo x > "$ad/open/here"
    ln -s "$ad/shut/inner" "$ad/open/link"; ln -s "$ad/open/never" "$ad/open/dangling"
    chmod 000 "$ad/shut"
    tst() { # $1 path -> exit code of assets_live_md5 for that one path, via the draining ssh stub
      ( SSH_OPTS=(); HA_SSH=stubhost; ASSETS=("repo:$1:none"); PATH="$sshstub:$PATH"
        eval "$defs"
        eval "$loop"; assets_live_md5 > /dev/null ) < /dev/null; echo $?; }
    for c in "present:$ad/open/here:0" "absent under a searchable dir:$ad/open/gone:0" \
             "absent-looking under an unsearchable dir:$ad/shut/inner/x:2" "a whole missing tree:$ad/nope/a/b:0" \
             "under a symlink into an unsearchable dir:$ad/open/link/x:2" "a dangling symlink:$ad/open/dangling:2" \
             "under a dangling symlink:$ad/open/dangling/x:2"; do
      n="${c%%:*}"; rest="${c#*:}"; p="${rest%:*}"; want="${rest##*:}"; got="$(tst "$p")"
      [ "$got" = "$want" ] && { pass=$((pass+1)); printf '  ok   %s\n' "assets remote loop, $n: $want"; } \
        || { fail=$((fail+1)); printf '  FAIL %s (got %s, want %s)\n' "assets remote loop, $n" "$got" "$want"; }
    done
    chmod 700 "$ad/shut"; rm -rf -- "$ad"
  else
    printf '  SKIP assets remote-loop cases: running as root (chmod 000 does not bind root)\n'
  fi
  printf '#!/bin/sh\nexit 255\n' > "$sshdown/ssh"; chmod 700 "$sshdown/ssh"
  r=0; PATH="$sshdown:$PATH" HA_SSH=stubhost HA_TOKEN=not-a-token HA_DASH_GEN=/nonexistent/gen.py "$SH" status --json \
    < /dev/null >"$live.out" 2>"$live.err" || r=$?
  jexpect "status --json, ssh unreachable: unverified, assets could_not_check" 0 "$r" \
    '.assets.state == "could_not_check" and .packages.state == "could_not_check" and .unverified == true'
  rm -rf -- "$sshdown" "$sshstub"
  rm -f "$live.err"; rm -rf -- "$jl"
else
  # A missing jq is a FAILURE, not a skip: these cases are the only proof --json can be wrong (xreview #591 r1 #6).
  fail=$((fail+1)); printf '  FAIL --json cases: jq not installed, so they could not run (install jq)\n'
fi
printf '\n%d passed, %d failed\n' "$pass" "$fail"; [ "$fail" = 0 ]
