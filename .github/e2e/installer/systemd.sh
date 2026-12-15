#!/usr/bin/env bash
# РАЗРУШИТЕЛЬНЫЙ e2e службы systemd: ставит и удаляет raycat в /usr/local, /usr/libexec,
# /etc и /var/lib, управляет службой и её настройками, проверяет откат, когда новый
# raycat не принимает настройки или служба не поднимается. Запускайте только на
# одноразовом хосте, в контейнере или VM.
#
#   CI=true bash .github/e2e/installer/systemd.sh <выпуск 0.9.0> <выпуск 0.9.1> [порог]
#   RAYCAT_E2E_DESTRUCTIVE=1 bash .github/e2e/installer/systemd.sh <выпуск 0.9.0> <выпуск 0.9.1>
#
# Нужны sudo, nftables и python3. В GitHub Actions переменная CI=true уже задана; вне CI
# разрушительные действия разрешает только RAYCAT_E2E_DESTRUCTIVE=1. Скрипт отказывается
# работать, если raycat уже установлен или служба активна. Настройки и состояние перед
# тестом сохраняются, а после — возвращаются на место.
#
# Выпуски собирает release.sh. Узел, сайт и панель те же, что в e2e прокси:
# адреса на lo нужны, потому что xray не ходит напрямую к зарезервированным диапазонам.
set -euo pipefail

root=$(cd "$(dirname "$0")/../../.." && pwd)
release1=${1:?не указан каталог выпуска 0.9.0}
release2=${2:?не указан каталог выпуска 0.9.1}
max_exposure=${3:-25}

node_ip=11.11.11.10
node_port=18388
site_ip=11.11.11.20
site_port=18080
panel_port=18090
proxy=127.0.0.1:7890
password=e2e-password
installer="$root/deploy/install.sh"
caps_gateway=0000000000001400

fail() {
  echo "ПРОВАЛ: $*" >&2
  exit 1
}

if [ "${RAYCAT_E2E_DESTRUCTIVE:-}" != 1 ] && [ "${CI:-}" != true ]; then
  fail "скрипт разрушительный: запускайте только на одноразовом хосте. Подтвердите RAYCAT_E2E_DESTRUCTIVE=1 (в CI достаточно CI=true)"
fi
command -v systemctl >/dev/null 2>&1 || fail "нужен systemd: команда systemctl не найдена"
if systemctl is-active --quiet raycat 2>/dev/null; then
  fail "служба raycat уже работает: остановите её и удалите прежнюю установку"
fi
if systemctl is-enabled --quiet raycat 2>/dev/null; then
  fail "служба raycat уже включена: удалите прежнюю установку"
fi
for path in /etc/systemd/system/raycat.service /etc/systemd/system/raycat-probe.service \
  /usr/local/bin/raycat /usr/libexec/raycat/xray; do
  if [ -e "$path" ] || [ -L "$path" ]; then
    fail "уже установлен $path: нужен одноразовый хост без raycat"
  fi
done

work=$(mktemp -d)
backup=$work/backup
mkdir -p "$backup"
pids=()
changed=

install_from() {
  local release=$1
  shift
  sudo env "RAYCAT_INSTALL_FROM=$release" sh "$installer" "$@" 2>&1
}

backup_path() {
  local path=$1 name=$2
  if [ -e "$path" ] || [ -L "$path" ]; then
    sudo cp -a "$path" "$backup/$name" || fail "не удалось сохранить $path"
  fi
}

restore_path() {
  local path=$1 name=$2
  if [ -e "$backup/$name" ] || [ -L "$backup/$name" ]; then
    sudo rm -rf "$path"
    sudo cp -a "$backup/$name" "$path"
  elif [ -n "$changed" ]; then
    sudo rm -rf "$path"
  fi
}

restore_paths() {
  restore_path /etc/raycat etc-raycat
  restore_path /var/lib/raycat state
}

