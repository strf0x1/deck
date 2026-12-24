#!/bin/sh
# Installed in the guest image as `deck-unmount`: end what the agent left
# running, then unmount the journal and make the root read-only. It succeeds
# only when both happened, because Deck records a clean stop from that.
#
# Usage: deck-unmount [journal-mount] [root-mount]    (arguments are for tests)
#
# An agent may leave processes behind on purpose: Construct starts a detached
# `construct learn` as its session closes, and a project's own server may
# still run. Either keeps a disk busy. They get a second to finish after
# SIGTERM, then SIGKILL; the whole wait stays far below the ten seconds the
# VMM allows for a stop.
set -u
journal=${1:-/root/.construct}
root=${2:-/}

# This process and its ancestors: a test entry waits for the real one.
spare=" 1 "
p=$$
while [ "${p:-0}" -gt 1 ]; do
  spare="$spare$p "
  up=
  while read -r key value _; do
    [ "$key" = PPid: ] && { up=$value; break; }
  done < "/proc/$p/status"
  p=$up
done

# The glob starts no process, so nothing here signals a helper of its own.
leftovers() {
  for dir in /proc/[0-9]*; do
    pid=${dir#/proc/}
    case $spare in *" $pid "*) continue ;; esac
    kill "-$1" "$pid" 2>/dev/null
  done
}

unmounted=
settled() {
  if [ -z "$unmounted" ]; then
    umount "$journal" 2>/dev/null || return 1
    unmounted=1
  fi
  mount -o remount,ro "$root" 2>/dev/null
}

leftovers TERM
sync
i=0
while [ "$i" -lt 30 ]; do
  settled && exit 0
  [ "$i" -ge 10 ] && leftovers KILL
  sleep 0.1
  i=$((i+1))
done
echo "deck-guest: the disks are still in use" >&2
exit 1
