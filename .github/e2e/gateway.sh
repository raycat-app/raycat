#!/usr/bin/env bash
# e2e режима шлюза: приложение в сетевом пространстве шлюза ходит на сайт только
# через узел; kill switch, DNS, IPv6, восстановление правил и их снятие.
#
#   docker load < образ   # тег raycat:ci
#   bash .github/e2e/gateway.sh [all|main|guard|hung]
#
# main — всё, кроме возврата сброшенных правил и зависшего xray; guard — только возврат
# правил (демон проверяет правила раз в 30 с, и ожидание идёт в отдельном запуске параллельно
# с остальными проверками); hung — только зависший xray на стенде с check_interval 5 с
# (порог молчания API 30 с, конфиг gateway/hung.toml). all — main и guard вместе.
# Стенд описан в .github/e2e/gateway/compose.yml. Нужен Docker с compose v2.
set -euo pipefail

mode=${1:-all}
case "$mode" in
  all | main | guard | hung) ;;
  *) echo "режим: all, main, guard или hung" >&2; exit 2 ;;
esac

here=$(cd "$(dirname "$0")" && pwd)
compose=(docker compose -f "$here/gateway/compose.yml")
image=${RAYCAT_IMAGE:-raycat:ci}
if [ "$mode" = hung ]; then
  export RAYCAT_E2E_CONFIG=/conf/hung.toml
fi

gateway=raycat-e2e-gateway
app=raycat-e2e-app
sidecar=raycat-e2e-sidecar
holder=raycat-e2e-holder
gw2=raycat-e2e-gw2
gw3=raycat-e2e-gw3
gw4=raycat-e2e-gw4
holder2=raycat-e2e-holder2
site=http://site.e2e.test/
canary=http://11.30.0.50/
nodes_inet=(11.40.0.11 11.40.0.12)
nodes_wan=(11.30.0.11 11.30.0.12)

scratch=
conf=

fail() {
  echo "ПРОВАЛ: $*" >&2
  exit 1
}

cleanup() {
  local status=$?
  set +e
  if [ "$status" -ne 0 ]; then
    docker ps -a --format 'table {{.Names}}\t{{.Status}}' >&2
    for name in "$gateway" "$gw2" "$gw3"; do
      echo "::group::журнал $name"
      docker logs "$name" 2>&1 | tail -80
      echo "::endgroup::"
    done
    echo "::group::таблица и правила шлюза"
    docker exec "$gateway" nft list ruleset 2>&1
    docker exec "$gateway" ip rule 2>&1
    echo "::endgroup::"
  fi
  "${compose[@]}" --profile lifecycle down --volumes --remove-orphans --timeout 3 >/dev/null 2>&1
  docker rm -f raycat-e2e-leak raycat-e2e-unready >/dev/null 2>&1
  rm -rf "$scratch"
  exit "$status"
}
trap cleanup EXIT

scratch=$(mktemp -d)
conf="$scratch/conf"
mkdir -m 755 "$conf"
export RAYCAT_E2E_CONF="$conf"
# Настройки копируются в отдельный каталог и получают владельца root и права 0600:
# контейнеры с cap_drop ALL читают файл по owner-битам, а чужие 0600 им недоступны.
docker run --rm --entrypoint sh \
  --volume "$here/gateway:/src:ro" --volume "$conf:/conf" \
  "$image" -c 'cp /src/*.toml /conf/ && chown 0:0 /conf/*.toml && chmod 600 /conf/*.toml'

app_run() { docker exec "$app" "$@"; }

config_edit() {
  docker run --rm --entrypoint sh --volume "$conf:/conf" "$image" -c '
    umask 077
    tmp=/conf/.config.$$
    sed "$1" /conf/config.toml >"$tmp"
    chmod 600 "$tmp"
    chown 0:0 "$tmp"
    mv "$tmp" /conf/config.toml
  ' sh "$1"
}

gateway_run() { docker exec "$gateway" "$@"; }
fetch() { app_run wget -q -T 5 -O - "$1"; }

