#!/usr/bin/env bash
# test_deploy.sh — every exit of collector/deploy.sh, against a fake host: no ssh, no systemd, no network.
#
# A scratch git repo holds a copy of collector/ (deploy.sh deploys a COMMIT, so it needs one). The "host" is a
# scratch HOME reached through a stub ssh that runs the remote command locally; stub systemctl keeps a MainPID
# in $HOME/pid (restart bumps it), stub curl answers /api/version from collector.hash and that pid (or from
# STUB_HASH / STUB_PID to model a stale or wrong process). flock, md5sum, mktemp and python3 are the real ones.
# Scratch lives under $TMPDIR / ~/.cache, never /tmp. Flow 903f9cf9, xreview #592 r1.
set -uo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
base="${TMPDIR:-$HOME/.cache}"; mkdir -p "$base"
T="$(mktemp -d -p "$base" collector-deploy.XXXXXX)" && [ -d "$T" ] || { echo "could not make a scratch dir" >&2; exit 2; }
trap 'rm -rf -- "$T"' EXIT
pass=0; fail=0
ok() { pass=$((pass+1)); printf '  ok   %s\n' "$1"; }
no() { fail=$((fail+1)); printf '  FAIL %s\n' "$1"; sed 's/^/       /' "$T/out" | head -15; }

mkdir -p "$T/stub" "$T/repo/collector"
cat > "$T/stub/ssh" <<'EOF'
#!/bin/sh
n=0; while [ $# -gt 1 ]; do case "$1" in -o) shift 2 ;; -n) n=1; shift ;; -*) shift ;; *) shift; break ;; esac; done
[ "$n" = 1 ] && exec < /dev/null   # like ssh -n: the command reads nothing (the dry-run probe)
[ "$n" = 1 ] && [ -n "${STUB_PROBE_SLEEP:-}" ] && sleep "$STUB_PROBE_SLEEP"   # a slow probe, to signal into
# the deploy session (not -n): say it started, then wait, so the test can signal the LOCAL deploy.sh inside it
[ "$n" = 0 ] && [ -n "${STUB_SESSION_SLEEP:-}" ] && { : > "$FAKE_HOME/session-started"; sleep "$STUB_SESSION_SLEEP"; }
if [ -n "${STUB_TRUNC:-}" ] && [ "$n" = 0 ]; then head -c "$STUB_TRUNC" | HOME="$FAKE_HOME" exec sh -c "$1"; fi
HOME="$FAKE_HOME" exec sh -c "$1"
EOF
cat > "$T/stub/systemctl" <<'EOF'
#!/bin/sh
case "$*" in
  *"-p MainPID --value"*) cat "$HOME/pid" ;;
  *"-p ExecStart"*) f="$HOME/smol-collector/collector.py"; [ -z "${STUB_EXEC_OTHER:-}" ] || f="$HOME/smol-collector/old.py"
                    [ -z "${STUB_EXEC_ARG:-}" ] || f="$HOME/smol-collector/old.py $f"   # collector.py only an argument
                    a0=${STUB_EXEC_A0:-/usr/bin/python3}; x=${STUB_EXEC_PATH:-$a0}   # a wrapper; an @-style path
                    echo "ExecStart={ path=$x ; argv[]=$a0 $f --status-port 9998 --status-host 127.0.0.1 ; }" ;;
  *restart*) [ -z "${STUB_RESTART_FAIL:-}" ] || exit 2
             [ -n "${STUB_KEEP_PID:-}" ] || echo $(( $(cat "$HOME/pid") + 1 )) > "$HOME/pid" ;;
  *) exit 1 ;;
