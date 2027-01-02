#!/usr/bin/env bash
# test_ota_push.sh: runs targets/c6-watch/tools/ota_push.sh end to end with every outside command
# stubbed (ssh, scp, fambuild, espflash, the vault CLI). Nothing leaves the temp dir and no real key
# is read: the "vault" hands out a throwaway ed25519 key made here.
#
# Usage: tools/test_ota_push.sh          exit 0 = all cases pass
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC="${OTA_PUSH_UNDER_TEST:-$ROOT/targets/c6-watch/tools/ota_push.sh}"
W="$(mktemp -d "${TMPDIR:-/var/tmp}/test-ota-push-XXXXXX")" || exit 2
trap 'rm -rf "$W"' EXIT
fails=0
ok()  { echo "  ok   - $1"; }
bad() { echo "  FAIL - $1"; fails=$((fails + 1)); }

openssl genpkey -algorithm ed25519 -out "$W/key.pem" 2>/dev/null || { echo "test_ota_push: openssl cannot make an ed25519 key" >&2; exit 2; }
openssl pkey -in "$W/key.pem" -pubout -out "$W/pub.pem" 2>/dev/null

mkdir "$W/bin"
stub() { printf '#!/usr/bin/env bash\n%s\n' "$2" > "$W/bin/$1"; chmod +x "$W/bin/$1"; }
stub fambuild 'echo "$*" >> "$W/fambuild.args"'
# The image carries the build marker, stamped with this run's OTA_BUILD unless a case overrides it.
stub espflash 'printf "\xe9 pretend app image\0" > "${!#}"
e=$(sed -n "s/^OTA_BUILD=\"\(.*\)\"/\1/p" "$T/.cargo/config.toml")
[ -n "${NO_MARKER:-}" ] || printf "WSIGIL:test-sigil|abc1234|v0|OTA=%s\0" "${BAKED:-$e}" >> "${!#}"'
stub ssh 'echo "$*" >> "$W/ssh.args"'
# scp -q SRC DEST: a fetch from familiar makes the file, an upload lands in $W/served/.
stub scp 'case "$2" in familiar:*) echo elf > "$3";; *) cp "$2" "$W/served/$(basename "$3")";; esac'
# The key's temp file goes to $T/shm instead of /dev/shm, so a case can see whether it was removed.
# Everything else mktemp makes lands in $T/other, so the key is told apart from the message file.
stub mktemp '[ -z "${NO_SHM:-}" ] || case "$*" in */dev/shm*) exit 1;; esac
exec /usr/bin/mktemp "${@//\/dev\/shm/$T/shm}"'
# The vault: locked, handing out something that is not a key, or handing out the key and then holding
# until released (20 s at most), so a case can look at the live key file and signal the script.
stub bw '[ -z "${VAULT_LOCKED:-}" ] || exit 1
[ -z "${NOT_A_KEY:-}" ] || { echo "not a key"; exit 0; }
cat "$W/key.pem"
[ -z "${STALL:-}" ] || { touch "$T/stalled"; i=0; while [ ! -e "$T/release" ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i + 1)); done; }'

