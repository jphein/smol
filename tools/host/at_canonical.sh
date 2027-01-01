#!/usr/bin/env bash
# at_canonical.sh — run one command with this clone bind-mounted at the canonical build path (CANON_ROOT in
# tools/release_host.sh, the one place it is written), in a mount namespace that belongs to this run alone.
#
# WHY A NAMESPACE. A mount made in the host's namespace is shared: a run can find another's, unmount another's, or
# leave its own behind when it is killed or the unmount is busy. Here the mount exists only for the command and its
# children (unshare --mount, private propagation). The kernel drops it with the last of them, however they end, so
# there is no unmount to run, to fail or to aim at the wrong mount; two clones can build at the same time; and a
# mount someone else has at that path is neither used nor touched.
#
# Root is used for the namespace and the bind only (sudo -n; unprivileged namespaces are off on Ubuntu hosts); the
# command runs as the caller, with the caller's environment, which needs a sudo that honours -E. sudo-rs (the default
# on Ubuntu 26.04) ignores -E and runs on, so RELEASE_REMOTE, GH_REPO, ESP_EXPORT and TMPDIR would fall back to their
# defaults unseen: a marker variable goes along, and without it the command is refused. The dynamic loader's own
# variables (LD_*) never pass a setuid program. The empty directory CANON_ROOT is created on the host
# if it is missing, and stays: it is only the mount point.
#
# THE LOCK. sudo closes every descriptor above 2, so a publish lock handed down in SMOL_PUBLISH_LOCK_FD travels as
# stdin and is descriptor 8 again inside: the same open file, so release_host.sh can still check that it holds it.
# The command's own stdin is /dev/null either way.
#
# Usage: tools/host/at_canonical.sh CMD [ARG...]      CMD starts in CANON_ROOT
#   by hand: tools/host/at_canonical.sh bash tools/release_host.sh --stage-only DIR
# Exit: CMD's own code · 2 refused, CMD not run (usage, CANON_ROOT, lock descriptor, sudo, a lost environment,
#       namespace or bind).
set -euo pipefail
unset "${!GIT_@}"
refuse() { echo "at_canonical: REFUSING: $* (command not run)" >&2; exit 2; }
[ "$#" -gt 0 ] || refuse "usage: tools/host/at_canonical.sh CMD [ARG...]"
tree="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
canon="$(sed -n 's/^CANON_ROOT="\([^"]*\)"$/\1/p' "$tree/tools/release_host.sh")" || refuse "cannot read tools/release_host.sh"
[[ "$canon" =~ ^/[^[:space:]]+$ ]] || refuse "no absolute CANON_ROOT in tools/release_host.sh (read '$canon')"
if [ -n "${SMOL_PUBLISH_LOCK_FD:-}" ]; then
  [[ $SMOL_PUBLISH_LOCK_FD =~ ^[3-8]$ ]] || refuse "SMOL_PUBLISH_LOCK_FD must be a descriptor from 3 to 8"
  [ -e "/proc/self/fd/$SMOL_PUBLISH_LOCK_FD" ] || refuse "descriptor $SMOL_PUBLISH_LOCK_FD is not open"
  exec <&"$SMOL_PUBLISH_LOCK_FD"; locked=1
else
  exec </dev/null; locked=""
fi
sudo -n true 2>/dev/null || refuse "no passwordless sudo"
# sudo keeps the environment (-E) but may set its own PATH, HOME, USER and LOGNAME: those go along as arguments.
export SMOL_CANON_ENV=kept
exec sudo -n -E unshare --mount --propagation private -- /bin/bash -c '
  set -eu
  no() { echo "at_canonical: REFUSING: $* (command not run)" >&2; exit 2; }
  tree="$1" canon="$2" uid="$3" gid="$4" locked="$5" path="$6" home="$7" user="$8"; shift 8
  [ "${SMOL_CANON_ENV:-}" = kept ] || no "the environment did not come through sudo (sudo-rs ignores -E; this needs sudo 1.9): the command would run on defaults"
  unset SMOL_CANON_ENV
  mkdir -p -- "$canon" || no "cannot create $canon"
  mount --bind -- "$tree" "$canon" || no "cannot bind $tree at $canon"
  cd -- "$canon" || no "cannot enter $canon"
  if [ -n "$locked" ]; then exec 8<&0 </dev/null; export SMOL_PUBLISH_LOCK_FD=8; else unset SMOL_PUBLISH_LOCK_FD; fi
  exec setpriv --reuid "$uid" --regid "$gid" --init-groups -- \
    env -u SUDO_COMMAND -u SUDO_USER -u SUDO_UID -u SUDO_GID PATH="$path" HOME="$home" USER="$user" LOGNAME="$user" "$@"
' at_canonical "$tree" "$canon" "$(id -u)" "$(id -g)" "$locked" "$PATH" "$HOME" "$(id -un)" "$@"