esac
EOF
cat > "$T/stub/curl" <<'EOF'
#!/bin/sh
h=${STUB_HASH:-$(cat "$HOME/smol-collector/collector.hash")}; p=${STUB_PID:-$(cat "$HOME/pid")}
printf '{"hash": "%s", "pid": %s}\n' "$h" "$p"
EOF
cat > "$T/stub/ps" <<'EOF'
#!/bin/sh
f="$HOME/smol-collector/collector.py"; [ -z "${STUB_PS_OTHER:-}" ] || f="$HOME/smol-collector/old.py"
[ -z "${STUB_PS_ARG:-}" ] || f="$HOME/smol-collector/old.py $f"   # collector.py only an argument to old.py
echo "${STUB_PS_A0:-/usr/bin/python3} $f --port 9999 --status-port 9998"
EOF
cat > "$T/stub/md5sum" <<'EOF'
#!/bin/sh
[ -z "${STUB_MD5_FAIL:-}" ] || exit 1   # the first md5sum is the local one: the deploy must stop there
PATH="${PATH#*:}" exec md5sum "$@"
EOF
cat > "$T/stub/mv" <<'EOF'
#!/bin/sh
# STUB_MV_SIG: a TERM reaches the deploy script at the rename of the staged collector.py, either before the
# rename happens (it never does) or just after it, before the script can record it (xreview #592 r3 #2).
case "${STUB_MV_SIG:-}:$*" in
  before:*/.collector.py.*) kill -TERM "$PPID"; exit 0 ;;
  after:*/.collector.py.*) PATH="${PATH#*:}" mv "$@"; kill -TERM "$PPID"; exit 0 ;;
esac
PATH="${PATH#*:}" exec mv "$@"
EOF
cat > "$T/stub/base64" <<'EOF'
#!/bin/sh
[ "${1:-}" = -d ] && [ -n "${STUB_B64_FAIL:-}" ] && exit 1
[ "${1:-}" = -d ] && [ -n "${STUB_B64_EMPTY:-}" ] && { cat > /dev/null; exit 0; }
exec /usr/bin/base64 "$@"
EOF
chmod 755 "$T/stub/ssh" "$T/stub/systemctl" "$T/stub/curl" "$T/stub/ps" "$T/stub/base64" "$T/stub/mv" "$T/stub/md5sum"
cp "$here/deploy.sh" "$here/collector.py" "$T/repo/collector/"
git -C "$T/repo" init -q && git -C "$T/repo" add collector && git -C "$T/repo" -c user.name=t -c user.email=t@t commit -qm c \
  || { echo "could not make the scratch repo" >&2; exit 2; }
HASH="$(git -C "$T/repo" log -1 --format=%h --abbrev=7 -- collector/)"

fresh() {  # a host running an OLD collector (old hash 1111111, pid 100)
  rm -rf "$T/home"; mkdir -p "$T/home/smol-collector"
  printf 'OLD = 1\n' > "$T/home/smol-collector/collector.py"; printf '1111111\n' > "$T/home/smol-collector/collector.hash"
  echo 100 > "$T/home/pid"
}
run() {  # run [--dry-run] [VAR=value …]
  local a=(); [ "${1:-}" = --dry-run ] && { a=(--dry-run); shift; }
  env FAKE_HOME="$T/home" PATH="$T/stub:$PATH" COLLECTOR_SSH="$T/stub/ssh" COLLECTOR_HOST=fakehost \
    COLLECTOR_VERIFY_S=2 "$@" bash "$T/repo/collector/deploy.sh" "${a[@]}" > "$T/out" 2>&1; echo $?; }
L="$T/home/smol-collector"
unchanged() { grep -qx 'OLD = 1' "$L/collector.py" && grep -qx 1111111 "$L/collector.hash" && [ -z "$(ls -A "$L" | grep -v -e '^collector\.py$' -e '^collector\.hash$' -e '^\.deploy\.lock$' -e '^backup-')" ]; }

fresh; r=$(run)
[ "$r" = 0 ] && grep -q "VERIFIED /api/version reports $HASH from pid 101" "$T/out" && ok "deploy: verified by hash AND the new MainPID" || no "deploy (rc $r)"
cmp -s "$L/collector.py" "$here/collector.py" && grep -qx "$HASH" "$L/collector.hash" && ok "deploy: the new file and the commit's hash are in place" || no "deploy: files"
b=$(ls -d "$L"/backup-* 2>/dev/null | head -1)
[ -n "$b" ] && grep -qx 'OLD = 1' "$b/collector.py" && grep -qx 1111111 "$b/collector.hash" && ok "deploy: the backup holds the old collector.py AND collector.hash" || no "deploy: backup"
[ -z "$(ls -A "$L" | grep '^\.collector\.py\.')" ] && ok "deploy: no staging file left" || no "deploy: staging left"

