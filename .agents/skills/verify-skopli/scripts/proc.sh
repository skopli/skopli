# Shared process and port helpers for launch.sh, doctor.sh and cleanup.sh.
# Linux uses ss and the native PID; Git Bash on Windows uses PowerShell's
# locale-neutral TCP objects and the Windows PID recorded in /proc/<pid>/winpid.

is_windows() {
  case "$(uname -s 2>/dev/null)" in
    MINGW* | MSYS* | CYGWIN*) return 0 ;;
    *) return 1 ;;
  esac
}

windows_pid() {
  local pid=$1
  [ -r "/proc/$pid/winpid" ] && cat "/proc/$pid/winpid"
}

windows_listen_pids() {
  local port=$1
  powershell.exe -NoProfile -Command "Get-NetTCPConnection -LocalPort $port -State Listen -ErrorAction SilentlyContinue | Select-Object -ExpandProperty OwningProcess" 2>/dev/null |
    tr -d '\r' |
    awk 'NF'
}

port_bound() {
  local port=$1
  if is_windows; then
    [ -n "$(windows_listen_pids "$port")" ]
  else
    ss -ltn | grep -q ":$port "
  fi
}

port_owned_by() {
  local port=$1 pid=$2 owner=$2
  if is_windows; then
    owner=$(windows_pid "$pid") || return 1
    [ -n "$owner" ] || return 1
    windows_listen_pids "$port" | awk -v pid="$owner" '$1 == pid { found = 1 } END { exit found ? 0 : 1 }'
  else
    ss -ltnp | grep ":$port " | grep -q "pid=$owner,"
  fi
}

stop_process() {
  local pid=$1 winpid
  if is_windows; then
    winpid=$(windows_pid "$pid") || return 1
    [ -n "$winpid" ] || return 1
    powershell.exe -NoProfile -Command "Stop-Process -Id $winpid"
  else
    kill "$pid"
  fi
}
