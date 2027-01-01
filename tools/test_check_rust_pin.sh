#!/usr/bin/env bash
# test_check_rust_pin.sh — tools/check_rust_pin.sh passes only when both toolchain files pin one exact release and the
# rustc that would build answers with it. Fake rustup and rustc; nothing is installed, no network.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
W="$(mktemp -d "${TMPDIR:-/var/tmp}/test-rust-pin.XXXXXX")"; trap 'rm -rf "${W:?}"' EXIT
pass=0; fail=0
ok()  { printf '   PASS %s\n' "$1"; pass=$((pass+1)); }
bad() { printf '   FAIL %s\n' "$1"; fail=$((fail+1)); sed 's/^/        | /' "$W/out" | tail -4; }
mkdir -p "$W/bin" "$W/t/rust/clock" "$W/t/targets/c6-watch"
cat > "$W/bin/rustup" <<'F'
#!/usr/bin/env bash
case "$*" in
  "toolchain install "*) echo "$*" >> "$FAKE_LOG"; [ -z "${FAKE_NO_INSTALL:-}" ] ;;
  "component list --installed --toolchain 1.101.0") [ -n "${FAKE_HAVE:-}" ] && printf '%s\n' $FAKE_HAVE ;;
  "target list --installed") printf '%s\n' ${FAKE_TARGETS:-riscv32imac-unknown-none-elf riscv32imc-unknown-none-elf} ;;
  *) exit 9 ;;
esac
F
printf '#!/usr/bin/env bash\n[ "$*" = --version ] || exit 9\necho "rustc ${FAKE_RUSTC:-1.101.0} (4fe83d837 2026-12-22)"\n' > "$W/bin/rustc"
chmod +x "$W/bin/"*; export PATH="$W/bin:$PATH" FAKE_LOG="$W/log"
files() { # channel of rust/clock, channel of targets/c6-watch
  printf '# channel = "stable" in a comment is not the channel\n[toolchain]\nchannel = "%s"\ntargets = ["riscv32imc-unknown-none-elf", "riscv32imac-unknown-none-elf"]\n' "$1" > "$W/t/rust/clock/rust-toolchain.toml"
  printf '[toolchain]\nchannel    = "%s"\ncomponents = ["rust-src"]\ntargets = ["riscv32imac-unknown-none-elf"]\n' "$2" > "$W/t/targets/c6-watch/rust-toolchain.toml"
}
t() { # want rc, text wanted in the output, name, env...
  local want="$1" text="$2" name="$3" rc; shift 3; : > "$W/log"
  env "$@" bash "$ROOT/tools/check_rust_pin.sh" "$W/t" > "$W/out" 2>&1; rc=$?
  if [ "$rc" = "$want" ] && grep -q -- "$text" "$W/out"; then ok "$name"; else bad "$name (rc $rc)"; fi
}
files 1.101.0 1.101.0
t 0 'rustc 1.101.0' "both files pin 1.101.0 and rustc is 1.101.0" A=1
want="toolchain install 1.101.0 --no-self-update --profile minimal -t riscv32imc-unknown-none-elf,riscv32imac-unknown-none-elf
toolchain install 1.101.0 --no-self-update --profile minimal -t riscv32imac-unknown-none-elf -c rust-src"
[ "$(cat "$W/log")" = "$want" ] && ok "installed on demand, by exact name with each file's targets and components" || bad "installs: $(tr '\n' ' ' < "$W/log")"
t 1 "the pin is 1.101.0" "rustc answers 1.100.1 (an override, or the host's stable)" FAKE_RUSTC=1.100.1
t 1 'could not install' "the release cannot be installed" FAKE_NO_INSTALL=1
t 1 'riscv32imc-unknown-none-elf is not installed' "a target is missing" FAKE_TARGETS=riscv32imac-unknown-none-elf
std=rust-std-riscv32im; all="cargo-x86_64-unknown-linux-gnu rustc-x86_64-unknown-linux-gnu rust-src ${std}c-unknown-none-elf ${std}ac-unknown-none-elf"
t 0 'rustc 1.101.0' "all of it installed and the dist server down: passes" FAKE_NO_INSTALL=1 "FAKE_HAVE=$all"
[ ! -s "$W/log" ] && ok "nothing is installed when nothing is missing" || bad "installs: $(cat "$W/log")"
for gone in rust-src "${std}c-unknown-none-elf"; do
  t 1 'could not install' "$gone missing and the dist server down: refused" FAKE_NO_INSTALL=1 "FAKE_HAVE=${all/$gone/}"
  t 0 'rustc 1.101.0' "$gone missing: installed" "FAKE_HAVE=${all/$gone/}"
  [ "$(grep -c "^toolchain install 1.101.0 " "$W/log")" = 1 ] && ok "one install, for the file that needs $gone" || bad "installs: $(cat "$W/log")"
done
c6="$W/t/targets/c6-watch/rust-toolchain.toml"
# A component is there under its own name, or that name and the host triple; rust-docs-json is not rust-docs.
host=x86_64-unknown-linux-gnu; sed -i 's/^components = .*/components = ["rust-docs"]/' "$c6"
for other in "rust-docs-json-$host" rust-docs-aarch64-apple-darwin; do
  t 1 'could not install' "rust-docs named, only $other installed: refused" FAKE_NO_INSTALL=1 "FAKE_HAVE=$all $other"
done
t 0 'rustc 1.101.0' "rust-docs named and installed for the host: passes" FAKE_NO_INSTALL=1 "FAKE_HAVE=$all rust-docs-$host"
t 1 'could not install' "no cargo in the list, so no host triple: asks rustup" FAKE_NO_INSTALL=1 "FAKE_HAVE=${all#* } rust-docs-$host"
files 1.101.0 1.101.0
sed -i 's/^targets = .*/targets = [\n  "riscv32imac-unknown-none-elf",\n]/' "$c6"
t 1 "'targets' of targets/c6-watch" "a targets array over several lines is refused, not read as empty" A=1
files 1.101.0 1.101.0; sed -i 's/^components = .*/components = [\n  "rust-src",\n]/' "$c6"
t 1 "'components' of targets/c6-watch" "a components array over several lines is refused" A=1
files 1.101.0 1.101.0; sed -i '/^targets/d' "$c6"
t 1 "'targets' of targets/c6-watch" "a file without targets is refused" A=1
files 1.101.0 1.101.0; sed -i '/^components/d; s/^targets.*/& # one [only]/' "$c6"
t 0 'rustc 1.101.0' "no components, and a comment with brackets after targets: fine" A=1
files stable 1.101.0;  t 1 "not one exact release" "rust/clock rides stable" A=1
[ ! -s "$W/log" ] && ok "a channel that is not exact is never passed to rustup" || bad "installs: $(cat "$W/log")"
files 1.101.0 stable;  t 1 "not one exact release" "targets/c6-watch rides stable" FAKE_RUSTC=1.101.0
files 1.101 1.101;     t 1 "not one exact release" "1.101 is not exact: it moves with patch releases" A=1
files 1.101.0 1.100.1; t 1 "one release for all" "the two files disagree" A=1
mv "$W/t/targets/c6-watch/rust-toolchain.toml" "$W/gone"; t 1 'no targets/c6-watch' "a toolchain file is missing" A=1
echo "test_check_rust_pin: $pass passed, $fail failed"
[ "$fail" = 0 ]