fresh; r=$(run STUB_HASH=deadbee)
[ "$r" = 1 ] && grep -q "NOT VERIFIED" "$T/out" && grep -q "Undo: sh .*backup-.*/rollback.sh" "$T/out" && ok "a stale hash is NOT VERIFIED (1), the rollback named" || no "stale hash (rc $r)"
# rollback.sh restores exactly the old state (old file and old stamp)
b=$(ls -d "$L"/backup-* | head -1); env HOME="$T/home" PATH="$T/stub:$PATH" sh "$b/rollback.sh" > "$T/out" 2>&1
unchanged && ok "rollback.sh restores the old collector.py and collector.hash" || no "rollback (stamped)"
# an install with NO earlier stamp: the rollback must remove the new one, not leave it labelling the old code (r2 #4)
fresh; rm "$L/collector.hash"; r=$(run STUB_HASH=deadbee)
b=$(ls -d "$L"/backup-* | head -1); env HOME="$T/home" PATH="$T/stub:$PATH" sh "$b/rollback.sh" > "$T/out" 2>&1
[ "$r" = 1 ] && grep -qx 'OLD = 1' "$L/collector.py" && [ ! -e "$L/collector.hash" ] && ok "rollback from an unstamped install removes the new stamp" || no "rollback (unstamped, rc $r)"
fresh; r=$(run STUB_PS_OTHER=1)
[ "$r" = 1 ] && grep -q "is not running" "$T/out" && ok "the right hash and pid from a process NOT running collector.py is NOT VERIFIED (1)" || no "ps other (rc $r)"
fresh; r=$(run STUB_EXEC_OTHER=1)
[ "$r" = 2 ] && grep -q "ExecStart does not run" "$T/out" && unchanged && ok "a unit that runs another file is refused (2), nothing changed" || no "exec other (rc $r)"
# the program must BE collector.py, not have it as an argument (r3 #1), in the unit and in the live process
fresh; r=$(run STUB_EXEC_ARG=1)
[ "$r" = 2 ] && grep -q "ExecStart does not run" "$T/out" && unchanged && ok "a unit running old.py with collector.py as its ARGUMENT is refused (2)" || no "exec arg (rc $r)"
fresh; r=$(run STUB_PS_ARG=1)
[ "$r" = 1 ] && grep -q "is not running" "$T/out" && ok "a process running old.py with collector.py as its ARGUMENT is NOT VERIFIED (1)" || no "ps arg (rc $r)"
# a signal at the rename: before it nothing changed (2); after it the new file is live (1) (r3 #2)
fresh; r=$(run STUB_MV_SIG=before)
[ "$r" = 2 ] && grep -q interrupted "$T/out" && unchanged && [ -z "$(ls -A "$L" | grep '^\.collector\.py\.')" ] && ok "a signal before the rename is 2, nothing changed, no staging left" || no "signal before mv (rc $r)"
fresh; r=$(run STUB_MV_SIG=after)
[ "$r" = 1 ] && grep -q interrupted "$T/out" && cmp -s "$L/collector.py" "$here/collector.py" && ok "a signal just after the rename is 1 (swapped)" || no "signal after mv (rc $r)"
# no earlier collector.py at all: the rollback must remove the new one (r3 #3)
fresh; rm "$L/collector.py"; r=$(run STUB_HASH=deadbee)
b=$(ls -d "$L"/backup-* | head -1); env HOME="$T/home" PATH="$T/stub:$PATH" sh "$b/rollback.sh" > "$T/out" 2>&1
[ "$r" = 1 ] && [ ! -e "$L/collector.py" ] && grep -qx 1111111 "$L/collector.hash" && ok "rollback from a host with no collector.py removes the new one" || no "rollback (no old file, rc $r)"
# r4 #1: a python3-looking wrapper, or a path= that differs from argv[0], is not python3 running collector.py
fresh; r=$(run STUB_EXEC_A0=/opt/bin/python3.wrapper)
[ "$r" = 2 ] && grep -q "ExecStart does not run" "$T/out" && unchanged && ok "a unit whose program is python3.wrapper is refused (2)" || no "exec wrapper (rc $r)"
fresh; r=$(run STUB_EXEC_PATH=/usr/bin/other)
[ "$r" = 2 ] && grep -q "ExecStart runs '/usr/bin/other'" "$T/out" && unchanged && ok "a unit whose path= is not its argv[0] is refused (2)" || no "exec path (rc $r)"
fresh; r=$(run STUB_EXEC_A0=python3)
[ "$r" = 2 ] && grep -q "ExecStart does not run" "$T/out" && unchanged && ok "a unit whose program is a bare python3 (PATH lookup) is refused (2)" || no "exec bare (rc $r)"
fresh; r=$(run STUB_PS_A0=python3)
[ "$r" = 1 ] && grep -q "is not running" "$T/out" && ok "a process whose program is a bare python3 is NOT VERIFIED (1)" || no "ps bare (rc $r)"
fresh; r=$(run STUB_PS_A0=/opt/bin/python3.wrapper)
[ "$r" = 1 ] && grep -q "is not running" "$T/out" && ok "a process whose program is python3.wrapper is NOT VERIFIED (1)" || no "ps wrapper (rc $r)"
# r4 #3: a symlinked collector.py or a dangling collector.hash link could not be restored: refused
fresh; mv "$L/collector.py" "$T/home/real.py"; ln -s "$T/home/real.py" "$L/collector.py"; r=$(run)
[ "$r" = 2 ] && grep -q "not a regular file" "$T/out" && [ -L "$L/collector.py" ] && grep -qx 'OLD = 1' "$T/home/real.py" && ok "a symlinked collector.py is refused (2), the link untouched" || no "symlink py (rc $r)"
fresh; rm "$L/collector.hash"; ln -s "$T/home/nowhere" "$L/collector.hash"; r=$(run)
[ "$r" = 2 ] && grep -q "not a regular file" "$T/out" && [ -L "$L/collector.hash" ] && grep -qx 'OLD = 1' "$L/collector.py" && ok "a dangling collector.hash link is refused (2)" || no "dangling hash (rc $r)"
# r5 #3: a directory where either file should be is refused too, and left as it was
fresh; rm "$L/collector.hash"; mkdir "$L/collector.hash"; r=$(run)
[ "$r" = 2 ] && grep -q "not a regular file" "$T/out" && [ -d "$L/collector.hash" ] && grep -qx 'OLD = 1' "$L/collector.py" && ok "a directory named collector.hash is refused (2)" || no "dir hash (rc $r)"
fresh; rm "$L/collector.py"; mkdir "$L/collector.py"; r=$(run)
[ "$r" = 2 ] && grep -q "not a regular file" "$T/out" && [ -d "$L/collector.py" ] && grep -qx 1111111 "$L/collector.hash" && ok "a directory named collector.py is refused (2)" || no "dir py (rc $r)"
# r4 #4: a HOME with a shell metacharacter is refused before anything is written
H2="$T/h\$x"; rm -rf "$H2"; mkdir -p "$H2/smol-collector"; printf 'OLD = 1\n' > "$H2/smol-collector/collector.py"; echo 100 > "$H2/pid"
r=$(run FAKE_HOME="$H2")
[ "$r" = 2 ] && grep -q "outside" "$T/out" && grep -qx 'OLD = 1' "$H2/smol-collector/collector.py" && [ -z "$(ls -A "$H2/smol-collector" | grep -v '^collector\.py$')" ] && ok "a HOME holding a \$ is refused (2), nothing written" || no "meta home (rc $r)"
fresh; r=$(run STUB_RESTART_FAIL=1)
[ "$r" = 1 ] && grep -q "restart failed" "$T/out" && ! grep -qx 'OLD = 1' "$L/collector.py" && ok "a failed restart AFTER the swap is 1 (swapped), never 2" || no "restart fail (rc $r)"
fresh; r=$(run STUB_B64_FAIL=1)
[ "$r" = 2 ] && grep -q "cannot decode" "$T/out" && unchanged && ok "a failed decode on the host is 2, never a false 0" || no "b64 (rc $r)"
fresh; r=$(run STUB_B64_EMPTY=1)
[ "$r" = 2 ] && grep -q "cannot decode" "$T/out" && unchanged && ok "a decode that 'succeeds' with nothing is 2, never sh -c \"\" = 0" || no "b64 empty (rc $r)"
fresh; r=$(run STUB_PID=100)
[ "$r" = 1 ] && ok "the right hash from the OLD pid is NOT VERIFIED (1)" || no "old pid (rc $r)"
fresh; r=$(run STUB_KEEP_PID=1)
[ "$r" = 1 ] && ok "a restart that left MainPID unchanged is NOT VERIFIED (1)" || no "kept pid (rc $r)"

