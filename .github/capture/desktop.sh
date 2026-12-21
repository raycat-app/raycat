#!/usr/bin/env bash
# Запускает портативное приложение INCY Desktop под Xvfb, открывает ссылку
# «добавить подписку» на capture_server.py и сохраняет часы и журнал рядом с
# пойманными запросами.
#   APP=app/incy/bin/incy OUT=captures bash desktop.sh
set -u
app=${APP:?не задан путь к приложению}
out=${OUT:-captures}
link=${LINK:-incy://add/http://127.0.0.1:18080/sub/capture-desktop}
display=${DISPLAY_NUMBER:-:99}
mkdir -p "$out"
date -u | tee "$out/clock.txt"
{ uname -sr; uname -m; } >"$out/device.txt" 2>/dev/null || true

cleanup() {
  if [ -n "${app_pid:-}" ]; then kill "$app_pid" 2>/dev/null || true; fi
  if [ -n "${xvfb_pid:-}" ]; then kill "$xvfb_pid" 2>/dev/null || true; fi
  wait 2>/dev/null || true
}
trap cleanup EXIT

Xvfb "$display" -screen 0 1280x800x24 -nolisten tcp >"$out/xvfb.log" 2>&1 &
xvfb_pid=$!
for _ in $(seq 1 50); do
  [ -S "/tmp/.X11-unix/X${display#:}" ] && break
  sleep 0.2
done

# Чистый профиль: иначе прошлая установка или висящий сокет single-instance
# перехватят ссылку.
rm -rf "$HOME/.config/incy" "$HOME/.local/share/incy" "$HOME/.cache/incy"
DISPLAY="$display" "$app" "$link" >"$out/app.log" 2>&1 &
app_pid=$!
captured() { ls "$out"/*.http >/dev/null 2>&1; }
deadline=$((SECONDS + 25))
while [ "$SECONDS" -lt "$deadline" ]; do
  captured && break
  kill -0 "$app_pid" 2>/dev/null || break
  sleep 0.5
done
if captured; then sleep 3; fi
ls -la "$out"
