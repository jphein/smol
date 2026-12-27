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
stub mktemp 'exec /usr/bin/mktemp "${@//\/dev\/shm/$T/shm}"'
stub bw '[ -z "${VAULT_LOCKED:-}" ] || exit 1; cat "$W/key.pem"'

# One fresh copy of the watch tree per case, so the script's own config stamp stays in the temp dir.
push() { # case-name args...
  T="$W/$1"; shift
  mkdir -p "$T/tools" "$T/.cargo" "$T/shm"
  cp "$SRC" "$T/tools/ota_push.sh"
  printf '[env]\nMQTT_BROKER="192.0.2.1:1883"\nOTA_URL="http://192.0.2.1:8000/watch.bin"\n' > "$T/.cargo/config.toml"
  rm -rf "$W/served" "$W"/*.args; mkdir "$W/served"
  env -u FEATURES W="$W" T="$T" TMPDIR="$T/shm" PATH="$W/bin:$PATH" bash "$T/tools/ota_push.sh" "$@" > "$T/out" 2>&1
  rc=$?
}
leftovers() { find "$T/tmp" "$T/shm" -mindepth 1 2>/dev/null | head -n 5; }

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

if [ $fails = 0 ]; then echo "test_ota_push: all cases pass"; else echo "test_ota_push: $fails FAILED"; exit 1; fi
