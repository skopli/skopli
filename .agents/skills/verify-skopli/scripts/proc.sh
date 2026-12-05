# Shared process and port helpers for launch.sh, doctor.sh and cleanup.sh.
# Linux uses ss and the native PID; Git Bash on Windows uses netstat and the
# Windows PID recorded in /proc/<msys-pid>/winpid.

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

port_bound() {
  local port=$1
  if is_windows; then
    netstat -ano 2>/dev/null | awk -v port="$port" '
      $1 == "TCP" && $2 ~ ":" port "$" && $4 == "LISTENING" { found = 1 }
      END { exit found ? 0 : 1 }
    '
  else
    ss -ltn | grep -q ":$port "
  fi
}

port_owned_by() {
  local port=$1 pid=$2 owner=$2
  if is_windows; then
    owner=$(windows_pid "$pid") || return 1
    [ -n "$owner" ] || return 1
    netstat -ano 2>/dev/null | awk -v port="$port" -v pid="$owner" '
      $1 == "TCP" && $2 ~ ":" port "$" && $4 == "LISTENING" && $5 == pid { found = 1 }
      END { exit found ? 0 : 1 }
    '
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
