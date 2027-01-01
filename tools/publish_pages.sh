#!/usr/bin/env bash
# publish_pages.sh — pages.yml's work from a lane host, off GitHub Actions (JP 2026-12-15; Flow 0d3d5064): publish
# site/ as main has it to the gh-pages branch, which GitHub Pages serves (source: branch gh-pages, path /).
#
# WHAT IS PUBLISHED. Exactly what pages.yml uploaded: the site/ directory of the commit, plus site/version.json
# stamped from that commit by tools/stamp_site_version.py (gitignored; it exists only inside a publish), plus an
# empty .nojekyll. The published tree is made from the commit's own site/ blobs in a private index, never from files
# on disk: an untracked or ignored file (site/server.py's local saves, a stray build) can never ride along, and no
# .gitattributes rule, line-ending setting or filter of this host can change a byte. .nojekyll matters twice: without it Pages
# runs Jekyll, which drops _-prefixed paths, and since the legacy worker's sunset a branch site needs GitHub
# Actions for the Jekyll build; with it the files deploy as they are.
#
# MAIN ONLY. It refuses unless HEAD is exactly the main that PAGES_REMOTE (origin) has when it starts (fetched
# here) and no tracked file differs from HEAD, and again before the push unless that commit is still on main (main
# moving on during the run is fine, so a site change reverted in those seconds is live until the next run). The commit
# is built with git plumbing and a private index, so the checkout never changes; its parent is the remote's gh-pages as it is now (a root commit when there is none), and its
# message names the source commit, the site/ tree and a publish key over every input of the published files
# (site/, the stamp script, names.rs, this script, the repository slug), which is what --if-changed compares. One run per clone
# (a lock in the git dir); after the push the remote is read back.
#
# Usage: tools/publish_pages.sh [--if-changed]
#   --if-changed: exit 0 without publishing when gh-pages already holds this site/ tree (for a timer).
# Env: PAGES_REMOTE (origin), GH_REPO_SLUG (jphein/smol, written into version.json), TMPDIR.
# Exit: 0 published or unchanged · 1 the push failed · 2 refused (ref, tree, usage, export).
set -euo pipefail
unset "${!GIT_@}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
REMOTE="${PAGES_REMOTE:-origin}"
SLUG="${GH_REPO_SLUG:-jphein/smol}"
refuse() { echo "publish_pages: REFUSING: $* (gh-pages untouched)" >&2; exit 2; }
if_changed=""
case "$#:${1:-}" in
  0:) ;;
  1:--if-changed) if_changed=1 ;;
  *) refuse "usage: tools/publish_pages.sh [--if-changed]" ;;
esac

# ── one run per clone ──────────────────────────────────────────────────────────────────────────────
# The host units take this lock BEFORE their fetch and checkout and hand the locked descriptor down
# (SMOL_PUBLISH_LOCK_FD; tools/host/*.service), so no checkout can move this tree under a run. A handed-down
# descriptor must be this lock file, and flock on that same open file succeeds only for its holder: another
# holder makes it fail. A run by hand takes the lock here; a second run refuses.
lock="$(git rev-parse --absolute-git-dir)/smol-publish.lock" || refuse "cannot find the git dir"
if [ -n "${SMOL_PUBLISH_LOCK_FD:-}" ]; then
  [[ $SMOL_PUBLISH_LOCK_FD =~ ^[3-8]$ ]] || refuse "SMOL_PUBLISH_LOCK_FD must be a descriptor from 3 to 8"
  [ -e "$lock" ] && [ "$(stat -L -c %d:%i "/proc/self/fd/$SMOL_PUBLISH_LOCK_FD" 2>/dev/null)" = "$(stat -c %d:%i "$lock")" ] \
    || refuse "descriptor $SMOL_PUBLISH_LOCK_FD is not $lock"
  flock -n "$SMOL_PUBLISH_LOCK_FD" || refuse "another publish run holds $lock"
else
  exec 8>>"$lock"
  flock -n 8 || refuse "another publish run holds $lock"
fi

head="$(git rev-parse --verify -q HEAD)" || refuse "cannot read HEAD"
git diff --quiet HEAD -- || refuse "tracked files differ from HEAD (or git diff failed)"
git fetch -q "$REMOTE" refs/heads/main || refuse "cannot fetch $REMOTE main"
main="$(git rev-parse --verify -q FETCH_HEAD)" || refuse "no FETCH_HEAD after the fetch"
[ "$head" = "$main" ] || refuse "HEAD is ${head:0:12}, $REMOTE main is ${main:0:12}: Pages publishes only from main"
site_tree="$(git rev-parse --verify -q "$head:site")" || refuse "HEAD has no site/ directory"
# The publish key: everything the published files are made from. site/ itself, the stamp script and the
# corpus it reads, and this publisher. pages.yml likewise republished only on a site/ change (its path
# filter), so a main commit that touches none of these leaves the site, and its version.json, as they are.
key_in=""
for p in site tools/stamp_site_version.py rust/clock/src/net/names.rs tools/publish_pages.sh; do
  o="$(git rev-parse --verify -q "$head:$p")" || refuse "HEAD has no $p"
  key_in+="$p $o"$'\n'