fresh; ( flock 9; sleep 4 ) 9>"$L/.deploy.lock" & holder=$!; sleep 0.5
r=$(run); wait "$holder"
[ "$r" = 75 ] && unchanged && ok "a held lock is refused (75), nothing changed" || no "lock (rc $r)"

fresh; r=$(run COLLECTOR_STATUS_PORT='9998;touch x')
[ "$r" = 2 ] && unchanged && ok "a non-numeric port is refused (2) before any ssh" || no "port (rc $r)"
fresh; r=$(run COLLECTOR_HOST='-oProxyCommand=x')
[ "$r" = 2 ] && unchanged && ok "a host that reads as an ssh option is refused (2)" || no "host (rc $r)"
fresh; r=$(run COLLECTOR_VERIFY_S=008)
[ "$r" = 2 ] && unchanged && ok "a deadline with a leading zero (octal) is refused (2)" || no "verify 008 (rc $r)"
fresh; r=$(run COLLECTOR_STATUS_PORT=09998)
[ "$r" = 2 ] && unchanged && ok "a port with a leading zero is refused (2)" || no "port 09998 (rc $r)"

fresh; r=$(run STUB_TRUNC=100)
[ "$r" = 2 ] && grep -q "transfer md5" "$T/out" && unchanged && ok "a truncated transfer is refused (2), nothing changed, no staging left" || no "truncated (rc $r)"

