#!/usr/bin/env bash
# test_release_host.sh — prove tools/release_host.sh (Flow 0d3d5064) refuses before any build unless it stands on
# origin's main with a clean tree and the pinned toolchains, builds the workflow's three sets in order, runs the
# GUI credential selftest on an archive copy (never the working tree), and publishes only a complete staging,
# through the unchanged publish_nightly.sh. Fakes: release_targets.sh, ci_provision_gui.sh and publish_nightly.sh
# in a throwaway clone of a local bare "origin"; espflash, rustup and rustc on PATH. No network, no release.
# Section 15 runs the unit's own command with REAL bind mounts (tools/host/at_canonical.sh, passwordless sudo, as on
# the gate host) at a canonical path inside the test's temp dir; the real /home/runner path is never touched.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SUT="$ROOT/tools/release_host.sh"
W="$(mktemp -d "${TMPDIR:-/var/tmp}/test-release-host.XXXXXX")";
cleanup() { # never remove the temp dir through a mount that a failing test left behind
  while mountpoint -q "$W/canon"; do sudo -n umount "$W/canon" || { echo "left mounted: $W/canon" >&2; return; }; done
  rm -rf "${W:?}"
}
trap cleanup EXIT
pass=0; fail=0
ok()  { printf '   PASS %s\n' "$1"; pass=$((pass+1)); }
bad() { printf '   FAIL %s\n' "$1"; fail=$((fail+1)); sed 's/^/        | /' "$W/out" | tail -8; }
unset "${!GIT_@}"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t GIT_CONFIG_NOSYSTEM=1 HOME="$W"

mkdir -p "$W/bin"
cat > "$W/bin/espflash" <<'EOF'
#!/usr/bin/env bash
echo "espflash ${FAKE_ESPFLASH:-4.7.0}"
EOF
cat > "$W/bin/rustup" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "target list --installed") printf '%s\n' ${FAKE_TARGETS:-x86_64-unknown-linux-gnu riscv32imc-unknown-none-elf riscv32imac-unknown-none-elf} ;;
  "toolchain install 1.101.0 "*) ;;
  *) exit 9 ;;
esac
EOF
cat > "$W/bin/rustc" <<'EOF'
#!/usr/bin/env bash
[ "$*" = --version ] && { echo "rustc ${FAKE_RUSTC:-1.101.0} (4fe83d837 2026-12-22)"; exit 0; }
[ "$1" = +esp ] || exit 9
# the real shape (serialhub, 12-22): the fork version is the parenthesised last field; release: says nightly
echo "rustc 1.95.0-nightly (95e5bda86 2026-04-15) (${FAKE_ESP:-1.95.0.0})"; echo "release: 1.95.0-nightly"
EOF
chmod +x "$W/bin/"*
echo 'export LIBCLANG_PATH=/nowhere' > "$W/export-esp.sh"
export PATH="$W/bin:$PATH" ESP_EXPORT="$W/export-esp.sh" GH_REPO=fake/repo FAKE_LOG="$W/log"

