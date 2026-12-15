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
while [ $# -gt 1 ]; do case "$1" in -o) shift 2 ;; -*) shift ;; *) shift; break ;; esac; done
if [ -n "${STUB_TRUNC:-}" ]; then head -c "$STUB_TRUNC" | HOME="$FAKE_HOME" exec sh -c "$1"; fi
HOME="$FAKE_HOME" exec sh -c "$1"
EOF
cat > "$T/stub/systemctl" <<'EOF'
#!/bin/sh
case "$*" in
  *"-p MainPID --value"*) cat "$HOME/pid" ;;
  *"-p ExecStart"*) echo "ExecStart={ path=/usr/bin/python3 ; argv[]=/usr/bin/python3 c.py --status-port 9998 --status-host 127.0.0.1 ; }" ;;
  *restart*) [ -n "${STUB_KEEP_PID:-}" ] || echo $(( $(cat "$HOME/pid") + 1 )) > "$HOME/pid" ;;
  *) exit 1 ;;
esac
EOF
cat > "$T/stub/curl" <<'EOF'
#!/bin/sh
h=${STUB_HASH:-$(cat "$HOME/smol-collector/collector.hash")}; p=${STUB_PID:-$(cat "$HOME/pid")}
printf '{"hash": "%s", "pid": %s}\n' "$h" "$p"
EOF
chmod 755 "$T/stub/ssh" "$T/stub/systemctl" "$T/stub/curl"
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
[ "$r" = 1 ] && grep -q "NOT VERIFIED" "$T/out" && grep -q "Rollback: copy .*backup-" "$T/out" && ok "a stale hash is NOT VERIFIED (1), the backup named" || no "stale hash (rc $r)"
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

fresh; r=$(run STUB_TRUNC=100)
[ "$r" = 2 ] && grep -q "transfer md5" "$T/out" && unchanged && ok "a truncated transfer is refused (2), nothing changed, no staging left" || no "truncated (rc $r)"

fresh; r=$(run --dry-run)
[ "$r" = 0 ] && unchanged && grep -q "dry run" "$T/out" && ok "--dry-run changes nothing (0)" || no "dry run (rc $r)"

printf 'def (\n' > "$T/repo/collector/collector.py"
fresh; r=$(run)
[ "$r" = 2 ] && grep -q "dirty\|uncommitted" "$T/out" && unchanged && ok "a dirty collector/ is refused (2)" || no "dirty (rc $r)"
git -C "$T/repo" -c user.name=t -c user.email=t@t commit -qam broken
fresh; r=$(run)
[ "$r" = 2 ] && grep -q "does not parse" "$T/out" && unchanged && ok "a collector.py that does not parse is refused (2), nothing changed" || no "syntax (rc $r)"

echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ]