# Опрос раз в 0,2 с; второй аргумент — предел в секундах.
wait_for() {
  local what=$1 limit=$2
  shift 2
  local deadline=$((SECONDS + limit))
  while :; do
    if "$@" >/dev/null 2>&1; then
      return 0
    fi
    [ "$SECONDS" -lt "$deadline" ] || break
    sleep 0.2
  done
  fail "не дождались: $what"
}

# Проверки «наружу ничего не уходит» ждут тайм-аутов, поэтому идут одновременно:
# refuse запускает команду в фоне, refused_all требует, чтобы каждая завершилась ошибкой.
refuse_jobs=()
refuse_names=()
refuse() {
  local what=$1
  shift
  "$@" >"$scratch/refuse.${#refuse_jobs[@]}" 2>&1 &
  refuse_jobs+=($!)
  refuse_names+=("$what")
}
refused_all() {
  local i
  for i in "${!refuse_jobs[@]}"; do
    if wait "${refuse_jobs[$i]}"; then
      fail "${refuse_names[$i]}: $(cat "$scratch/refuse.$i")"
    fi
  done
  refuse_jobs=()
  refuse_names=()
}

in_list() {
  local needle=$1
  shift
  local item
  for item in "$@"; do
    [ "$item" = "$needle" ] && return 0
  done
  return 1
}

# Подстановка процесса, а не конвейер: ранний выход grep не должен ронять pipefail.
log_has() { grep -q -- "$2" <(docker logs "$1" 2>&1); }
rule_priority=5100
route_table=7263
rule_present() {
  grep -q "^$rule_priority:.*fwmark 0x52540000 .*lookup 7263" <("$@" ip -4 rule show)
}
# Пересылка закрыта: в forward есть завершающий drop.
forward_present() {
  local out
  out=$(gateway_run nft list chain inet raycat forward 2>/dev/null || true)
  grep -Eq '^[[:space:]]+drop$' <<<"$out"
}
# Неготовность raycat health — ненулевой код; для скрипта важен только текст ответа.
health_says() { local out; out=$(gateway_run raycat health 2>&1 || true); grep -q -- "$1" <<<"$out"; }

# Ответ сайта — адрес, с которого к нему пришли; он должен принадлежать узлу.
expect_via_node() {
  local url=$1
  shift
  local seen
  seen=$(fetch "$url") || fail "$url не отвечает через шлюз"
  in_list "$seen" "$@" || fail "$url ответил адресом $seen, ожидался адрес узла: $*"
  echo "  $url: пришли с адреса узла $seen"
}

echo "== образ и стенд"
docker image inspect "$image" >/dev/null || fail "нет образа $image"
[ "$image" = raycat:ci ] || docker tag "$image" raycat:ci
"${compose[@]}" up --detach --wait --wait-timeout 180 >/dev/null
docker ps --format 'table {{.Names}}\t{{.Status}}'

echo "== приложение ходит через узел"
wait_for "сайт через шлюз" 60 fetch "$site"
expect_via_node "$site" "${nodes_inet[@]}"
expect_via_node "$canary" "${nodes_wan[@]}"
log_has "$gateway" "правила перехвата установлены, kill switch включён" || fail "в журнале нет строки об установке правил"
grep -q blackhole <(gateway_run ip -4 rule show) || fail "нет запасного blackhole-правила"
[ "$(docker logs "$gateway" 2>&1 | grep -c 'xray запущен')" -eq 1 ] || fail "xray запускался не один раз"
gateway_log=$(docker logs "$gateway" 2>&1)
first_event=$(grep -m 1 -e 'правила перехвата установлены' -e 'xray запущен' <<<"$gateway_log")
case "$first_event" in
  *"правила перехвата установлены"*) ;;
  *) fail "xray запущен раньше, чем установлены правила" ;;
esac

if [ "$mode" = hung ]; then
  echo "== зависший xray: процесс заморожен, демон сам видит молчание API и перезапускает его"
  wait_for "raycat health: узел выбран" 30 gateway_run raycat health
  frozen=$(gateway_run pidof xray)
  gateway_run sh -c "kill -STOP $frozen"
  # Демон перезапускает xray после порога молчания; «не готов» виден, пока старый процесс останавливается.
  wait_for "raycat health: зависший xray не готов" 120 health_says 'xray не отвечает'
  log_has "$gateway" "xray не отвечает" || fail "в журнале нет предупреждения о зависшем xray"
  wait_for "xray перезапущен демоном, raycat health снова успешен" 90 gateway_run raycat health
  restarted=$(gateway_run pidof xray)
  [ "$restarted" != "$frozen" ] || fail "xray не перезапустился: тот же процесс $frozen"
  expect_via_node "$site" "${nodes_inet[@]}"
  echo "  зависший xray (pid $frozen) заменён процессом $restarted"
  echo "e2e шлюза (зависший xray): успех"
  exit 0