cleanup() {
  local status=$?
  set +e
  if [ "$status" -ne 0 ]; then
    echo "::group::journalctl -u raycat"
    sudo journalctl -u raycat --no-pager -n 100
    echo "::endgroup::"
    echo "::group::journalctl -u raycat-probe"
    sudo journalctl -u raycat-probe --no-pager -n 50
    echo "::endgroup::"
  fi
  sudo systemctl stop raycat raycat-probe 2>/dev/null
  sudo rm -f /etc/systemd/system/raycat-probe.service /opt/raycat-probe.sh
  sudo systemctl daemon-reload 2>/dev/null
  if [ -n "$changed" ]; then
    install_from "$release1" --uninstall --purge >/dev/null 2>&1
  fi
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null; done
  wait 2>/dev/null
  restore_paths
  rm -rf "$work"
  exit "$status"
}
trap cleanup EXIT

backup_path /etc/raycat etc-raycat
backup_path /var/lib/raycat state

wait_for() {
  local what=$1
  shift
  local _
  for _ in $(seq 30); do
    if "$@" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  fail "не дождались: $what"
}

main_pid() { systemctl show raycat --property MainPID --value; }
via_http() { curl -fsS --max-time 5 -x "http://$proxy" "http://$site_ip:$site_port/index.html"; }
site_ok() { [ "$(via_http)" = raycat-e2e-ok ]; }
status_is() { sudo raycat status --json | jq -e "$1"; }
xray_pid() { pgrep -f 'xray run -c /var/lib/raycat/xray.json' | head -n 1 || true; }
restarted() {
  local now
  now=$(main_pid)
  [ "$now" != "$1" ] && [ "$now" != 0 ]
}
caps_of() { sed -n 's/^CapEff:[[:space:]]*//p' "/proc/$1/status"; }

installed_files=(
  /usr/local/bin/raycat
  /usr/libexec/raycat/xray
  /etc/systemd/system/raycat.service
  /usr/local/share/bash-completion/completions/raycat
  /usr/local/share/zsh/site-functions/_raycat
  /usr/local/share/fish/vendor_completions.d/raycat.fish
  /usr/local/share/man/man1/raycat.1
  /usr/local/share/doc/raycat/LICENSE
)
installed_hashes() {
  local path
  for path in "${installed_files[@]}"; do
    if sudo test -e "$path"; then
      sudo sha256sum "$path"
    else
      printf 'нет %s\n' "$path"
    fi
  done
}
assert_installed_same() {
  local before=$1
  local after
  after=$(installed_hashes)
  if [ "$before" != "$after" ]; then
    fail "после отката установленные файлы отличаются от прежних:
было:
$before
стало:
$after"
  fi
}

# Переупаковывает x86_64-архив выпуска после правки файлов и обновляет SHA256SUMS.
rebuild_release() {
  local out=$1 version=$2 hook=$3
  local name="raycat-$version-x86_64-linux-musl"
  local stage
  stage=$(mktemp -d "$work/stage.XXXXXX")
  tar -xzf "$out/$name.tar.gz" -C "$stage" || fail "не удалось распаковать $name"
  "$hook" "$stage/$name"
  tar -czf "$out/$name.tar.gz" -C "$stage" "$name" || fail "не удалось упаковать $name"
  (cd "$out" && sha256sum "raycat-$version"-*.tar.gz >SHA256SUMS) ||
    fail "не удалось обновить SHA256SUMS в $out"
  rm -rf "$stage"
}

# Делает файлы неудачного релиза отличимыми от установленных, чтобы откат
# действительно проверялся по контрольным суммам.
differ_release_files() {
  local dir=$1 marker=$2 file
  printf '\0' >>"$dir/xray"
  for file in completions/raycat.bash completions/_raycat completions/raycat.fish \
    man/raycat.1 LICENSE; do
    printf '\n%s\n' "$marker" >>"$dir/$file"
  done
}

mutate_reject_release() {
  differ_release_files "$1" "reject 0.9.2"
}

mutate_unit_release() {
  local dir=$1
  local unit=$dir/systemd/raycat.service
  sed 's|^ExecStart=.*|ExecStart=/nonexistent/raycat|' "$unit" >"$unit.tmp"
  mv "$unit.tmp" "$unit"
  differ_release_files "$dir" "unit 0.9.1"
}

echo "== --dry-run на хосте ничего не меняет"
out=$(RAYCAT_INSTALL_FROM=$release1 sh "$installer" --dry-run 2>&1) || fail "--dry-run: $out"
grep -q 'raycat.service' <<<"$out" || fail "в плане нет юнита: $out"
[ ! -e /etc/systemd/system/raycat.service ] || fail "--dry-run поставил юнит"

