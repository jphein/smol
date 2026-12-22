#!/usr/bin/env bash
# test_release_host.sh — prove tools/release_host.sh (Flow 0d3d5064) refuses before any build unless it stands on
# origin's main with a clean tree and the pinned toolchains, builds the workflow's three sets in order, runs the
# GUI credential selftest on an archive copy (never the working tree), and publishes only a complete staging,
# through the unchanged publish_nightly.sh. Fakes: release_targets.sh, ci_provision_gui.sh and publish_nightly.sh
# in a throwaway clone of a local bare "origin"; espflash, rustup and rustc on PATH. No network, no release.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SUT="$ROOT/tools/release_host.sh"
W="$(mktemp -d "${TMPDIR:-/var/tmp}/test-release-host.XXXXXX")"; trap 'rm -rf "$W"' EXIT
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
[ "$*" = "target list --installed" ] || exit 9
printf '%s\n' ${FAKE_TARGETS:-x86_64-unknown-linux-gnu riscv32imc-unknown-none-elf riscv32imac-unknown-none-elf}
EOF
cat > "$W/bin/rustc" <<'EOF'
#!/usr/bin/env bash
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
for c in FAKE_ESPFLASH=4.6.0 FAKE_ESP=1.94.0.0 "FAKE_TARGETS=riscv32imc-unknown-none-elf"; do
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
printf '#!/usr/bin/env bash\nwhile [ "$1" != -- ]; do shift; done; shift; exec "$@"\n' > "$W/bin/heavy-run"; chmod +x "$W/bin/heavy-run"
cmd="$(sed -n 's/^ExecStart=//p' "$ROOT/tools/host/smol-nightly.service")"
cmd="${cmd//\$\$/\$}"; cmd="${cmd//%h\/Projects\/dreamteam\/scripts\/heavy-run.sh/$W/bin/heavy-run}"
unit() { : > "$W/log"; ( cd "$R" && eval "$cmd" ) > "$W/out" 2>&1; echo $?; }
( cd "$W/other" && git pull -q --ff-only origin main && echo u >> g && git commit -qam unit && git push -q origin HEAD:main )
rc=$(unit)
if [ "$rc" = 0 ] && has publish && [ "$(git -C "$R" rev-parse HEAD)" = "$(git -C "$W/origin.git" rev-parse main)" ]; then ok "fetch, checkout, build, publish under the handed-down lock"; else bad "rc $rc"; fi
rc=$( : > "$W/log"; ( exec 9>>"$R/.git/smol-publish.lock"; flock 9; cd "$R" && eval "$cmd" ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 75 ] && ! has build; then ok "the lock held: 75, no checkout"; else bad "rc $rc"; fi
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