fi

echo "== обычный bridge-контейнер: правила шлюза его не видят (ограничение)"
# Своё сетевое пространство имён: трафик пересылает ядро хоста, а не шлюз. Это
# ограничение из README; fail-closed для forward проверяется в netfilter.sh.
direct_seen=$(docker exec "$sidecar" wget -q -T 5 -O - "$canary") ||
  fail "bridge-контейнер не смог проверить прямое обращение"
[ "$direct_seen" = 11.30.0.60 ] ||
  fail "$canary ответил адресом $direct_seen, ожидался адрес bridge-контейнера 11.30.0.60"
echo "  $canary: bridge-контейнер пришёл с адреса $direct_seen, мимо VPN"

echo "== жёсткие настройки и готовность: read_only, HEALTHCHECK, raycat health, CLI внутри контейнера"
[ "$(docker inspect -f '{{.HostConfig.ReadonlyRootfs}}' "$gateway")" = true ] || fail "корень шлюза не только для чтения"
if gateway_run sh -c 'touch /probe' 2>/dev/null; then
  fail "в корень шлюза удалось записать файл"
fi
gateway_run test -S /var/lib/raycat/raycat.sock || fail "сокет API не в каталоге состояния"
wait_for "raycat health: узел выбран" 30 gateway_run raycat health
health_line=$(gateway_run raycat health 2>&1) || fail "raycat health в работающем шлюзе: $health_line"
grep -q '^готов: xray работает' <<<"$health_line" || fail "неожиданный вывод raycat health: $health_line"
echo "  $health_line"
[ "$(docker inspect -f '{{.State.Health.Status}}' "$gateway")" = healthy ] || fail "HEALTHCHECK образа не считает шлюз здоровым"
status_json=$(gateway_run raycat status --json) || fail "raycat status внутри контейнера не нашёл демон: $status_json"
grep -q '"mode": "gateway"' <<<"$status_json" || fail "raycat status ответил не режимом шлюза: $status_json"

echo "== DNS приложения отвечает fake-IP (пул 198.18.0.0/15)"
answer=$(app_run nslookup site.e2e.test) || fail "nslookup не ответил"
grep -q 'Address: 198\.1[89]\.' <<<"$answer" || fail "DNS ответил не fake-IP: $answer"
outside=$(app_run nslookup site.e2e.test 1.1.1.1) || fail "nslookup к 1.1.1.1 не ответил"
grep -q 'Address: 198\.1[89]\.' <<<"$outside" || fail "DNS к внешнему серверу ответил не fake-IP: $outside"

echo "== IPv6: адрес и маршрут есть, но наружу и к соседу по сети не выходит"
# Стенд выдаёт IPv6-адреса и маршрут (compose.yml: enable_ipv6). Если Docker в CI
# не поднимет IPv6, проверка падает с явной причиной, а не проходит впустую; в
# этом случае IPv6 остаётся проверенным в .github/e2e/netfilter.sh.
v6=$(app_run sh -c 'ip -6 addr show scope global' |
  sed -n 's/.*inet6 \([^/]*\)\/.*/\1/p' | head -n1)
[ -n "$v6" ] || fail "у приложения нет глобального IPv6-адреса"
grep -q '^default ' < <(app_run sh -c 'ip -6 route show default') ||
  fail "у приложения нет IPv6-маршрута по умолчанию"