done
key_in+="slug $SLUG"$'\n'
key="$(printf '%s' "$key_in" | sha256sum | cut -c1-64)"

# The parent is the remote's gh-pages as it is now, never a stale local ref. ls-remote matches the tail of each
# ref, so only the exact refs/heads/gh-pages counts.
remote="$(git ls-remote "$REMOTE" refs/heads/gh-pages)" || refuse "cannot read $REMOTE's gh-pages"
parent="$(awk '$2 == "refs/heads/gh-pages" { print $1 }' <<<"$remote")"
if [ -n "$parent" ]; then
  git fetch -q "$REMOTE" refs/heads/gh-pages || refuse "cannot fetch gh-pages"
  fetched="$(git rev-parse --verify -q FETCH_HEAD)" || refuse "no FETCH_HEAD for gh-pages"
  [ "$fetched" = "$parent" ] || refuse "gh-pages moved during the fetch; run it again"
  if [ -n "$if_changed" ] && git log -1 --format=%B "$parent" | grep -qx "publish-key: $key"; then
    echo "publish_pages: unchanged: gh-pages ${parent:0:7} already holds publish key ${key:0:12}"
    exit 0
  fi
fi

work="$(mktemp -d "${TMPDIR:-/var/tmp}/publish-pages.XXXXXX")"
trap 'rm -rf "$work"' EXIT
# Only regular files are published: a symlink or a submodule in site/ has no meaning on Pages.
odd="$(git ls-tree -r "$head" -- site/ | awk '$1 != "100644" && $1 != "100755"')" || refuse "cannot list site/ of ${head:0:12}"
[ -z "$odd" ] || refuse "site/ holds something that is not a regular file ($(cut -f2- <<<"$odd" | tr '\n' ' ')); not published"
if git cat-file -e "$head:site/.nojekyll" 2>/dev/null; then refuse "site/.nojekyll is tracked; it is the publisher's to write"; fi
# The stamp script runs on its own two inputs, as committed, and writes site/version.json beside them.
mkdir -p "$work/tree/site" "$work/tree/tools" "$work/tree/rust/clock/src/net"
for p in tools/stamp_site_version.py rust/clock/src/net/names.rs; do
  git cat-file blob "$head:$p" > "$work/tree/$p" || refuse "cannot read $p of ${head:0:12}"
done
# The stamp reads its commit from GITHUB_SHA/GITHUB_REF_NAME when set (the archive has no .git); dirty is false.
GITHUB_SHA="$head" GITHUB_REF_NAME=main GITHUB_REPOSITORY="$SLUG" python3 -I "$work/tree/tools/stamp_site_version.py" \
  || refuse "stamp_site_version.py failed"
python3 -I -c 'import json, sys
v = json.load(open(sys.argv[1], encoding="utf-8"))
sys.exit(0 if v.get("hash") == sys.argv[2][:7] and v.get("branch") == "main" else 1)' "$work/tree/site/version.json" "$head" \
  || refuse "site/version.json does not name ${head:0:7} on main"

version_blob="$(git hash-object -w --no-filters "$work/tree/site/version.json")"
empty_blob="$(git hash-object -w --stdin </dev/null)"
export GIT_INDEX_FILE="$work/index"
git read-tree "$site_tree"
git update-index --add --cacheinfo "100644,$version_blob,version.json" --cacheinfo "100644,$empty_blob,.nojekyll"
tree="$(git write-tree)"
unset GIT_INDEX_FILE
commit="$(git commit-tree "$tree" ${parent:+-p "$parent"} -m "pages: site/ from ${head:0:12}" -m "source: $head
site-tree: $site_tree
publish-key: $key")" || refuse "git commit-tree failed (a committer identity in this clone's git config?)"
# Right before the write: the published commit is still on origin's main (main moving on is fine, the next run
# publishes it; main rewritten away from it is not).
git fetch -q "$REMOTE" refs/heads/main || refuse "cannot re-fetch $REMOTE main before the push"
now="$(git rev-parse --verify -q FETCH_HEAD)" || refuse "no FETCH_HEAD before the push"
git merge-base --is-ancestor "$head" "$now" || refuse "${head:0:12} is no longer on $REMOTE main (${now:0:12})"
# Non-force: a gh-pages that moved since the read above rejects the push. A failed push may still have
# landed (a lost acknowledgement), so the remote is read back either way.
pushed=0; git push -q "$REMOTE" "$commit:refs/heads/gh-pages" && pushed=1
back="$(git ls-remote "$REMOTE" refs/heads/gh-pages | awk '$2 == "refs/heads/gh-pages" { print $1 }')" || back=""
if [ "$back" != "$commit" ]; then
  echo "publish_pages: gh-pages on $REMOTE reads '${back:-unreadable}', not ${commit:0:7} (push rc ok=$pushed); not published" >&2
  exit 1
fi
[ "$pushed" = 1 ] || echo "publish_pages: the push reported failure but $REMOTE's gh-pages reads ${commit:0:7}" >&2
echo "publish_pages: gh-pages is now ${commit:0:7}, site/ of ${head:0:12} (tree ${site_tree:0:12})"