# One fresh copy of the watch tree per case, so the script's own config stamp stays in the temp dir.
push() { # case-name [--signal SIG] args...   leaves the exit code in $rc
  T="$W/$1"; shift
  mkdir -p "$T/tools" "$T/.cargo" "$T/shm" "$T/other"
  cp "$SRC" "$T/tools/ota_push.sh"
  # The real manifest, unless a case brings its own (or none).
  if [ -n "${MANIFEST:-}" ]; then printf "$MANIFEST" > "$T/target.toml"
  elif [ -z "${NO_MANIFEST:-}" ]; then cp "$ROOT/targets/c6-watch/target.toml" "$T/target.toml"; fi
  printf '[env]\nMQTT_BROKER="192.0.2.1:1883"\nOTA_URL="http://192.0.2.1:8000/watch.bin"\n' > "$T/.cargo/config.toml"
  rm -rf "$W/served" "$W"/*.args; mkdir "$W/served"
  local sig=""
  if [ "${1:-}" = --signal ]; then sig="$2"; shift 2; fi
  # `set -m`: a background job of a non-interactive shell otherwise starts with INT ignored for good.
  set -m
  env -u FEATURES W="$W" T="$T" TMPDIR="$T/other" PATH="$W/bin:$PATH" bash "$T/tools/ota_push.sh" "$@" > "$T/out" 2>&1 &
  local pid=$!
  set +m
  if [ -n "$sig" ]; then
    local i=0
    while [ ! -e "$T/stalled" ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i + 1)); done
    mode="$(stat -c %a "$T"/shm/* 2>/dev/null) $(find "$T/shm" -type f | wc -l)"
    kill -"$sig" "$pid"
    touch "$T/release"
  fi
  wait "$pid"; rc=$?
}
leftovers() { find "$T/tmp" "$T/shm" "$T/other" -mindepth 1 2>/dev/null | head -n 5; }

echo "test_ota_push:"

push plain
if [ $rc = 0 ]; then ok "a plain push exits 0"; else bad "a plain push exits $rc: $(tail -n 1 "$T/out")"; fi
if [ "$(cat "$W/fambuild.args" 2>/dev/null)" = "build --release --bin esp32c6-watch" ]; then
  ok "a plain push builds the default features"; else bad "a plain push did not run the default build"; fi
if grep -q 'OTA|[0-9]*|http' "$W/ssh.args" 2>/dev/null; then ok "a plain push announces"; else bad "a plain push never announced"; fi
mf="$W/served/watch.bin.manifest"
if [ -f "$mf" ]; then
  sed -n 1p "$mf" | tr -d '\n' > "$W/m"
  sed -n 2p "$mf" | xxd -r -p > "$W/sig"
  if openssl pkeyutl -verify -rawin -pubin -inkey "$W/pub.pem" -in "$W/m" -sigfile "$W/sig" >/dev/null 2>&1; then
    ok "the served manifest's signature verifies over its first line"; else bad "the served manifest does not verify"; fi
  want="$(stat -c %s "$W/served/watch.bin")|$(sha256sum "$W/served/watch.bin" | cut -d' ' -f1)"
  if [ "$(cut -d'|' -f2- "$W/m")" = "$want" ]; then
    ok "the manifest names the served image's size and digest"; else bad "the manifest does not match the served image"; fi
else
  bad "a plain push served no manifest"
fi
if [ -d "$T/tmp" ] && [ -z "$(leftovers)" ]; then ok "a finished push leaves no build files and no key file"
else bad "a finished push left files behind (or never got that far): $(leftovers | tr '\n' ' ')"; fi

if [ "$(tr -cd '|' < "$W/m" | wc -c)" = 2 ]; then ok "a plain push signs three fields, no target id"
else bad "a plain push signed '$(cat "$W/m")'"; fi

# #610: --bind-target signs the board's id as a 4th field. The firmware's own id is held to the same
# target.toml by tools/check_ota_targets.py, so the two sides read one list.
push bind --bind-target
id="$(python3 -c 'import sys,tomllib; print(tomllib.load(open(sys.argv[1],"rb"))["name"])' "$ROOT/targets/c6-watch/target.toml")"
mf="$W/served/watch.bin.manifest"
if [ $rc = 0 ] && [ -f "$mf" ]; then
  sed -n 1p "$mf" | tr -d '\n' > "$W/m"
  sed -n 2p "$mf" | xxd -r -p > "$W/sig"
  want="$(stat -c %s "$W/served/watch.bin")|$(sha256sum "$W/served/watch.bin" | cut -d' ' -f1)|$id"
  if [ -n "$id" ] && [ "$(cut -d'|' -f2- "$W/m")" = "$want" ]; then
    ok "--bind-target adds the id from target.toml as the 4th field"; else bad "--bind-target signed '$(cat "$W/m")'"; fi
  if openssl pkeyutl -verify -rawin -pubin -inkey "$W/pub.pem" -in "$W/m" -sigfile "$W/sig" >/dev/null 2>&1; then
    ok "the signature covers the target id"; else bad "--bind-target: the signature does not cover the manifest line"; fi
else
  bad "--bind-target: rc $rc, $(tail -n 1 "$T/out")"; bad "--bind-target served no manifest to verify"
fi

# Every one of these must stop before the build: nothing built, uploaded or announced.
refused() { # label
  if [ $rc = 2 ] && grep -q 'ota_push: --bind-target' "$T/out" && [ ! -f "$W/fambuild.args" ] && [ -z "$(ls "$W/served")" ] && [ ! -f "$W/ssh.args" ]; then
    ok "$1"; else bad "$1: rc $rc, $(tail -n 1 "$T/out")"; fi
}
push bindannounce --bind-target --announce-only
refused "--bind-target with --announce-only is refused: that run signs nothing"
push bindclear --clear --bind-target
refused "--bind-target with --clear is refused: that run signs nothing"
NO_MANIFEST=1 push bindnofile --bind-target
refused "--bind-target without a target.toml is refused"
MANIFEST='chip = "esp32c6"\n[other]\nname = "c6-watch"\n' push bindnoname --bind-target
refused "--bind-target ignores a name in another table and refuses"
MANIFEST='name = "c6|watch"\n' push bindbar --bind-target
refused "--bind-target refuses an id with a bar in it"
MANIFEST='name = "c6-watch-x"\n' push bindlong --bind-target
refused "--bind-target refuses an id of 10 characters, over what the watch accepts"
MANIFEST='name = "c6-watch"\nname = "c5-cyd"\n' push bindtwo --bind-target
refused "--bind-target refuses two names before the first table: the id would hold a newline"
MANIFEST='name = "c6|watch"\nname = "c6-watch"\n' push bindmixed --bind-target
refused "--bind-target refuses a second name even when only one of them is usable"

push features --features story
if [ $rc = 0 ] && [ "$(cat "$W/fambuild.args" 2>/dev/null)" = "build --release --bin esp32c6-watch --features story" ]; then
  ok "--features reaches the build"; else bad "--features story: rc $rc, args '$(cat "$W/fambuild.args" 2>/dev/null)'"; fi

NO_MARKER=1 push nomarker
if [ $rc = 0 ] && grep -q 'WARNING no WSIGIL marker' "$T/out"; then
  ok "an image with no build marker warns and still goes out"; else bad "no build marker: rc $rc, $(tail -n 1 "$T/out")"; fi

BAKED=5 push stale
if [ $rc = 3 ] && [ ! -f "$W/served/watch.bin" ] && [ ! -f "$W/ssh.args" ]; then
  ok "an image baked older than the announce is refused before upload"; else bad "older baked epoch: rc $rc"; fi
if [ -z "$(leftovers)" ]; then ok "a refused push leaves no build files and no key file"; else bad "a refused push left files behind"; fi

VAULT_LOCKED=1 push locked --features story
if [ $rc = 4 ] && [ ! -f "$W/served/watch.bin.manifest" ] && [ ! -f "$W/ssh.args" ]; then
  ok "no signing key: exit 4, no manifest, no announce"; else bad "no signing key: rc $rc"; fi
if [ -z "$(leftovers)" ]; then ok "an aborted push leaves no build files and no key file"; else bad "an aborted push left files behind"; fi

NOT_A_KEY=1 push badkey
if [ $rc = 4 ] && grep -q 'ABORT - ed25519 signing failed' "$T/out" && [ ! -f "$W/served/watch.bin.manifest" ] && [ ! -f "$W/ssh.args" ]; then
  ok "a signing failure: exit 4 with its message, no manifest, no announce"; else bad "signing failure: rc $rc, $(tail -n 1 "$T/out")"; fi
if [ -z "$(leftovers)" ]; then ok "a signing failure leaves no key file"; else bad "a signing failure left files behind: $(leftovers | tr '\n' ' ')"; fi

NO_SHM=1 push noshm
if [ $rc = 4 ] && grep -q 'ABORT - no RAM-backed temp dir' "$T/out" && [ ! -f "$W/served/watch.bin.manifest" ]; then
  ok "no /dev/shm: refused, the key is not written elsewhere"; else bad "no /dev/shm: rc $rc, $(tail -n 1 "$T/out")"; fi

# A signal while the key is live. bash runs the trap once the held vault stub returns.
for s in HUP:129 INT:130 TERM:143; do
  sig="${s%:*}"
  STALL=1 push "sig$sig" --signal "$sig"
  if [ "$mode" = "600 1" ]; then ok "$sig: the live key file is alone in /dev/shm, mode 600"; else bad "$sig: live key file is '$mode' (want '600 1')"; fi
  if [ $rc = "${s#*:}" ] && [ ! -f "$W/served/watch.bin.manifest" ] && [ ! -f "$W/ssh.args" ]; then
    ok "$sig while the key is live: exit $rc, nothing published"; else bad "$sig while the key is live: rc $rc"; fi
  if [ -z "$(leftovers)" ]; then ok "$sig leaves no key file and no build files"; else bad "$sig left files behind: $(leftovers | tr '\n' ' ')"; fi
done

if [ $fails = 0 ]; then echo "test_ota_push: all cases pass"; else echo "test_ota_push: $fails FAILED"; exit 1; fi