table=$(gateway_run nft list table inet raycat)
# IPv6 не перехватывается и с kill switch попадает под завершающий reject цепочки guard.
grep -Eq '^[[:space:]]+reject$' <<<"$table" || fail "в таблице нет завершающего reject"
# Kill switch без локальной сети: пересылка закрыта завершающим drop цепочки forward.
grep -Eq '^[[:space:]]+drop$' <<<"$table" || fail "в таблице нет завершающего drop forward"
# canary в той же сети отвечает по IPv6; если guard пропустит, ответ будет виден.
canary6='http://[2001:db8:11:30::50]/'
panel_seen=$("${compose[@]}" exec -T panel python -c "import urllib.request; print(urllib.request.urlopen('$canary6', timeout=4).read().decode().strip())") ||
  fail "canary не отвечает по IPv6 в обход шлюза"
echo "  canary без шлюза отвечает по IPv6: $panel_seen"
refuse "IPv6 TCP к canary в той же сети прошёл мимо шлюза" app_run wget -q -T 4 -O - "$canary6"
refuse "IPv6 ICMP к canary прошёл мимо шлюза" app_run ping -6 -c 1 -W 2 2001:db8:11:30::50
refused_all
echo "  IPv6-адрес $v6 есть, TCP и ICMP отклоняются"

if [ "$mode" != main ]; then
  echo "== правила возвращаются, если их сбросили"
  gateway_run ip -4 rule del fwmark 0x52540000 lookup 7263 priority "$rule_priority"
  if rule_present docker exec "$gateway"; then
    fail "правило маршрутизации не удалилось"
  fi
  grep -q blackhole <(gateway_run ip -4 rule show) || fail "blackhole-правило пропало вместе с перехватом"
  # Демон проверяет правила раз в 30 с: ожидание вынесено в отдельный запуск.
  wait_for "правило маршрутизации вернулось" 50 rule_present docker exec "$gateway"
  log_has "$gateway" "правила перехвата пропали" || fail "в журнале нет предупреждения о пропаже правил"
  log_has "$gateway" "правила перехвата восстановлены" || fail "в журнале нет строки о восстановлении"
  expect_via_node "$site" "${nodes_inet[@]}"

  echo "== пропавшая forward-цепочка возвращается"
  gateway_run nft delete chain inet raycat forward
  if forward_present; then
    fail "forward-цепочка не удалилась"
  fi
  wait_for "forward-цепочка вернулась" 50 forward_present
  expect_via_node "$site" "${nodes_inet[@]}"

  echo "== удалённая таблица nftables возвращается guard"
  gateway_run nft delete table inet raycat
  if gateway_run nft list table inet raycat >/dev/null 2>&1; then
    fail "таблица nftables не удалилась"
  fi
  wait_for "таблица nftables вернулась" 50 gateway_run nft list table inet raycat
  log_has "$gateway" "правила перехвата восстановлены" || fail "в журнале нет строки о восстановлении таблицы"
  expect_via_node "$site" "${nodes_inet[@]}"
fi
if [ "$mode" = guard ]; then
  echo "e2e шлюза (восстановление правил): успех"
  exit 0
fi

echo "== raycat reload: правка ключа журнала применяется на лету, xray не перезапускается"
config_edit 's/^level = "debug"$/level = "info"/'
reload_out=$(gateway_run raycat reload --json) || fail "raycat reload не отработал: $reload_out"
grep -q '"changed": true' <<<"$reload_out" || fail "raycat reload не заметил правку файла: $reload_out"
grep -q '"xray_restart": false' <<<"$reload_out" || fail "правка журнала перезапустила xray: $reload_out"
grep -q '"restart_required": \[\]' <<<"$reload_out" || fail "правка журнала требует перезапуска: $reload_out"
again_out=$(gateway_run raycat reload --json) || fail "повторный raycat reload не отработал: $again_out"
grep -q '"changed": false' <<<"$again_out" || fail "повторный reload без правок показал изменения: $again_out"
config_edit 's/^level = "info"$/level = "debug"/'
gateway_run raycat reload >/dev/null || fail "не удалось вернуть журнал на debug"
expect_via_node "$site" "${nodes_inet[@]}"
echo "  правка log.level применена без перезапуска"