echo "== установка: юнит на месте, служба включена, но не запущена"
changed=1
out=$(install_from "$release1") || fail "установка не удалась: $out"
grep -q 'пока не запущена' <<<"$out" || fail "нет подсказки про запуск: $out"
cmp /etc/systemd/system/raycat.service "$root/deploy/raycat.service" || fail "юнит отличается от deploy/raycat.service"
systemctl is-enabled --quiet raycat || fail "служба не включена"
if systemctl is-active --quiet raycat; then fail "служба запущена с примером настроек"; fi

echo "== юнит: verify и security"
sudo systemd-analyze verify /etc/systemd/system/raycat.service || fail "systemd-analyze verify"
sudo systemd-analyze security raycat.service --no-pager --threshold="$max_exposure" ||
  fail "оценка песочницы хуже порога $max_exposure"
for property in MemoryDenyWriteExecute=yes NoNewPrivileges=yes ProtectSystem=strict; do
  [ "$(systemctl show raycat --property "${property%%=*}" --value)" = "${property#*=}" ] ||
    fail "свойство ${property%%=*} не ${property#*=}"
done

echo "== песочница: привилегии шлюза хватает, /etc закрыт, настройки открыты"
cat >"$work/probe.sh" <<'EOF'
#!/bin/sh
set -eu
caps=$(sed -n 's/^CapEff:[[:space:]]*//p' /proc/self/status)
bound=$(sed -n 's/^CapBnd:[[:space:]]*//p' /proc/self/status)
echo "CapEff=$caps CapBnd=$bound"
python3 -c 'import socket; s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.setsockopt(socket.SOL_IP, socket.IP_TRANSPARENT, 1); s.bind(("192.0.2.1", 53))' ||
  { echo "прозрачный UDP-сокет не привязывается к 192.0.2.1:53: нет CAP_NET_BIND_SERVICE"; exit 1; }
[ "$caps" = 0000000000001400 ] || { echo "ожидались только CAP_NET_ADMIN и CAP_NET_BIND_SERVICE"; exit 1; }
[ "$bound" = 0000000000001400 ] || { echo "ограничивающий набор шире CAP_NET_ADMIN и CAP_NET_BIND_SERVICE"; exit 1; }
grep -q '^NoNewPrivs:[[:space:]]*1' /proc/self/status
nft add table inet raycatprobe
nft delete table inet raycatprobe
ip -4 rule add fwmark 0x7a7a lookup 7999 priority 7999
ip -4 rule del fwmark 0x7a7a lookup 7999 priority 7999
ip -4 route add local 0.0.0.0/0 dev lo table 7999
ip -4 route flush table 7999
python3 -c 'import socket; s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_MARK, 0x52430000); s.setsockopt(socket.SOL_IP, socket.IP_TRANSPARENT, 1)'
if touch /etc/raycat-probe 2>/dev/null; then echo "запись в /etc разрешена"; exit 1; fi
if ! touch /etc/raycat/probe-write 2>/dev/null; then echo "запись в /etc/raycat запрещена"; exit 1; fi
rm -f /etc/raycat/probe-write
if [ -n "$(ls -A /home 2>/dev/null)" ]; then echo "/home виден"; exit 1; fi
if cat /proc/sys/net/ipv4/ip_forward 2>/dev/null >/proc/sys/net/ipv4/ip_forward; then echo "sysctl доступен для записи"; exit 1; fi
echo "песочница в порядке"
EOF
sudo install -m 755 "$work/probe.sh" /opt/raycat-probe.sh
# shellcheck disable=SC2016
sed -e 's|^ExecStart=.*|ExecStart=/bin/sh /opt/raycat-probe.sh|' \
  -e 's|^Type=simple|Type=oneshot|' \
  -e '/^Restart/d' -e '/^StartLimit/d' -e '/^Environment/d' \
  -e '/^StateDirectory/d' -e '/^RuntimeDirectory/d' -e '/^\[Install\]/,$d' \
  "$root/deploy/raycat.service" | sudo tee /etc/systemd/system/raycat-probe.service >/dev/null
