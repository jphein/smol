#!/usr/bin/env bash
# test_publish_pages.sh — prove tools/publish_pages.sh (Flow 0d3d5064) publishes exactly site/ of origin's main
# plus a stamped version.json and .nojekyll to gh-pages, never an untracked file, parents on the remote's gh-pages,
# skips an unchanged site/ under --if-changed, and refuses off main or on a dirty tree with gh-pages untouched.
# Real git against a local bare "origin"; the real stamp_site_version.py and names.rs. No network.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
W="$(mktemp -d "${TMPDIR:-/var/tmp}/test-publish-pages.XXXXXX")"; trap 'rm -rf "$W"' EXIT
pass=0; fail=0
ok()  { printf '   PASS %s\n' "$1"; pass=$((pass+1)); }
bad() { printf '   FAIL %s\n' "$1"; fail=$((fail+1)); sed 's/^/        | /' "$W/out" | tail -6; }
unset "${!GIT_@}"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t GIT_CONFIG_NOSYSTEM=1 HOME="$W"
O="$W/origin.git"; R="$W/repo"
git init -q --bare -b main "$O"
git clone -q "$O" "$R" 2>/dev/null
# the publisher clears every GIT_* variable, so the identity lives in the clone's config, as on a host
git -C "$R" config user.name t && git -C "$R" config user.email t@t
mkdir -p "$R/tools" "$R/site/_data" "$R/rust/clock/src/net"
cp "$ROOT/tools/publish_pages.sh" "$ROOT/tools/stamp_site_version.py" "$R/tools/"
cp "$ROOT/rust/clock/src/net/names.rs" "$R/rust/clock/src/net/"
echo '<h1>smol</h1>' > "$R/site/index.html"; echo '{}' > "$R/site/_data/x.json"
printf 'site/version.json\nsite/ignored.txt\n' > "$R/.gitignore"
( cd "$R" && git add -A && git commit -qm base && git push -q origin HEAD:main ) || { echo "fixture failed"; exit 1; }

pp() { ( cd "$R" && bash tools/publish_pages.sh "$@" ) > "$W/out" 2>&1; echo $?; }
ghp() { git -C "$O" rev-parse -q --verify refs/heads/gh-pages || echo none; }
files() { git -C "$O" ls-tree -r --name-only gh-pages | tr '\n' ' '; }

echo "1. first publish: site/ + version.json + .nojekyll, nothing untracked or ignored, a root commit"
echo leak > "$R/site/untracked.html"; echo leak > "$R/site/ignored.txt"
rc=$(pp); head="$(git -C "$R" rev-parse HEAD)"
v="$(git -C "$O" show gh-pages:version.json 2>/dev/null)"
if [ "$rc" = 0 ] && [ "$(files)" = ".nojekyll _data/x.json index.html version.json " ] \
   && grep -q "\"hash\": \"${head:0:7}\"" <<<"$v" && grep -q '"branch": "main"' <<<"$v" && grep -q '"dirty": false' <<<"$v" \
   && [ -z "$(git -C "$O" log -1 --format=%P gh-pages)" ] \
   && git -C "$O" log -1 --format=%B gh-pages | grep -qx "site-tree: $(git -C "$R" rev-parse HEAD:site)"; then
  ok "rc 0, files $(files)"; else bad "rc $rc files $(files)"; fi
rm -f "$R/site/untracked.html" "$R/site/ignored.txt"
first="$(ghp)"

echo "2. --if-changed with site/ as published: nothing pushed"
rc=$(pp --if-changed)
if [ "$rc" = 0 ] && [ "$(ghp)" = "$first" ] && grep -q '^publish_pages: unchanged' "$W/out"; then ok "unchanged, gh-pages stays ${first:0:7}"; else bad "rc $rc"; fi

echo "3. a change outside site/: still unchanged under --if-changed"
( cd "$R" && echo r > README && git add README && git commit -qm readme && git push -q origin HEAD:main )
rc=$(pp --if-changed)
if [ "$rc" = 0 ] && [ "$(ghp)" = "$first" ]; then ok "unchanged"; else bad "rc $rc"; fi

echo "4. a site/ change: published on top of the remote's gh-pages"
( cd "$R" && echo '<p>new</p>' >> site/index.html && git commit -qam site && git push -q origin HEAD:main )
rc=$(pp --if-changed)
if [ "$rc" = 0 ] && [ "$(ghp)" != "$first" ] && [ "$(git -C "$O" log -1 --format=%P gh-pages)" = "$first" ] \
   && git -C "$O" show gh-pages:index.html | grep -q new; then ok "new commit, parent ${first:0:7}"; else bad "rc $rc"; fi
second="$(ghp)"