echo "== kill switch: xray убит, демон заморожен"
docker kill --signal STOP "$gateway" >/dev/null
# shellcheck disable=SC2016
gateway_run sh -c 'kill -9 $(pidof xray)'
sleep 1
refuse "трафик приложения ушёл мимо xray" app_run wget -q -T 4 -O - "$canary"
refuse "трафик по имени прошёл без xray" app_run wget -q -T 4 -O - "$site"
refuse "DNS-запрос вышел наружу без xray" app_run timeout 8 nslookup site.e2e.test 1.1.1.1
refuse "ICMP вышел наружу без xray" app_run ping -c 1 -W 2 11.30.0.50
refused_all
echo "  без xray трафик, DNS и ICMP приложения отклоняются"
started=$SECONDS
if health_out=$(gateway_run raycat health 2>&1); then
  fail "raycat health ответил успехом, хотя демон заморожен, а xray убит: $health_out"
fi
[ $((SECONDS - started)) -le 5 ] || fail "raycat health отвечал дольше 5 с"
grep -q 'не ответил вовремя' <<<"$health_out" || fail "неожиданная причина в raycat health: $health_out"
echo "  raycat health: $health_out"
docker kill --signal CONT "$gateway" >/dev/null
wait_for "xray перезапущен и трафик снова идёт" 60 fetch "$site"
wait_for "raycat health снова успешен" 60 gateway_run raycat health
expect_via_node "$site" "${nodes_inet[@]}"
log_has "$gateway" "xray завершился" || fail "в журнале нет записи о падении xray"

echo "== docker compose restart: приложение снова ходит через шлюз"
"${compose[@]}" restart raycat >/dev/null
"${compose[@]}" up --detach --wait --wait-timeout 120 >/dev/null
wait_for "сайт после перезапуска шлюза" 60 fetch "$site"
expect_via_node "$site" "${nodes_inet[@]}"

echo "== без явного dns: шлюз отказывается стартовать"
# Docker сам решает, писать ли в resolv.conf маркер ExtServers. Для проверки
# детектора подкладываем воспроизводимый файл встроенного DNS без маркера.
cat >"$scratch/leak-resolv.conf" <<'EOF'
nameserver 127.0.0.11
options ndots:0
EOF
set +e
leak_output=$(timeout 30 docker run --rm --name raycat-e2e-leak --network raycat-e2e-wan --ip 11.30.0.4 \
  --cap-add NET_ADMIN --volume "$conf:/conf:ro" --volume "$scratch/leak-resolv.conf:/etc/resolv.conf:ro" \
  --env RAYCAT_CONFIG=/conf/config.toml \
  "$image" daemon 2>&1)
leak_code=$?
set -e
echo "$leak_output"
[ "$leak_code" -ne 0 ] || fail "шлюз с утечкой DNS стартовал"
[ "$leak_code" -ne 124 ] || fail "шлюз с утечкой DNS не отказался стартовать за 30 с"
grep -q "Docker разрешает имена" <<<"$leak_output" || fail "нет сообщения об утечке DNS"
grep -q "правила перехвата установлены" <<<"$leak_output" && fail "правила поставлены несмотря на утечку"

echo "== без привилегии NET_ADMIN шлюз отказывается стартовать"
set +e
cap_output=$(timeout 30 docker run --rm --name raycat-e2e-leak --network raycat-e2e-wan --ip 11.30.0.4 \
  --dns 1.1.1.1 --volume "$conf:/conf:ro" --env RAYCAT_CONFIG=/conf/config.toml \
  "$image" daemon 2>&1)
cap_code=$?
set -e
echo "$cap_output"
[ "$cap_code" -ne 124 ] || fail "шлюз без NET_ADMIN не отказался стартовать за 30 с"
[ "$cap_code" -ne 0 ] || fail "шлюз без CAP_NET_ADMIN стартовал"
grep -q "CAP_NET_ADMIN" <<<"$cap_output" || fail "нет сообщения о CAP_NET_ADMIN"

echo "== демон отвечает, но подписка недоступна: raycat health отказывает с причиной"
docker run --detach --name raycat-e2e-unready --network raycat-e2e-wan --read-only --cap-drop ALL \
  --security-opt no-new-privileges:true --tmpfs /tmp --tmpfs /var/lib/raycat \
  --volume "$conf:/conf:ro" --env RAYCAT_CONFIG=/conf/unready.toml "$image" >/dev/null