sudo systemctl daemon-reload
if ! sudo systemctl start raycat-probe.service; then
  sudo journalctl -u raycat-probe --no-pager -n 50 -o cat
  fail "проба песочницы не прошла"
fi
sudo journalctl -u raycat-probe --no-pager -n 20 -o cat
sudo rm -f /etc/systemd/system/raycat-probe.service /opt/raycat-probe.sh
sudo systemctl daemon-reload

echo "== узел, сайт и панель"
"/usr/libexec/raycat/xray" version
sudo ip addr add "$node_ip/32" dev lo
sudo ip addr add "$site_ip/32" dev lo
cat >"$work/node.json" <<EOF
{
  "log": {"loglevel": "info"},
  "inbounds": [{
    "listen": "$node_ip",
    "port": $node_port,
    "protocol": "shadowsocks",
    "settings": {"method": "aes-128-gcm", "password": "$password", "network": "tcp,udp"}
  }],
  "outbounds": [{"protocol": "freedom"}]
}
EOF
/usr/libexec/raycat/xray run -c "$work/node.json" >"$work/node.log" 2>&1 &
pids+=($!)
mkdir "$work/site"
echo raycat-e2e-ok >"$work/site/index.html"
python3 -m http.server "$site_port" --bind "$site_ip" --directory "$work/site" >"$work/site.log" 2>&1 &
pids+=($!)
userinfo=$(printf 'aes-128-gcm:%s' "$password" | base64 -w0 | tr -d '=')
printf 'ss://%s@%s:%s#E2E\n' "$userinfo" "$node_ip" "$node_port" | base64 -w0 >"$work/panel-body"
python3 "$root/.github/e2e/panel.py" --port "$panel_port" --body "$work/panel-body" \
  --requests "$work/panel-requests.log" >"$work/panel.log" 2>&1 &
pids+=($!)
wait_for "сайт" curl -fsS "http://$site_ip:$site_port/index.html"
wait_for "панель" curl -fsS "http://127.0.0.1:$panel_port/sub/probe"

cat >"$work/config.toml" <<EOF
[[subscription]]
name = "e2e"
url = "http://127.0.0.1:$panel_port/sub/e2etoken1234"
allow_http = true
app = "happ"
platform = "windows"

[mode]
type = "proxy"
listen = "$proxy"
EOF
sudo install -m 600 "$work/config.toml" /etc/raycat/config.toml

echo "== боевой запуск: подписка, xray и прокси под песочницей"
sudo systemctl start raycat
wait_for "прокси отвечает" site_ok
wait_for "узел выбран" status_is '.node.id == "e2e/E2E"'
pid=$(main_pid)
[ "$(caps_of "$pid")" = "$caps_gateway" ] || fail "у демона привилегии $(caps_of "$pid")"
xpid=$(xray_pid)
[ -n "$xpid" ] || fail "xray не запущен"
[ "$(caps_of "$xpid")" = "$caps_gateway" ] || fail "у xray привилегии $(caps_of "$xpid")"
[ "$(sudo stat -c %a /run/raycat/raycat.sock)" = 600 ] || fail "права сокета не 0600"
[ "$(sudo stat -c %a /run/raycat/xray-api.sock)" = 600 ] || fail "права сокета API xray не 0600"
[ "$(sudo stat -c %a /var/lib/raycat)" = 700 ] || fail "права каталога состояния не 0700"
sudo raycat check >/dev/null || fail "raycat check под root не прошла"