fresh; r=$(run --dry-run)
[ "$r" = 0 ] && unchanged && grep -q "dry run" "$T/out" && ok "--dry-run changes nothing (0)" || no "dry run (rc $r)"

# local preparation that fails is 2 (nothing sent), never set -e's 1 (r3 #4)
# r4 #2: a TERM during the preliminary probe is 2 (nothing sent), not bash's 143
fresh
env FAKE_HOME="$T/home" PATH="$T/stub:$PATH" COLLECTOR_SSH="$T/stub/ssh" COLLECTOR_HOST=fakehost COLLECTOR_VERIFY_S=2 \
  STUB_PROBE_SLEEP=2 bash "$T/repo/collector/deploy.sh" > "$T/out" 2>&1 & dp=$!
sleep 0.7; kill -TERM "$dp"; wait "$dp"; r=$?
[ "$r" = 2 ] && grep -q "interrupted before anything was sent" "$T/out" && unchanged && ok "a TERM during the preliminary probe is 2, nothing changed" || no "local TERM (rc $r)"
# r5 #2: a TERM to the LOCAL deploy.sh once the session has started is STATE UNKNOWN (1), never 2 or 143
fresh
env FAKE_HOME="$T/home" PATH="$T/stub:$PATH" COLLECTOR_SSH="$T/stub/ssh" COLLECTOR_HOST=fakehost COLLECTOR_VERIFY_S=2 \
  STUB_SESSION_SLEEP=2 bash "$T/repo/collector/deploy.sh" > "$T/out" 2>&1 & dp=$!
i=0; while [ ! -e "$T/home/session-started" ] && [ "$i" -lt 50 ]; do sleep 0.1; i=$((i+1)); done
kill -TERM "$dp"; wait "$dp"; r=$?
[ "$r" = 1 ] && [ -e "$T/home/session-started" ] && grep -q "STATE UNKNOWN: interrupted during the deploy session" "$T/out" && ok "a TERM during the deploy session is STATE UNKNOWN (1)" || no "session TERM (rc $r)"
fresh; r=$(run STUB_MD5_FAIL=1)
[ "$r" = 2 ] && grep -q "could not hash" "$T/out" && unchanged && ok "a local md5sum that fails is refused (2)" || no "md5 fails (rc $r)"
fresh; r=$(run GIT_DIR="$T/nope")
[ "$r" = 2 ] && unchanged && ok "a git that cannot read the repo is refused (2), never a clean tree" || no "git fails (rc $r)"

printf 'def (\n' > "$T/repo/collector/collector.py"
fresh; r=$(run)
[ "$r" = 2 ] && grep -q "dirty\|uncommitted" "$T/out" && unchanged && ok "a dirty collector/ is refused (2)" || no "dirty (rc $r)"
git -C "$T/repo" -c user.name=t -c user.email=t@t commit -qam broken
fresh; r=$(run)
[ "$r" = 2 ] && grep -q "does not parse" "$T/out" && unchanged && ok "a collector.py that does not parse is refused (2), nothing changed" || no "syntax (rc $r)"

echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ]
