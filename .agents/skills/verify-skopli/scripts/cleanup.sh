#!/usr/bin/env bash
set -uo pipefail

root=$(git rev-parse --show-toplevel)
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
. "$here/proc.sh"
run="$root/.verify/run"
[ -f "$run/state.sh" ] || { echo "cleanup: nothing to stop"; exit 0; }
# shellcheck source=/dev/null
. "$run/state.sh"

stop_pid() {
  local pid=$1
  stop_process "$pid" || return 1
  for _ in $(seq 1 20); do kill -0 "$pid" 2>/dev/null || break; sleep 0.5; done
  if kill -0 "$pid" 2>/dev/null; then
    if is_windows; then stop_process "$pid" || return 1; else kill -9 "$pid" || return 1; fi
    for _ in $(seq 1 20); do kill -0 "$pid" 2>/dev/null || break; sleep 0.5; done
  fi
  ! kill -0 "$pid" 2>/dev/null
}

left=0
for pid in "$SITE_PID" "$DOCS_PID"; do
  if ! kill -0 "$pid" 2>/dev/null; then
    echo "cleanup: pid $pid already gone"
    continue
  fi
  if ! tr '\0' ' ' <"/proc/$pid/cmdline" | grep -q "astro.* preview --host 127.0.0.1"; then
    echo "cleanup: pid $pid is not an astro preview we started; leaving it alone" >&2
    left=1
    continue
  fi
  if stop_pid "$pid"; then
    echo "cleanup: stopped pid $pid"
  else
    echo "cleanup: failed to stop pid $pid; leaving it and state alone" >&2
    left=1
  fi
done
if [ $left -ne 0 ]; then
  echo "cleanup: kept $run/state.sh because a pid was left running" >&2
  exit 1
fi
rm -rf "$run"
echo "cleanup: done; evidence in $root/.verify/evidence/ was kept"