echo "5. HEAD is not origin's main: refused, gh-pages untouched"
( cd "$R" && git checkout -q -b feature && echo '<p>branch</p>' >> site/index.html && git commit -qam branch )
rc=$(pp)
if [ "$rc" = 2 ] && [ "$(ghp)" = "$second" ] && grep -q 'publishes only from main' "$W/out"; then ok "rc 2"; else bad "rc $rc"; fi
( cd "$R" && git checkout -q main )

echo "6. a tracked file differs from HEAD: refused"
echo dirty >> "$R/site/index.html"; rc=$(pp)
if [ "$rc" = 2 ] && [ "$(ghp)" = "$second" ]; then ok "rc 2"; else bad "rc $rc"; fi
( cd "$R" && git checkout -q -- site/index.html )

echo "8. a change to a stamp input (the stamp script) republishes under --if-changed; the key is in the message"
( cd "$R" && echo '# touched' >> tools/stamp_site_version.py && git commit -qam stamp && git push -q origin HEAD:main )
rc=$(pp --if-changed)
if [ "$rc" = 0 ] && [ "$(ghp)" != "$second" ] && git -C "$O" log -1 --format=%B gh-pages | grep -q '^publish-key: [0-9a-f]\{64\}$'; then ok "republished"; else bad "rc $rc"; fi
third="$(ghp)"

echo "9. a tracked symlink in site/, or a tracked .nojekyll: refused, no host write, gh-pages untouched"
( cd "$R" && ln -s "$W/victim" site/link && git add site/link && git commit -qm link && git push -q origin HEAD:main )
echo keep > "$W/victim"
rc=$(pp)
if [ "$rc" = 2 ] && [ "$(ghp)" = "$third" ] && [ "$(cat "$W/victim")" = keep ]; then ok "symlink refused"; else bad "rc $rc"; fi
( cd "$R" && git rm -q site/link && ln -s "$W/victim" site/.nojekyll && git add site/.nojekyll && git commit -qm nj && git push -q origin HEAD:main )
rc=$(pp)
if [ "$rc" = 2 ] && [ "$(ghp)" = "$third" ] && [ "$(cat "$W/victim")" = keep ]; then ok ".nojekyll symlink refused, the target untouched"; else bad "rc $rc victim $(cat "$W/victim")"; fi
( cd "$R" && git rm -q site/.nojekyll && echo x > site/.nojekyll && git add site/.nojekyll && git commit -qm nj2 && git push -q origin HEAD:main )
rc=$(pp)
if [ "$rc" = 2 ] && [ "$(ghp)" = "$third" ]; then ok "tracked .nojekyll refused"; else bad "rc $rc"; fi
( cd "$R" && git rm -q site/.nojekyll && git commit -qm clean && git push -q origin HEAD:main )