unready_out=
for _ in $(seq 60); do
  if unready_out=$(docker exec raycat-e2e-unready raycat health 2>&1); then
    fail "raycat health успешен без единого узла: $unready_out"
  fi
  if grep -Eq 'xray не запущен|узел не выбран' <<<"$unready_out"; then
    break
  fi
  sleep 1
done
grep -Eq 'xray не запущен|узел не выбран' <<<"$unready_out" || fail "raycat health не назвал причину неготовности: $unready_out"
echo "  raycat health: $unready_out"
docker rm -f raycat-e2e-unready >/dev/null

echo "== файл настроек 0600 чужого владельца и cap_drop ALL: понятная подсказка"
perm_dir=$(mktemp -d)
cp "$here/gateway/config.toml" "$perm_dir/config.toml"
chmod 755 "$perm_dir"
chmod 600 "$perm_dir/config.toml"
perm_check() {
  docker run --rm --read-only --cap-drop ALL --security-opt no-new-privileges:true --tmpfs /tmp \
    --tmpfs /var/lib/raycat --volume "$perm_dir:/conf:ro" --env RAYCAT_CONFIG=/conf/config.toml \
    "$image" check 2>&1 || true
}
perm_output=$(perm_check)
echo "$perm_output"
grep -q 'chown 0:0' <<<"$perm_output" || fail "нет подсказки про владельца и права файла настроек"
chmod 644 "$perm_dir/config.toml"
perm_output=$(perm_check)
grep -q 'chmod 600' <<<"$perm_output" || fail "нет отказа для файла с правами 644: $perm_output"
if grep -q 'Permission denied' <<<"$perm_output"; then
  fail "файл с правами 644 не читается: $perm_output"
fi
rm -rf "$perm_dir"

echo "== штатная остановка снимает правила, авария оставляет"
"${compose[@]}" --profile lifecycle up --detach holder gw2 >/dev/null
wait_for "правила в пространстве holder" 60 docker exec "$holder" nft list table inet raycat
wait_for "xray в gw2" 60 docker exec "$gw2" pidof xray

echo "== netfilter cleanup при работающем демоне отказывает из-за lock и не ломает правила"
cleanup_busy="$scratch/cleanup-busy.out"
if docker exec "$holder" raycat netfilter cleanup >"$cleanup_busy" 2>&1; then
  fail "netfilter cleanup прошёл при работающем gw2"
fi
grep -q 'другой экземпляр\|блокировку' "$cleanup_busy" ||
  fail "непонятная ошибка блокировки cleanup: $(cat "$cleanup_busy")"
docker exec "$holder" nft list table inet raycat >/dev/null ||
  fail "cleanup при занятом lock удалил таблицу nftables"
rule_present docker exec "$holder" ||
  fail "cleanup при занятом lock удалил правило маршрутизации"
echo "  при работающем gw2 cleanup отказан, правила целы"

echo "== второй экземпляр в том же netns с другим state dir отказывается"
"${compose[@]}" --profile lifecycle up --detach gw4 >/dev/null
code=
for _ in $(seq 1 30); do
  code=$(docker inspect -f '{{.State.ExitCode}}' "$gw4" 2>/dev/null || true)
  [ -n "$code" ] && [ "$code" -ne 0 ] && break
  sleep 1
done
if [ -z "$code" ] || [ "$code" -eq 0 ]; then
  fail "второй экземпляр в том же netns не отказался"
fi
log_has "$gw4" "другой экземпляр" || fail "нет сообщения о занятом netns"
docker rm -f "$gw4" >/dev/null 2>&1 || true
echo "  gw4 отказался от второго экземпляра"
docker stop "$gw2" >/dev/null
code=$(docker inspect -f '{{.State.ExitCode}}' "$gw2")
[ "$code" = 0 ] || fail "gw2 завершился с кодом $code после docker stop"
log_has "$gw2" "правила перехвата сняты" || fail "в журнале нет строки о снятии правил"
if docker exec "$holder" nft list table inet raycat >/dev/null 2>&1; then
  fail "таблица nftables осталась после штатной остановки"
fi
if rule_present docker exec "$holder"; then
  fail "правило маршрутизации осталось после штатной остановки"