git init -q --bare -b main "$W/origin.git"
git clone -q "$W/origin.git" "$W/repo" 2>/dev/null
R="$W/repo"
mkdir -p "$R/tools" "$R/targets/c6-watch"
cp "$SUT" "$R/tools/release_host.sh"
cp "$ROOT/tools/check_rust_pin.sh" "$R/tools/"; mkdir -p "$R/rust/clock"
printf '[toolchain]\nchannel = "1.101.0"\ntargets = ["riscv32imc-unknown-none-elf", "riscv32imac-unknown-none-elf"]\n' | tee "$R/rust/clock/rust-toolchain.toml" > "$R/targets/c6-watch/rust-toolchain.toml"
# The fixture stands at its own canonical path: the copy's CANON_ROOT is the fixture's physical path (case 0 proves
# the shipped value and the refusal anywhere else).
Rp="$(cd "$R" && pwd -P)"
sed -i "s|^CANON_ROOT=\"/home/runner/work/smol/smol\"$|CANON_ROOT=\"$Rp\"|" "$R/tools/release_host.sh"
grep -qx "CANON_ROOT=\"$Rp\"" "$R/tools/release_host.sh" || { echo "fixture: CANON_ROOT not rewritten"; exit 1; }
echo 'XTENSA_PIN="1.95.0.0"' > "$R/tools/build_hand.sh"
echo '[workspace]' > "$R/targets/c6-watch/Cargo.toml"
printf '/tmp/\n' > "$R/.gitignore"
cat > "$R/tools/release_targets.sh" <<'EOF'
#!/usr/bin/env bash
out="$1"; shift
echo "build $* tmpdir=${TMPDIR:-unset}" >> "$FAKE_LOG"
[ "${FAKE_FAIL:-}" = "$1" ] && exit 1
[ "$1" = s3-cyd ] && [ -n "${FAKE_ON_S3:-}" ] && bash -c "$FAKE_ON_S3"
[ "${FAKE_EMPTY:-}" = "$1" ] && exit 0
for t in "$@"; do echo "$t" > "$out/smol-$t-2026-12-22-gabc123.bin"; echo n > "$out/smol-$t-2026-12-22-gabc123.bin.NOTES.md"; done
EOF
cat > "$R/tools/ci_provision_gui.sh" <<'EOF'
#!/usr/bin/env bash
case "$1" in "$FAKE_REPO"/*) echo "selftest-on-worktree $1" >> "$FAKE_LOG"; exit 0 ;; esac
[ -f "$1/Cargo.toml" ] || { echo "selftest-no-archive $1" >> "$FAKE_LOG"; exit 2; }
echo "selftest ${CI_PROVISION_GUI_SELFTEST:-0} $2" >> "$FAKE_LOG"; exit ${FAKE_SELFTEST_RC:-0}
EOF
cat > "$R/tools/publish_nightly.sh" <<'EOF'
#!/usr/bin/env bash
echo "publish $GH_REPO $(cd "$1" && find . -type f | sort | tr '\n' ' ')" >> "$FAKE_LOG"; exit ${FAKE_PUB_RC:-0}
EOF
export FAKE_REPO="$R"
( cd "$R" && git add -A && git commit -qm base && git push -q origin HEAD:main ) || { echo "fixture failed"; exit 1; }

run() { : > "$W/log"; ( cd "$R" && env -u FAKE_FAIL "$@" ) > "$W/out" 2>&1; echo $?; }
rh() { run bash tools/release_host.sh "$@"; }
has() { grep -q -- "$1" "$W/log"; }

echo "0. the canonical build path: the shipped value, the unit binds that path, and anywhere else refuses"
canon="/home/runner/work/smol/smol"; unit_file="$ROOT/tools/host/smol-nightly.service"
if grep -qx "CANON_ROOT=\"$canon\"" "$SUT" && grep -q '^ExecStart=.*tools/host/at_canonical.sh /bin/bash tools/release_host.sh' "$unit_file" \
   && ! grep -vE '^#' "$unit_file" | grep -qE 'mount|ExecStop'; then
  ok "CANON_ROOT is $canon; the unit runs through at_canonical.sh and mounts or unmounts nothing itself"; else bad "CANON_ROOT or the unit drifted"; fi
if [ "$(cd "$ROOT" && pwd -P)" != "$canon" ]; then
  : > "$W/log"; ( cd "$W" && bash "$SUT" --stage-only "$W/never" ) > "$W/out" 2>&1; rc=$?
  if [ "$rc" = 2 ] && ! has build && [ ! -e "$W/never" ] && grep -q 'not at the canonical build path' "$W/out"; then
    ok "the shipped script in this checkout ($(cd "$ROOT" && pwd -P)) refuses, nothing built"; else bad "rc $rc"; fi
else ok "(this checkout IS the canonical path: the shipped-script refusal is shown by the clone below)"; fi
git clone -q "$W/origin.git" "$W/elsewhere" 2>/dev/null
rc=$(run bash -c "cd '$W/elsewhere' && bash tools/release_host.sh --stage-only '$W/never'")
if [ "$rc" = 2 ] && ! has build && [ ! -e "$W/never" ] && grep -q 'not at the canonical build path' "$W/out"; then
  ok "a clone of the same commit at another path refuses"; else bad "rc $rc"; fi
sed -i "s|^CANON_ROOT=.*|CANON_ROOT=\"$W/link\"|" "$W/elsewhere/tools/release_host.sh"; ln -s "$W/elsewhere" "$W/link"
rc=$(run bash -c "cd '$W/link' && bash tools/release_host.sh --stage-only '$W/never'")
if [ "$rc" = 2 ] && ! has build && [ ! -e "$W/never" ] && grep -q "tree is at $W/elsewhere, not at" "$W/out"; then
  ok "a symlink named as the canonical path refuses (cargo would build at the real path)"; else bad "rc $rc"; fi
rm -rf "$W/link" "$W/elsewhere"

echo "1. on origin's main, clean, pinned toolchains: three sets in order, selftest on an archive copy, one publish"
rc=$(rh)
order="$(grep -E '^(build|selftest|publish)' "$W/log" | awk '{print $1, $2, $NF}' | tr '\n' '|')"
if [ "$rc" = 0 ] && [ "$order" = "build c3 tmpdir=unset|selftest 1 riscv32imac-unknown-none-elf|build c6-watch tmpdir=unset|build s3-cyd tmpdir=unset|publish fake/repo ./s3-artifact/smol-s3-cyd-2026-12-22-gabc123.bin.NOTES.md|" ] \
   && grep -q 'publish fake/repo ./riscv-artifacts/smol-c3-.*riscv-gui-artifacts/smol-c5-cyd.*s3-artifact/smol-s3-cyd' "$W/log"; then
  ok "rc 0, order and staged sets as the workflow's jobs"; else bad "rc $rc order $order"; fi

echo "2. HEAD is a commit origin's main does not have: refused before any build (#571)"
( cd "$R" && git checkout -q -b feature && echo x > f && git add f && git commit -qm feature )
rc=$(rh)
if [ "$rc" = 2 ] && ! has build && ! has publish && grep -q 'publishes only from main' "$W/out"; then ok "rc 2, nothing built"; else bad "rc $rc"; fi

echo "3. --stage-only on that branch: builds and stages, never publishes"
rc=$(rh --stage-only "$W/stage")
if [ "$rc" = 0 ] && has 'build s3-cyd' && ! has publish && [ -f "$W/stage/s3-artifact/smol-s3-cyd-2026-12-22-gabc123.bin" ]; then ok "rc 0, staged, no publish"
else bad "rc $rc"; fi
rc=$(rh --stage-only "$W/stage")
if [ "$rc" = 2 ] && ! has build; then ok "a non-empty --stage-only dir is refused"; else bad "rc $rc"; fi
( cd "$R" && git checkout -q main )

echo "4. origin's main moved on: the local HEAD is stale, refused"
( cd "$W" && git clone -q origin.git other 2>/dev/null && cd other && git config user.name t && git config user.email t@t && echo y > g && git add g && git commit -qm ahead && git push -q origin HEAD:main )
rc=$(rh)
if [ "$rc" = 2 ] && ! has build; then ok "rc 2 on a stale main"; else bad "rc $rc"; fi
( cd "$R" && git pull -q --ff-only origin main )

echo "5. a dirty tree, tracked or untracked: refused"
echo changed >> "$R/tools/build_hand.sh"; rc=$(rh)
if [ "$rc" = 2 ] && ! has build; then ok "tracked change refused"; else bad "rc $rc"; fi
( cd "$R" && git checkout -q -- tools/build_hand.sh )
mkdir -p "$R/targets/new" && echo 'artifact = true' > "$R/targets/new/target.toml"; rc=$(rh)
if [ "$rc" = 2 ] && ! has build; then ok "untracked manifest refused"; else bad "rc $rc"; fi
rm -rf "$R/targets/new"

echo "6. toolchains off the pins: refused before any build"
for c in FAKE_ESPFLASH=4.6.0 FAKE_ESP=1.94.0.0 FAKE_RUSTC=1.100.1 "FAKE_TARGETS=riscv32imc-unknown-none-elf"; do
  rc=$(run env "$c" bash tools/release_host.sh)
  if [ "$rc" = 2 ] && ! has build; then ok "$c refused"; else bad "$c rc $rc"; fi
done
rc=$(run env ESP_EXPORT="$W/none" bash tools/release_host.sh)
if [ "$rc" = 2 ] && ! has build; then ok "missing esp export refused"; else bad "rc $rc"; fi

echo "7. a failed or empty build, or a failed selftest: exit 1 and no publish"
for c in FAKE_FAIL=s3-cyd FAKE_EMPTY=c6-watch FAKE_SELFTEST_RC=3; do
  rc=$(run env "$c" bash tools/release_host.sh)
  if [ "$rc" = 1 ] && ! has publish; then ok "$c: rc 1, nothing published"; else bad "$c rc $rc"; fi
done

echo "8. publish_nightly fails: exit 1"
rc=$(run env FAKE_PUB_RC=1 bash tools/release_host.sh)
if [ "$rc" = 1 ] && has publish && grep -q 'FAIL publish' "$W/out"; then ok "rc 1"; else bad "rc $rc"; fi

echo "10. one run per clone: a held lock refuses; a handed-down descriptor is checked, not trusted"
lockf="$R/.git/smol-publish.lock"; : >> "$lockf"
rc=$( : > "$W/log"; ( exec 9>>"$lockf"; flock 9; cd "$R" && bash tools/release_host.sh ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 2 ] && ! has build && grep -q 'another publish run holds' "$W/out"; then ok "a second run refuses"; else bad "rc $rc"; fi
rc=$( : > "$W/log"; ( exec 9>>"$lockf"; flock 9; cd "$R" && exec 7>>"$lockf" && SMOL_PUBLISH_LOCK_FD=7 bash tools/release_host.sh ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 2 ] && ! has build; then ok "the lock file's descriptor while another run holds it: refused"; else bad "rc $rc"; fi
rc=$( : > "$W/log"; ( cd "$R" && exec 7>>"$W/elsewhere" && flock 7 && SMOL_PUBLISH_LOCK_FD=7 bash tools/release_host.sh ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 2 ] && ! has build && grep -q 'is not' "$W/out"; then ok "a locked descriptor on another file: refused"; else bad "rc $rc"; fi
rc=$(run env SMOL_PUBLISH_LOCK_FD=x bash tools/release_host.sh)
if [ "$rc" = 2 ] && ! has build; then ok "a malformed descriptor: refused"; else bad "rc $rc"; fi
rc=$( : > "$W/log"; ( cd "$R" && exec 8>>"$lockf" && flock 8 && SMOL_PUBLISH_LOCK_FD=8 bash tools/release_host.sh ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 0 ] && has publish; then ok "the holder's descriptor handed down: it runs"; else bad "rc $rc"; fi

echo "11. a git status that fails, or one told to hide untracked files, is not a clean tree"
cp "$R/.git/index" "$W/index.bak"; echo garbage > "$R/.git/index"
rc=$(rh)
if [ "$rc" = 2 ] && ! has build; then ok "unreadable index refused"; else bad "rc $rc"; fi
cp "$W/index.bak" "$R/.git/index"
git -C "$R" config status.showUntrackedFiles no
mkdir -p "$R/targets/new" && echo 'artifact = true' > "$R/targets/new/target.toml"; rc=$(rh)
if [ "$rc" = 2 ] && ! has build; then ok "untracked manifest refused with showUntrackedFiles=no"; else bad "rc $rc"; fi
rm -rf "$R/targets/new"; git -C "$R" config --unset status.showUntrackedFiles

echo "12. an esp export file that fails when sourced refuses, even with rustc +esp on PATH"
echo 'return 1' > "$W/bad-export.sh"
rc=$(run env ESP_EXPORT="$W/bad-export.sh" bash tools/release_host.sh)
if [ "$rc" = 2 ] && ! has build; then ok "rc 2, nothing built"; else bad "rc $rc"; fi

echo "12b. a failing line in the middle of the export file (on its second sourcing, the S3 build): no publish"
printf '[ -e "%s/sourced" ] && false\ntouch "%s/sourced"\nexport X=1\n' "$W" "$W" > "$W/mid-export.sh"; rm -f "$W/sourced"
rc=$(run env ESP_EXPORT="$W/mid-export.sh" bash tools/release_host.sh)
if [ "$rc" = 1 ] && ! has 'build s3-cyd' && ! has publish; then ok "rc 1, the S3 build never ran"; else bad "rc $rc"; fi
printf 'false\nexport X=1\n' > "$W/mid-export.sh"
rc=$(run env ESP_EXPORT="$W/mid-export.sh" bash tools/release_host.sh)
if [ "$rc" = 2 ] && ! has build; then ok "a failing line before the probe: refused, nothing built"; else bad "rc $rc"; fi

echo "13. re-checked right before the publish"
( cd "$W/other" && git pull -q --ff-only origin main )
before="$(git -C "$W/origin.git" rev-parse main)"
rc=$(run env FAKE_ON_S3="cd $W/other && echo z >> g && git commit -qam on && git push -q origin HEAD:main" bash tools/release_host.sh)
if [ "$rc" = 0 ] && has publish && [ "$(git -C "$W/origin.git" rev-parse main)" != "$before" ]; then ok "main moved on during the build, the built commit is still on it: published"; else bad "rc $rc"; fi
( cd "$R" && git pull -q --ff-only origin main )
rc=$(run env FAKE_ON_S3="cd $W/other && git checkout -q --orphan rewrite && git commit -qm rewrite && git push -q -f origin HEAD:main" bash tools/release_host.sh)
if [ "$rc" = 2 ] && ! has publish && grep -q 'no longer on' "$W/out"; then ok "main force-pushed away from the built commit: refused"; else bad "rc $rc"; fi
( cd "$W/other" && git checkout -q main && git push -q -f origin main ) && ( cd "$R" && git fetch -q && git reset -q --hard origin/main )
rc=$(run env FAKE_ON_S3="echo changed >> $R/tools/build_hand.sh" bash tools/release_host.sh)
if [ "$rc" = 2 ] && ! has publish && grep -q 'changed during the build' "$W/out"; then ok "a tracked change during the build: refused"; else bad "rc $rc"; fi
( cd "$R" && git checkout -q -- tools/build_hand.sh )

echo "15. the unit's own command (tools/host/smol-nightly.service ExecStart, heavy-run faked)"
printf '#!/usr/bin/env bash\nwhile [ "$1" != -- ]; do shift; done; shift; echo "heavy-run cwd=$PWD" >> "$FAKE_LOG"; exec "$@"\n' > "$W/bin/heavy-run"; chmod +x "$W/bin/heavy-run"
# Real binds, at the fixture's own canonical path C: a commit on main says so, as the unit checks main out.
C="$(cd "$W" && pwd -P)/canon"; lockf="$R/.git/smol-publish.lock"
( cd "$W/other" && git pull -q --ff-only origin main && mkdir -p tools/host && cp "$ROOT/tools/host/at_canonical.sh" tools/host/ \
  && sed -i "s|^CANON_ROOT=.*|CANON_ROOT=\"$C\"|" tools/release_host.sh && git add tools && git commit -qm canon && git push -q origin HEAD:main ) || bad "fixture 15"
# each build records where it runs, whether that is a mount in ITS namespace, and its uid
export FAKE_ON_S3='echo "at $(pwd -P) $(mountpoint -q . && echo mounted || echo plain) uid $(id -u)" >> "$FAKE_LOG"; eval "${FAKE_THEN:-}"'
cmd="$(sed -n 's/^ExecStart=//p' "$unit_file")"
cmd="${cmd//\$\$/\$}"; cmd="${cmd//%h\/Projects\/dreamteam\/scripts\/heavy-run.sh/$W/bin/heavy-run}"
printf '%s\n' "$cmd" > "$W/unit.sh"
unit() { : > "$W/log"; ( cd "$R" && eval "$cmd" ) > "$W/out" 2>&1; echo $?; }
push_main() { ( cd "$W/other" && git pull -q --ff-only origin main && echo "$1" >> g && git commit -qam "$1" && git push -q origin HEAD:main ); }
nomount() { ! grep -qsF " $C " /proc/[0-9]*/mountinfo; }   # in no process's namespace, so not in this one either
sudo -n true 2>/dev/null || { : > "$W/out"; bad "no passwordless sudo here: the mount tests cannot run on this host"; }
rc=$(unit)
if [ "$rc" = 0 ] && has publish && [ "$(git -C "$R" rev-parse HEAD)" = "$(git -C "$W/origin.git" rev-parse main)" ]; then ok "fetch, checkout, build, publish under the handed-down lock"; else bad "rc $rc"; fi
if has "^at $C mounted uid $(id -u)$"; then ok "built at the canonical path, on a real bind mount, as this user"; else bad "log: $(grep '^at' "$W/log")"; fi
if nomount; then ok "no mount is left after the run"; else bad "a mount at $C is left"; fi
push_main fail
rc=$( : > "$W/log"; ( cd "$R" && export FAKE_FAIL=s3-cyd && eval "$cmd" ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 1 ] && has 'build s3-cyd' && ! has publish && nomount; then ok "a failed build: rc 1, no mount left"; else bad "rc $rc"; fi

echo "15b. someone else's mount at the canonical path survives a good run, a failed one and a lock refusal"
mkdir -p "$W/foreign" "$C"; echo theirs > "$W/foreign/marker"; sudo -n mount --bind "$W/foreign" "$C"
theirs() { mountpoint -q "$C" && [ "$(cat "$C/marker" 2>/dev/null)" = theirs ] && [ "$(ls -A "$W/foreign")" = marker ]; }
if theirs; then ok "(the other mount is there)"; else bad "fixture: no foreign mount"; fi
rc=$(unit)
if [ "$rc" = 0 ] && has publish && has "^at $C mounted" && theirs; then ok "a good run builds its own tree and leaves their mount"; else bad "rc $rc"; fi
rc=$( : > "$W/log"; ( cd "$R" && export FAKE_FAIL=s3-cyd && eval "$cmd" ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 1 ] && has 'build s3-cyd' && theirs; then ok "a failed run leaves their mount"; else bad "rc $rc"; fi
rc=$( : > "$W/log"; ( exec 9>>"$lockf"; flock 9; cd "$R" && eval "$cmd" ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 75 ] && ! has build && theirs; then ok "the lock held: 75, no checkout, their mount stays"; else bad "rc $rc"; fi
sudo -n umount "$C"

echo "15c. two clones at once, each in its own namespace; a hard kill leaves no mount and no lock"
git clone -q "$W/origin.git" "$W/two" 2>/dev/null; : > "$W/log"
printf '/ONE\n' >> "$R/.git/info/exclude"; echo first > "$R/ONE"   # only the first clone has this (ignored) file
( cd "$R" && export FAKE_THEN="touch $W/building; while [ ! -e $W/go ]; do sleep 0.1; done; cat ONE" && exec setsid bash "$W/unit.sh" ) > "$W/out1" 2>&1 & one=$!
for _ in $(seq 100); do [ -e "$W/building" ] && break; sleep 0.1; done
rc=$( ( cd "$W/two" && export FAKE_THEN='[ ! -e ONE ] && echo "two sees its own tree" >> "$FAKE_LOG"' && bash "$W/unit.sh" ) > "$W/out" 2>&1; echo $? )
if [ -e "$W/building" ] && [ "$rc" = 0 ] && has 'two sees its own tree'; then ok "a second clone builds its own tree while the first is mid-build"; else bad "rc $rc"; fi
touch "$W/go"; wait "$one"; rc=$?
if [ "$rc" = 0 ] && grep -qx first "$W/out1" && nomount; then ok "the first still saw its own tree and finished"; else cp "$W/out1" "$W/out"; bad "rc $rc"; fi
: > "$W/log"
( cd "$R" && export FAKE_THEN="touch $W/building2; sleep 300" && exec setsid bash "$W/unit.sh" ) > "$W/out" 2>&1 & one=$!
for _ in $(seq 100); do [ -e "$W/building2" ] && break; sleep 0.1; done
held=free; flock -n "$lockf" true || held=held
inns=plain; nomount || inns=mounted
kill -KILL -- "-$one" 2>/dev/null; wait "$one" 2>/dev/null
for _ in $(seq 50); do nomount && flock -n "$lockf" true && break; sleep 0.1; done
if [ -e "$W/building2" ] && [ "$held $inns" = "held mounted" ] && ! has publish && nomount && flock -n "$lockf" true; then
  ok "killed mid-build (SIGKILL): mounted and locked before, neither after"; else bad "before: $held $inns"; fi
rc=$(unit)
if [ "$rc" = 0 ] && has publish; then ok "the next run needs no cleanup"; else bad "rc $rc"; fi

echo "15d. at_canonical.sh refuses when it cannot bind, and never hands over a lock it was not given"
git clone -q "$W/origin.git" "$W/three" 2>/dev/null; echo x > "$W/afile"
ac() { : > "$W/log"; ( cd "$W/three" && "$@" ) > "$W/out" 2>&1; echo $?; }
sed -i "s|^CANON_ROOT=.*|CANON_ROOT=\"$W/afile/x\"|" "$W/three/tools/release_host.sh"
rc=$(ac bash tools/host/at_canonical.sh bash -c 'echo ran >> "$FAKE_LOG"')
if [ "$rc" = 2 ] && ! has ran; then ok "a canonical path that cannot be made: rc 2, the command never ran"; else bad "rc $rc"; fi
sed -i "s|^CANON_ROOT=.*|CANON_ROOT=\"relative/x\"|" "$W/three/tools/release_host.sh"
rc=$(ac bash tools/host/at_canonical.sh bash -c 'echo ran >> "$FAKE_LOG"')
if [ "$rc" = 2 ] && ! has ran; then ok "an unusable CANON_ROOT: rc 2"; else bad "rc $rc"; fi
( cd "$W/three" && git checkout -q -- tools )
rc=$(ac bash tools/host/at_canonical.sh)
if [ "$rc" = 2 ]; then ok "no command: rc 2"; else bad "rc $rc"; fi
rc=$(ac env SMOL_PUBLISH_LOCK_FD=7 bash tools/host/at_canonical.sh bash -c 'echo ran >> "$FAKE_LOG"')
if [ "$rc" = 2 ] && ! has ran; then ok "a lock descriptor that is not open: rc 2"; else bad "rc $rc"; fi
rc=$(ac bash tools/host/at_canonical.sh bash -c 'echo "ran fd=${SMOL_PUBLISH_LOCK_FD:-none}" >> "$FAKE_LOG"; exit 7')
if [ "$rc" = 7 ] && has 'ran fd=none'; then ok "the command's exit code comes through; no lock invented"; else bad "rc $rc"; fi
# sudo-rs (Ubuntu 26.04's default) ignores -E with a warning and runs on: this sudo does the same, on any host.
# The command's mark is a literal path, since FAKE_LOG would be lost with the rest of the environment.
mkdir -p "$W/sudors"; printf '#!/usr/bin/env bash\n[ "$1 $2" = "-n -E" ] && { shift 2; set -- -n "$@"; echo "sudo: -E is ignored" >&2; }\nexec %s "$@"\n' "$(command -v sudo)" > "$W/sudors/sudo"; chmod +x "$W/sudors/sudo"
rc=$(ac env PATH="$W/sudors:$PATH" bash tools/host/at_canonical.sh bash -c "touch '$W/ran-without-env'")
if [ "$rc" = 2 ] && [ ! -e "$W/ran-without-env" ] && grep -q "environment did not come through sudo" "$W/out"; then
  ok "a sudo that drops the caller's environment: rc 2 and why, the command never ran"; else bad "rc $rc"; fi
rc=$(ac env MARK="a b" bash tools/host/at_canonical.sh bash -c 'echo "ran $MARK ${SMOL_CANON_ENV:-clean}" >> "$FAKE_LOG"')
if [ "$rc" = 0 ] && has '^ran a b clean$'; then ok "the caller's environment reaches the command, the marker does not"; else bad "rc $rc"; fi
unset FAKE_ON_S3

echo "15e. the unit's checkout"
echo keep > "$R/tmp-ignored"; echo '/tmp-ignored' >> "$R/.git/info/exclude"
( cd "$W/other" && echo tracked > tmp-ignored && git add tmp-ignored && git commit -qm collide && git push -q origin HEAD:main )
rc=$(unit)
if [ "$rc" != 0 ] && ! has build && [ "$(cat "$R/tmp-ignored")" = keep ]; then ok "an ignored file main now tracks is not overwritten (rc $rc)"; else bad "rc $rc, file $(cat "$R/tmp-ignored")"; fi
rm -f "$R/tmp-ignored"
echo dirty >> "$R/tools/build_hand.sh"; rc=$(unit)
if [ "$rc" = 1 ] && ! has build && grep -q 'not clean' "$W/out"; then ok "a dirty clone: no checkout"; else bad "rc $rc"; fi
( cd "$R" && git checkout -q -- tools/build_hand.sh )

echo "16. usage"
rc=$(rh --publish-anyway)
if [ "$rc" = 2 ] && ! has build; then ok "unknown argument refused"; else bad "rc $rc"; fi

echo "test_release_host: $pass passed, $fail failed"
[ "$fail" = 0 ]