echo "10. one run per clone; a handed-down descriptor is checked, not trusted"
lockf="$R/.git/smol-publish.lock"; : >> "$lockf"
rc=$( ( exec 9>>"$lockf"; flock 9; cd "$R" && bash tools/publish_pages.sh ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 2 ] && [ "$(ghp)" = "$third" ] && grep -q 'another publish run holds' "$W/out"; then ok "held lock refused"; else bad "rc $rc"; fi
rc=$( ( exec 9>>"$lockf"; flock 9; cd "$R" && exec 7>>"$lockf" && SMOL_PUBLISH_LOCK_FD=7 bash tools/publish_pages.sh ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 2 ] && [ "$(ghp)" = "$third" ]; then ok "the lock file's descriptor while another run holds it: refused"; else bad "rc $rc"; fi
rc=$( ( cd "$R" && exec 8>>"$lockf" && flock 8 && SMOL_PUBLISH_LOCK_FD=8 bash tools/publish_pages.sh ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 0 ] && [ "$(ghp)" != "$third" ]; then ok "the holder's descriptor handed down: it publishes"; else bad "rc $rc"; fi
fourth="$(ghp)"

echo "11. a rejected push: exit 1 and the remote read back"
( cd "$R" && echo '<p>four</p>' >> site/index.html && git commit -qam four && git push -q origin HEAD:main )
printf '#!/bin/sh\nexit 1\n' > "$O/hooks/pre-receive"; chmod +x "$O/hooks/pre-receive"
rc=$(pp)
if [ "$rc" = 1 ] && [ "$(ghp)" = "$fourth" ] && grep -q "reads '$fourth'" "$W/out"; then ok "rc 1, gh-pages read back as it was"; else bad "rc $rc"; fi
rm -f "$O/hooks/pre-receive"

echo "13. published as a checkout writes it: export-ignore and export-subst do not apply"
( cd "$R" && printf 'site/hidden.html export-ignore\nsite/subst.html export-subst\n' > .gitattributes && echo '<p>hidden</p>' > site/hidden.html \
  && echo 'commit $Format:%H$' > site/subst.html && git add .gitattributes site/hidden.html site/subst.html && git commit -qm attrs && git push -q origin HEAD:main )
rc=$(pp)
if [ "$rc" = 0 ] && git -C "$O" show gh-pages:hidden.html | grep -q hidden && git -C "$O" show gh-pages:subst.html | grep -qF 'commit $Format:%H$'; then
  ok "hidden.html present, subst.html verbatim"; else bad "rc $rc files $(files)"; fi

echo "13b. attributes and host filters change nothing: the published files are the committed bytes"
git -C "$R" config filter.shout.smudge "tr a-z A-Z"
( cd "$R" && printf 'site/crlf.html text eol=crlf\nsite/loud.html filter=shout\n' > .gitattributes && printf 'one\ntwo\n' > site/crlf.html && echo quiet > site/loud.html \
  && git add .gitattributes site/crlf.html site/loud.html && git commit -qm attrs2 && git push -q origin HEAD:main )
rc=$(pp)
same=1; for f in crlf.html loud.html index.html; do [ "$(git -C "$O" rev-parse "gh-pages:$f")" = "$(git -C "$R" rev-parse "HEAD:site/$f")" ] || same=0; done
if [ "$rc" = 0 ] && [ "$same" = 1 ]; then ok "eol=crlf and a configured smudge filter: the same blobs as the commit"; else bad "rc $rc same $same"; fi
now="$(ghp)"
( cd "$R" && printf 'site/crlf.html -text\n' > .gitattributes && git commit -qam attrs3 && git push -q origin HEAD:main )
rc=$(pp --if-changed)
if [ "$rc" = 0 ] && [ "$(ghp)" = "$now" ]; then ok "an attribute change alone publishes nothing, rightly: no byte changed"; else bad "rc $rc"; fi
git -C "$R" config --unset filter.shout.smudge

echo "14. the repository slug is a publish input"
now="$(ghp)"
rc=$( ( cd "$R" && GH_REPO_SLUG=other/smol bash tools/publish_pages.sh --if-changed ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 0 ] && [ "$(ghp)" != "$now" ] && git -C "$O" show gh-pages:version.json | grep -q 'github.com/other/smol'; then ok "a new slug republishes"; else bad "rc $rc"; fi

echo "15. main rewritten away from the commit during the run: no push"
mkdir -p "$W/shim"; real_py="$(command -v python3)"
printf '#!/usr/bin/env bash\ncase "$*" in *stamp_site_version.py*) [ -n "${FAKE_ON_STAMP:-}" ] && bash -c "$FAKE_ON_STAMP" ;; esac\nexec %s "$@"\n' "$real_py" > "$W/shim/python3"; chmod +x "$W/shim/python3"
( cd "$R" && echo '<p>five</p>' >> site/index.html && git commit -qam five && git push -q origin HEAD:main )
git clone -q "$O" "$W/o2" 2>/dev/null; git -C "$W/o2" config user.name t; git -C "$W/o2" config user.email t@t
now="$(ghp)"
rc=$( ( cd "$R" && PATH="$W/shim:$PATH" FAKE_ON_STAMP="cd $W/o2 && git checkout -q --orphan rw && git commit -qm rw && git push -q -f origin HEAD:main" bash tools/publish_pages.sh ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 2 ] && [ "$(ghp)" = "$now" ] && grep -q 'no longer on' "$W/out"; then ok "refused before the push"; else bad "rc $rc"; fi
( cd "$R" && git push -q -f origin HEAD:main )

echo "16. the unit's own command (tools/host/smol-pages.service ExecStart)"
cmd="$(sed -n 's/^ExecStart=//p' "$ROOT/tools/host/smol-pages.service")"; cmd="${cmd//\$\$/\$}"
( cd "$W/o2" && git fetch -q origin && git checkout -q -B main origin/main && echo '<p>six</p>' >> site/index.html && git commit -qam six && git push -q origin HEAD:main )
now="$(ghp)"
rc=$( ( cd "$R" && eval "$cmd" ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 0 ] && [ "$(ghp)" != "$now" ] && git -C "$O" show gh-pages:index.html | grep -q six; then ok "fetch, checkout, publish under the handed-down lock"; else bad "rc $rc"; fi
rc=$( ( exec 9>>"$lockf"; flock 9; cd "$R" && eval "$cmd" ) > "$W/out" 2>&1; echo $? )
if [ "$rc" = 75 ]; then ok "the lock held: 75"; else bad "rc $rc"; fi

echo "17. usage"
now="$(ghp)"; rc=$(pp --force)
if [ "$rc" = 2 ] && [ "$(ghp)" = "$now" ]; then ok "unknown argument refused"; else bad "rc $rc"; fi

echo "test_publish_pages: $pass passed, $fail failed"
[ "$fail" = 0 ]