fi
echo "  после docker stop правил нет"
docker exec "$holder" raycat netfilter cleanup >/dev/null ||
  fail "netfilter cleanup не идемпотентен на уже снятых правилах"
docker start "$gw2" >/dev/null
wait_for "правила после повторного запуска" 60 docker exec "$holder" nft list table inet raycat
docker kill --signal KILL "$gw2" >/dev/null
sleep 1
docker exec "$holder" nft list table inet raycat >/dev/null || fail "после аварийного выхода правила исчезли"
rule_present docker exec "$holder" || fail "после аварийного выхода исчезло правило маршрутизации"
echo "  после аварийного выхода правила остались (kill switch)"

echo "== netfilter cleanup снимает правила после аварии, не трогает чужую таблицу и маршрут"
docker exec "$holder" ip -4 route add 198.18.0.0/24 dev lo table "$route_table"
docker exec "$holder" nft add table ip raycat-e2e-foreign
cleanup_out=$(docker exec "$holder" raycat netfilter cleanup 2>&1) ||
  fail "netfilter cleanup после kill не снял правила: $cleanup_out"
grep -q 'Правила перехвата сняты' <<<"$cleanup_out" || fail "неожиданный вывод cleanup: $cleanup_out"
if docker exec "$holder" nft list table inet raycat >/dev/null 2>&1; then
  fail "netfilter cleanup оставил таблицу inet raycat"
fi
if rule_present docker exec "$holder"; then
  fail "netfilter cleanup оставил правило маршрутизации"
fi
docker exec "$holder" nft list table ip raycat-e2e-foreign >/dev/null ||
  fail "netfilter cleanup удалил чужую таблицу nftables"
grep -q '198\.18\.0\.0/24' < <(docker exec "$holder" ip -4 route show table "$route_table") ||
  fail "netfilter cleanup удалил чужой маршрут в таблице $route_table"
docker exec "$holder" nft delete table ip raycat-e2e-foreign
docker exec "$holder" ip -4 route del 198.18.0.0/24 dev lo table "$route_table"
echo "  cleanup снял свои правила, чужую таблицу и маршрут не тронул"

echo "== netfilter cleanup не трогает чужую таблицу с именем raycat"
docker exec "$holder" nft add table inet raycat
docker exec "$holder" nft add chain inet raycat foreign '{ type filter hook input priority 0; }'
foreign_same="$scratch/cleanup-foreign.out"
if docker exec "$holder" raycat netfilter cleanup >"$foreign_same" 2>&1; then
  fail "netfilter cleanup удалил чужую таблицу inet raycat"
fi
grep -q 'не raycat\|не трогаю' "$foreign_same" ||
  fail "нет объяснения отказа для чужой таблицы raycat: $(cat "$foreign_same")"
docker exec "$holder" nft list chain inet raycat foreign >/dev/null ||
  fail "чужая таблица inet raycat изменена"
docker exec "$holder" nft delete table inet raycat

echo "== раздельная маршрутизация: адрес из direct идёт мимо узла, заблокированный домен не открывается"
"${compose[@]}" --profile lifecycle up --detach holder2 gw3 >/dev/null
wait_for "xray в gw3" 60 docker exec "$gw3" pidof xray
wait_for "raycat health в gw3" 60 docker exec "$gw3" raycat health
holder_answer=$(docker exec "$holder2" nslookup site.e2e.test) || fail "nslookup в пространстве шлюза с правилами не ответил"
grep -q 'Address: 198\.1[89]\.' <<<"$holder_answer" || fail "DNS в пространстве шлюза с правилами ответил не fake-IP: $holder_answer"
direct_seen=$(docker exec "$holder2" wget -q -T 5 -O - "$canary") || fail "$canary не отвечает через шлюз с правилами"
[ "$direct_seen" = 11.30.0.6 ] || fail "$canary ответил адресом $direct_seen, ожидался адрес шлюза 11.30.0.6 (правило direct)"
echo "  $canary: пришли с адреса шлюза $direct_seen, не с узла"
if docker exec "$holder2" wget -q -T 4 -O - "$site" >/dev/null 2>&1; then
  fail "заблокированный правилом block сайт открылся"
fi
echo "  $site: отклонён правилом block"

echo "e2e шлюза: успех"