echo "== настройка из TUI сохраняется в /etc/raycat"
out=$(sudo curl -fsS --max-time 5 --unix-socket /run/raycat/raycat.sock \
  -X PATCH -H 'Content-Type: application/json' \
  --data '{"changes":[{"table":"log","key":"level","value":"debug"}]}' \
  http://localhost/v1/settings) || fail "PATCH /v1/settings не удался: $out"
jq -e '.changed' <<<"$out" >/dev/null || fail "настройка не применилась: $out"
sudo grep -q 'level = "debug"' /etc/raycat/config.toml ||
  fail "настройка не сохранилась в /etc/raycat/config.toml"

echo "== повторный запуск установщика не перезапускает службу"
out=$(install_from "$release1") || fail "повторная установка не удалась: $out"
grep -q 'перезапускать не нужно' <<<"$out" || fail "нет сообщения, что перезапуск не нужен: $out"
[ "$(main_pid)" = "$pid" ] || fail "служба перезапущена без изменений"

echo "== обновление перезапускает службу"
out=$(install_from "$release2") || fail "обновление не удалось: $out"
grep -q 'Служба raycat запущена' <<<"$out" || fail "после обновления нет сообщения о запуске: $out"
updated=$(main_pid)
[ "$updated" != "$pid" ] || fail "служба не перезапущена после обновления"
wait_for "прокси после обновления" site_ok

echo "== после падения служба поднимается сама"
sudo kill -KILL "$updated"
wait_for "новый процесс демона" restarted "$updated"
wait_for "прокси после падения" site_ok

echo "== релиз с настройками, которые он отвергает: откат без перезапуска"
cat >"$work/reject-raycat" <<'EOF'
#!/bin/sh
case ${1:-} in
  config) echo "эти настройки больше не поддерживаются" >&2; exit 1 ;;
  completions | man) exec /usr/local/bin/raycat "$@" ;;
esac
exit 1
EOF
chmod 755 "$work/reject-raycat"
bash "$root/.github/e2e/installer/release.sh" "$work/release-reject" 0.9.2 \
  "$work/reject-raycat" /usr/libexec/raycat/xray >/dev/null
rebuild_release "$work/release-reject" 0.9.2 mutate_reject_release

before_hashes=$(installed_hashes)
before_pid=$(main_pid)
if out=$(install_from "$work/release-reject" 2>&1); then
  fail "релиз, отвергающий настройки, установился как успешный: $out"
fi
grep -q 'не принял настройки' <<<"$out" || fail "нет сообщения об отвергнутых настройках: $out"
if grep -q 'Готово' <<<"$out"; then
  fail "установщик написал «Готово» при ошибке: $out"
fi
assert_installed_same "$before_hashes"
[ "$(main_pid)" = "$before_pid" ] || fail "служба перезапущена, хотя обновление отменено"
site_ok || fail "прокси не работает после отмены обновления"

echo "== релиз с юнитом, который не запускается: откат и прежняя служба"
cp -a "$release2" "$work/release-unit"
rebuild_release "$work/release-unit" 0.9.1 mutate_unit_release

before_hashes=$(installed_hashes)
if out=$(install_from "$work/release-unit" 2>&1); then
  fail "релиз с нерабочим юнитом установился как успешный: $out"
fi
grep -q 'не поднялась после обновления' <<<"$out" ||
  fail "нет сообщения о неудачном запуске: $out"
if grep -q 'Готово' <<<"$out"; then
  fail "установщик написал «Готово» при ошибке: $out"
fi
assert_installed_same "$before_hashes"
cmp /etc/systemd/system/raycat.service "$root/deploy/raycat.service" ||
  fail "после отката юнит не прежний"
systemctl is-active --quiet raycat || fail "служба не поднялась после отката"
wait_for "прокси после отката юнита" site_ok

echo "== остановка снимает xray и каталог сокета"
sudo systemctl stop raycat
if [ -n "$(xray_pid)" ]; then
  fail "xray остался после остановки службы"
fi
[ ! -e /run/raycat ] || fail "каталог /run/raycat остался после остановки"

echo "== удаление при работающей службе"
sudo systemctl start raycat
wait_for "прокси перед удалением" site_ok
out=$(install_from "$release1" --uninstall) || fail "удаление не удалось: $out"
if systemctl is-active --quiet raycat; then fail "служба работает после удаления"; fi
if systemctl is-enabled --quiet raycat 2>/dev/null; then fail "служба включена после удаления"; fi
for path in /etc/systemd/system/raycat.service /usr/local/bin/raycat /usr/libexec/raycat/xray; do
  [ ! -e "$path" ] || fail "после удаления остался $path"
done
sudo test -f /etc/raycat/config.toml || fail "удаление убрало настройки"
sudo test -d /var/lib/raycat || fail "удаление убрало состояние"
out=$(install_from "$release1" --uninstall --purge) || fail "--purge не удался: $out"
[ ! -e /etc/raycat ] || fail "--purge оставил /etc/raycat"
[ ! -e /var/lib/raycat ] || fail "--purge оставил /var/lib/raycat"

echo "Все проверки службы пройдены"
