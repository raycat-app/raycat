#!/usr/bin/env bash
# Запускает портативное приложение INCY Desktop под Xvfb, открывает ссылку
# «добавить подписку» на capture_server.py и сохраняет часы и журнал рядом с
# пойманными запросами.
#   APP=app/incy/bin/incy OUT=captures bash desktop.sh
set -eu
app=${APP:?не задан путь к приложению}
out=${OUT:-captures}
link=${LINK:-incy://add/http://127.0.0.1:18080/sub/capture-desktop}
display=${DISPLAY_NUMBER:-:99}
mkdir -p "$out"

# Свой каталог профиля на прогон: чужие настройки и висящий сокет single-instance
# не перехватят ссылку, а настоящее ~/.config пользователя не трогается.
app_pid=
xvfb_pid=
stop() {
  pid=${1:-}
  [ -n "$pid" ] || return 0
  if kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null || true
    i=0
    while [ "$i" -lt 20 ] && kill -0 "$pid" 2>/dev/null; do
      sleep 0.1
      i=$((i + 1))
    done
    if kill -0 "$pid" 2>/dev/null; then
      kill -KILL "$pid" 2>/dev/null || true
    fi
  fi
  wait "$pid" 2>/dev/null || true
}
cleanup() {
  stop "$app_pid"
  stop "$xvfb_pid"
  if [ -n "${tmp:-}" ]; then rm -rf "$tmp"; fi
}
tmp=$(mktemp -d "${TMPDIR:-/tmp}/raycat-incy-desktop.XXXXXX")
trap cleanup EXIT
export HOME="$tmp/home"
export XDG_CONFIG_HOME="$tmp/config"
export XDG_DATA_HOME="$tmp/data"
export XDG_CACHE_HOME="$tmp/cache"
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME"

fail() {
  echo "ошибка: $*" >&2
  for log in "$out/xvfb.log" "$out/app.log"; do
    if [ -f "$log" ]; then
      echo "--- $log ---" >&2
      cat "$log" >&2
    fi
  done
  exit 1
}

LC_ALL=C date -u | tee "$out/clock.txt"
{ uname -sr; uname -m; } >"$out/device.txt" 2>/dev/null || true

socket="/tmp/.X11-unix/X${display#:}"
if [ -e "$socket" ]; then
  fail "дисплей $display уже занят: существует $socket"
fi
Xvfb "$display" -screen 0 1280x800x24 -nolisten tcp >"$out/xvfb.log" 2>&1 &
xvfb_pid=$!
ready=0
for _ in $(seq 1 50); do
  if ! kill -0 "$xvfb_pid" 2>/dev/null; then
    fail "Xvfb завершился до готовности (дисплей $display)"
  fi
  if [ -S "$socket" ]; then
    ready=1
    break
  fi
  sleep 0.2
done
[ "$ready" -eq 1 ] || fail "Xvfb не открыл сокет $socket за 10 секунд"

DISPLAY="$display" "$app" "$link" >"$out/app.log" 2>&1 &
app_pid=$!
captured() { compgen -G "$out/*.http" >/dev/null; }
deadline=$((SECONDS + 25))
while [ "$SECONDS" -lt "$deadline" ]; do
  captured && break
  if ! kill -0 "$app_pid" 2>/dev/null; then
    fail "приложение завершилось до захвата запроса"
  fi
  sleep 0.5
done
if ! captured; then
  fail "запрос подписки не пойман за 25 секунд"
fi
sleep 3
ls -la "$out"
