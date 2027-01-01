#!/usr/bin/env bash
# check_rust_pin.sh [TREE] — the riscv images are built by the Rust release this tree pins, on every host.
#
# WHY. The image depends on the compiler. With `channel = "stable"` the same commit gave a different c3 image on a
# host whose stable was 1.100.1 than on the Actions runner with 1.101.0, and nothing said so. The pin lives in the two
# files rustup reads for those builds: rust/clock/rust-toolchain.toml (c3) and targets/c6-watch/rust-toolchain.toml
# (the c6 and c5 GUI images). This checks that both name ONE exact release, lets rustup install it if it is missing
# (beside the host's own stable, which is not touched), and then asks the rustc that will build what it is: an
# override (RUSTUP_TOOLCHAIN, `rustup override`) beats the file, and only the answer shows that.
# The Xtensa images use the `esp` toolchain and its own pin (XTENSA_PIN in tools/build_hand.sh); not checked here.
#
# Exit: 0 pinned, and rustc and the targets are there · 1 not, with the reason on stderr.
set -euo pipefail
TREE="$(cd "${1:-$(dirname "${BASH_SOURCE[0]}")/..}" && pwd)"
no() { echo "check_rust_pin: $*" >&2; exit 1; }
pin=""
for d in rust/clock targets/c6-watch; do
  f="$d/rust-toolchain.toml"
  [ -r "$TREE/$f" ] || no "no $f"
  ch="$(sed -n 's/^channel *= *"\([^"]*\)".*/\1/p' "$TREE/$f")"
  [[ "$ch" =~ ^1\.[0-9]+\.[0-9]+$ ]] || no "$f has channel '$ch', not one exact release (1.x.y)"
  [ "${pin:=$ch}" = "$ch" ] || no "$f pins $ch, rust/clock pins $pin: one release for all riscv images"
  targets="$(sed -n 's/^targets *= *\[\(.*\)\].*/\1/p' "$TREE/$f" | tr -d '" ')"
  comps="$(sed -n 's/^components *= *\[\(.*\)\].*/\1/p' "$TREE/$f" | tr -d '" ')"
  # Always by exact name: without one, rustup acts on the ACTIVE toolchain, which under an override is the host's stable.
  rustup toolchain install "$ch" --no-self-update --profile minimal ${targets:+-t "$targets"} ${comps:+-c "$comps"} >/dev/null 2>&1 || no "rustup could not install $ch for $d"
  got="$(cd "$TREE/$d" && rustc --version)" || no "rustc does not run in $d"
  [ "$(awk '{print $2}' <<<"$got")" = "$ch" ] || no "rustc in $d is '$got', the pin is $ch (RUSTUP_TOOLCHAIN or a rustup override?)"
  have="$(cd "$TREE/$d" && rustup target list --installed)" || no "cannot list the targets in $d"
  for t in ${targets//,/ }; do
    grep -qx "$t" <<<"$have" || no "target $t is not installed for $ch"
  done
done
echo "check_rust_pin: rustc $pin for every riscv image"
