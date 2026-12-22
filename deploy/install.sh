#!/bin/sh
# Установщик raycat на сервер: бинарники, служба systemd и пример настроек.
#
#   curl -fsSL https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/install.sh | sudo sh
#   curl -fsSL https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/install.sh | sudo sh -s -- --uninstall
#   sh install.sh --help
#
# Скрипт ставит только файлы raycat и службу. Сетевые настройки хоста (sysctl,
# маршруты, правила) он не трогает: режим шлюза настраивает сам демон по файлу
# настроек.
#
# По умолчанию происхождение архива проверяется через gh attestation verify, если gh
# установлен и авторизован: с закреплённым workflow выпуска (release-stable.yml, для
# --channel dev — release-dev.yml), веткой main и только github-hosted раннерами. Для
# dev-выпуска дополнительно закрепляется коммит тега релиза; stable workflow собирает
# на main из чужой dev-сборки, поэтому его тег указывает на коммит dev, а не на коммит
# workflow. Если gh нет или он не авторизован, установщик предупреждает, что проверка
# происхождения пропущена (контрольная сумма по SHA256SUMS уже проверена), и продолжает
# установку. Строгая проверка: --require-attestation, отключить проверку явно:
# --no-attestation.
# В тестах с RAYCAT_INSTALL_FROM проверка не нужна.
#
# Переменные для тестов (в обычной работе не нужны):
#   RAYCAT_INSTALL_FROM=каталог        SHA256SUMS и архивы берутся из каталога, а не с GitHub
#   RAYCAT_INSTALL_CPUINFO=файл        вместо /proc/cpuinfo
#   RAYCAT_INSTALL_UNAME_M=значение    вместо вывода uname -m
set -eu

REPO=raycat-app/raycat
SITE=https://github.com/$REPO
API=https://api.github.com/repos/$REPO

BIN=/usr/local/bin/raycat
XRAY=/usr/libexec/raycat/xray
CONFIG_DIR=/etc/raycat
CONFIG=$CONFIG_DIR/config.toml
STATE_DIR=/var/lib/raycat
UNIT=/etc/systemd/system/raycat.service
COMP_BASH=/usr/local/share/bash-completion/completions/raycat
COMP_ZSH=/usr/local/share/zsh/site-functions/_raycat
COMP_FISH=/usr/local/share/fish/vendor_completions.d/raycat.fish
MAN_PAGE=/usr/local/share/man/man1/raycat.1
LICENSE_FILE=/usr/local/share/doc/raycat/LICENSE

channel=stable
version=
noaes=auto
start=1
attest=auto
signer=
uninstall=
purge=
dry=
tmp=
from=
base=
dev_tag=
target=
suffix=
asset_version=
archive=
pkg_dir=
put_new=0
bins_changed=0
prev=
prev_raycat=
prev_xray=
prev_unit=
prev_comp_bash=
prev_comp_zsh=
prev_comp_fish=
prev_man=
prev_license=
unit_changed=0
started_new=
service_was_active=
service_enabled_before=

say() { printf '%s\n' "$*"; }
warn() { printf 'предупреждение: %s\n' "$*" >&2; }
die() {
  printf 'ошибка: %s\n' "$*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
Установщик raycat.

Использование: install.sh [параметры]

Без параметров ставит последний stable-выпуск, включает службу systemd и, если
настройки уже есть, запускает её. Повторный запуск обновляет raycat; служба
перезапускается, только если файлы изменились.

Перед перезапуском установщик проверяет, что новый raycat читает настройки. Если
настройки не приняты или служба не поднялась, все установленные файлы (бинарники,
юнит, автодополнение, man и лицензия) возвращаются к прежней версии, служба
запускается снова, а установщик завершается с ошибкой. На первой установке прежней
версии нет: он только сообщает об ошибке.

Происхождение архива по умолчанию проверяется через gh, если gh установлен и
авторизован; иначе проверка пропускается с предупреждением, а контрольная сумма по
SHA256SUMS проверяется всегда. Вход в gh не обязателен.

Параметры:
  --channel stable|dev   канал выпусков (по умолчанию stable)
  --version X.Y.Z        конкретная версия (X.Y.Z или X.Y.Z-dev.N); сильнее --channel
  --noaes, --no-noaes    принудительно выбрать или не выбирать сборку xray для
                         процессоров без AES (aarch64 и armv7); по умолчанию
                         определяется по /proc/cpuinfo
  --no-start             не запускать и не перезапускать службу
  --no-attestation       не проверять происхождение архива через gh
  --require-attestation  обязательно проверить происхождение архива через gh:
                         без gh или входа в него установка остановится до изменений
  --signer-workflow ПУТЬ workflow, которым подписан архив, вида
                         владелец/репозиторий/.github/workflows/файл.yml;
                         по умолчанию release-stable.yml, для dev — release-dev.yml
  --dry-run              показать, что будет сделано, ничего не меняя
  --uninstall            удалить raycat и снять правила перехвата; настройки и состояние сохраняются
  --purge                вместе с --uninstall удалить и настройки с состоянием
  -h, --help             эта справка

Нужны права root, curl или wget, tar, sha256sum (или shasum). Для проверки
происхождения архива нужен gh: без него или без входа в gh установка продолжится
с предупреждением, а --require-attestation сделает проверку обязательной.

Раскладка:
  /usr/local/bin/raycat                       программа
  /usr/libexec/raycat/xray                    ядро xray (путь по умолчанию xray.path)
  /etc/raycat/config.toml                     настройки (0600, не перезаписываются)
  /var/lib/raycat                             состояние
  /etc/systemd/system/raycat.service          служба
  /usr/local/share/{bash-completion,zsh,fish,man,doc}/…   автодополнение, man, лицензия
EOF
}

cleanup() {
  if [ -n "$tmp" ]; then
    rm -rf "$tmp"
  fi
}

parse_args() {
  while [ $# -gt 0 ]; do
    case $1 in
      --channel | --version | --signer-workflow)
        [ $# -ge 2 ] || die "у параметра $1 нет значения (справка: --help)"
        set_option "$1" "$2"
        shift
        ;;
      --channel=* | --version=* | --signer-workflow=*) set_option "${1%%=*}" "${1#*=}" ;;
      --noaes) noaes=yes ;;
      --no-noaes) noaes=no ;;
      --no-start) start= ;;
      --no-attestation) attest=no ;;
      --require-attestation) attest=require ;;
      --dry-run) dry=1 ;;
      --uninstall) uninstall=1 ;;
      --purge) purge=1 ;;
      -h | --help)
        usage
        exit 0
        ;;
      *) die "неизвестный параметр: $1 (справка: --help)" ;;
    esac
    shift
  done
  if [ -n "$purge" ] && [ -z "$uninstall" ]; then
    die "--purge работает только вместе с --uninstall"
  fi
}

set_option() {
  case $1 in
    --channel)
      case $2 in
        stable | dev) channel=$2 ;;
        *) die "неизвестный канал «$2»: допустимо stable или dev" ;;
      esac
      ;;
    --version)
      version=${2#v}
      if ! printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-dev\.[0-9]+)?$'; then
        die "версия «$2» не похожа на X.Y.Z или X.Y.Z-dev.N"
      fi
      ;;
    --signer-workflow)
      signer=$2
      if ! printf '%s\n' "$signer" | grep -Eq '^[^/[:space:]]+/[^/[:space:]]+/\.github/workflows/[A-Za-z0-9._-]+$'; then
        die "workflow «$2» должен быть вида владелец/репозиторий/.github/workflows/файл.yml"
      fi
      ;;
  esac
}

need_root() {
  if [ -n "$dry" ]; then
    return 0
  fi
  if [ "$(id -u)" != 0 ]; then
    die "нужны права root: запустите через sudo (например, curl -fsSL … | sudo sh)"
  fi
}

have() { command -v "$1" >/dev/null 2>&1; }

have_systemd() {
  [ -d /run/systemd/system ] && have systemctl
}

download() {
  case $1 in
    https://*) ;;
    *) die "внутренняя ошибка: ссылка не https: $1" ;;
  esac
  if have curl; then
    curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 --retry 3 \
      --connect-timeout 20 --max-filesize "$3" -o "$2" "$1"
  elif have wget; then
    if wget --help 2>&1 | grep -q -e --https-only; then
      wget -q --https-only -O "$2" "$1"
    else
      wget -q -O "$2" "$1"
    fi
  else
    die "нужен curl или wget, ни того ни другого нет"
  fi
}

# shellcheck disable=SC2016
sha256_of() {
  if have sha256sum; then
    sha256sum "$1" | awk '{ print $1 }'
  elif have shasum; then
    shasum -a 256 "$1" | awk '{ print $1 }'
  else
    die "нужен sha256sum (coreutils) или shasum"
  fi
}

fetch_asset() {
  if [ -n "$from" ]; then
    [ -f "$from/$1" ] || die "в каталоге $from нет файла $1"
    cp "$from/$1" "$2"
  else
    if ! download "$base/$1" "$2" "$3"; then
      case $base in
        */latest/download) die "не удалось скачать $base/$1: нет сети или stable-выпусков ещё нет (попробуйте --channel dev)" ;;
        *) die "не удалось скачать $base/$1: нет сети или такого выпуска" ;;
      esac
    fi
  fi
}

find_dev_tag() {
  download "$API/releases?per_page=30" "$tmp/releases.json" 1048576 ||
    die "не удалось получить список выпусков GitHub (возможно, лимит запросов): укажите версию через --version"
  dev_tag=$(tr ',' '\n' <"$tmp/releases.json" |
    sed -n 's/.*"tag_name": *"\(v[0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*-dev\.[0-9][0-9]*\)".*/\1/p' |
    head -n 1)
  if [ -z "$dev_tag" ]; then
    die "dev-выпусков на GitHub не нашлось"
  fi
}

detect_target() {
  if [ "$(uname -s)" != Linux ]; then
    die "поддерживается только Linux"
  fi
  machine=${RAYCAT_INSTALL_UNAME_M:-$(uname -m)}
  arm=
  case $machine in
    x86_64 | amd64) target=x86_64-linux-musl ;;
    aarch64 | arm64)
      target=aarch64-linux-musl
      arm=1
      ;;
    armv7* | armv8l)
      target=armv7-linux-musleabihf
      arm=1
      ;;
    *) die "архитектура $machine не поддерживается (нужны x86_64, aarch64 или armv7)" ;;
  esac
  suffix=
  case $noaes in
    yes)
      [ -n "$arm" ] || die "сборка -noaes есть только для aarch64 и armv7"
      suffix=-noaes
      ;;
    no) ;;
    auto)
      if [ -n "$arm" ]; then
        cpuinfo=${RAYCAT_INSTALL_CPUINFO:-/proc/cpuinfo}
        if [ -r "$cpuinfo" ] && grep -Eqi '^Features[[:space:]]*:' "$cpuinfo" &&
          ! grep -Eqi '^Features[[:space:]]*:.*[[:space:]]aes([[:space:]]|$)' "$cpuinfo"; then
          suffix=-noaes
          say "В процессоре нет аппаратного AES: выбрана сборка xray -noaes (отменить: --no-noaes)."
        fi
      fi
      ;;
  esac
}

# shellcheck disable=SC2016
resolve_release() {
  from=${RAYCAT_INSTALL_FROM:-}
  if [ -n "$from" ]; then
    base=
    warn "режим испытаний: файлы берутся из каталога $from, а не с GitHub"
  elif [ -n "$version" ]; then
    base=$SITE/releases/download/v$version
  elif [ "$channel" = dev ]; then
    find_dev_tag
    base=$SITE/releases/download/$dev_tag
  else
    base=$SITE/releases/latest/download
  fi
  fetch_asset SHA256SUMS "$tmp/SHA256SUMS" 1048576
  versions=$(awk '{
    f = $2
    sub(/^\*/, "", f)
    if (match(f, /^raycat-[0-9]+\.[0-9]+\.[0-9]+(-dev\.[0-9]+)?-/)) {
      print substr(f, 8, RLENGTH - 8)
    }
  }' "$tmp/SHA256SUMS" | sort -u)
  case $versions in
    '') die "в SHA256SUMS нет архивов raycat" ;;
    *'
'*) die "в SHA256SUMS архивы разных версий: $(printf '%s' "$versions" | tr '\n' ' ')" ;;
  esac
  asset_version=$versions
  if [ -n "$from" ] && [ -n "$version" ] && [ "$version" != "$asset_version" ]; then
    die "в каталоге $from лежит версия $asset_version, а запрошена $version"
  fi
  archive=raycat-$asset_version-$target$suffix.tar.gz
}

# shellcheck disable=SC2016
verify_checksum() {
  want=$(awk -v n="$archive" '{
    f = $2
    sub(/^\*/, "", f)
    if (f == n) print $1
  }' "$tmp/SHA256SUMS")
  case $want in
    '' | *[!0-9a-f]*) die "в SHA256SUMS нет корректной контрольной суммы для $archive" ;;
  esac
  [ "${#want}" -eq 64 ] || die "в SHA256SUMS нет корректной контрольной суммы для $archive"
  have_sum=$(sha256_of "$tmp/$archive")
  if [ "$have_sum" != "$want" ]; then
    die "контрольная сумма $archive не совпала с SHA256SUMS: файл повреждён или подменён. Система не изменена."
  fi
  say "Контрольная сумма совпала."
}

verify_attestation() {
  case $attest in
    '' | no)
      say "Проверка происхождения отключена (--no-attestation): подпись архива не проверяется."
      return 0
      ;;
  esac
  if [ -n "$from" ]; then
    return 0
  fi
  strict_attest=0
  if [ "$attest" = require ]; then
    strict_attest=1
  fi
  if ! have gh; then
    if [ "$strict_attest" = 1 ]; then
      die "нужен gh для обязательной проверки происхождения $archive (--require-attestation): установите GitHub CLI (https://cli.github.com), выполните gh auth login или отключите проверку явно: --no-attestation. Система не изменена."
    fi
    warn "gh не найден: проверка происхождения $archive пропущена, установка продолжается (контрольная сумма из SHA256SUMS совпала). Установите GitHub CLI (https://cli.github.com) и выполните gh auth login, чтобы проверять происхождение; требовать проверку строго: --require-attestation."
    return 0
  fi
  if ! gh auth status >/dev/null 2>&1; then
    if [ "$strict_attest" = 1 ]; then
      die "gh не авторизован для этого пользователя, а проверка происхождения обязательна (--require-attestation): выполните gh auth login или отключите проверку явно: --no-attestation. Система не изменена."
    fi
    warn "gh не авторизован: проверка происхождения $archive пропущена, установка продолжается (контрольная сумма из SHA256SUMS совпала). Включить проверку: gh auth login; требовать проверку строго: --require-attestation."
    return 0
  fi
  is_dev=0
  case $asset_version in
    *-dev.*) is_dev=1 ;;
  esac
  if [ -z "$signer" ]; then
    if [ "$is_dev" = 1 ]; then
      signer=$REPO/.github/workflows/release-dev.yml
    else
      signer=$REPO/.github/workflows/release-stable.yml
    fi
  fi
  if [ "$is_dev" = 1 ]; then
    source_digest=$(gh api "repos/$REPO/commits/v$asset_version" --jq .sha 2>/dev/null || true)
    if ! printf '%s\n' "$source_digest" | grep -Eq '^[0-9a-f]{40}$'; then
      die "не удалось определить коммит релиза v$asset_version для проверки происхождения $archive. Система не изменена (отключить проверку: --no-attestation)."
    fi
    signer_digest=$source_digest
    if ! gh attestation verify "$tmp/$archive" \
      --repo "$REPO" \
      --signer-workflow "$signer" \
      --source-ref refs/heads/main \
      --source-digest "$source_digest" \
      --signer-digest "$signer_digest" \
      --deny-self-hosted-runners >/dev/null 2>&1; then
      die "gh не подтвердил происхождение $archive из $signer (коммит $source_digest). Система не изменена (отключить проверку: --no-attestation)."
    fi
    say "Происхождение архива подтверждено (gh attestation verify, $signer, $source_digest)."
    return 0
  fi
  if ! gh attestation verify "$tmp/$archive" \
    --repo "$REPO" \
    --signer-workflow "$signer" \
    --source-ref refs/heads/main \
    --deny-self-hosted-runners >/dev/null 2>&1; then
    die "gh не подтвердил происхождение $archive из $signer. Система не изменена (отключить проверку: --no-attestation)."
  fi
  say "Происхождение архива подтверждено (gh attestation verify, $signer)."
}

# shellcheck disable=SC2016
unpack() {
  dir=raycat-$asset_version-$target$suffix
  tar -tzf "$tmp/$archive" >"$tmp/names" 2>/dev/null || die "архив $archive не читается"
  tar -tvzf "$tmp/$archive" >"$tmp/types" 2>/dev/null || die "архив $archive не читается"
  if ! awk -v d="$dir" '{
    if ($0 != d && substr($0, 1, length(d) + 1) != d "/") bad = 1
    if ($0 ~ /(^|\/)\.\.(\/|$)/) bad = 1
  } END { exit bad }' "$tmp/names"; then
    die "в архиве пути вне каталога $dir: он не принят"
  fi
  if ! awk '{ t = substr($0, 1, 1); if (t != "-" && t != "d") bad = 1 } END { exit bad }' "$tmp/types"; then
    die "в архиве есть ссылки или специальные файлы: он не принят"
  fi
  mkdir "$tmp/pkg"
  tar -xzf "$tmp/$archive" -C "$tmp/pkg" || die "не удалось распаковать $archive"
  pkg_dir=$tmp/pkg/$dir
  for need in raycat xray systemd/raycat.service; do
    if [ ! -f "$pkg_dir/$need" ] || [ -L "$pkg_dir/$need" ]; then
      die "в архиве нет файла $need"
    fi
  done
}

put() {
  put_new=0
  if [ -f "$3" ] && [ ! -L "$3" ] && [ "$(sha256_of "$1")" = "$(sha256_of "$3")" ]; then
    chmod "$2" "$3"
    return 0
  fi
  put_new=1
  mkdir -p "$(dirname "$3")"
  install -m "$2" "$1" "$3.new.$$"
  mv -f "$3.new.$$" "$3"
}

put_program() {
  put "$@"
  if [ "$put_new" = 1 ]; then
    bins_changed=1
  fi
}

put_optional() {
  if [ -f "$1" ] && [ ! -L "$1" ]; then
    put "$1" 0644 "$2"
  fi
}

write_example_config() {
  cat <<'EOF'
#:schema https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/config.schema.json
# Настройки raycat: /etc/raycat/config.toml. В файле ссылка подписки, поэтому права 0600.
# После правки: sudo raycat reload
# Проверить файл и подписки: sudo raycat check
# Диагностика без побочных эффектов: sudo raycat doctor (--json для скриптов)
# Объяснить маршрут домена или IP: sudo raycat route example.ru
# Итоговые значения, как их видит raycat: sudo raycat config
# Все ключи: https://github.com/raycat-app/raycat#настройки

# ── Основное ─────────────────────────────────────────────────────────────

[[subscription]]
# Ссылка подписки от провайдера. Она работает как пароль: никому её не показывайте.
url = "https://example.com/sub/REPLACE-WITH-YOUR-LINK"
# Приложение, которое принимает провайдер: happ или incy.
app = "happ"
# Платформа должна подходить приложению: для happ — windows или android, для incy — android или desktop.
platform = "windows"
# Дополнительно: раскомментируйте строку и замените пример; в комментарии — пример или
# значение по умолчанию.
# name = "main"                      # имя для команд; без имени: main, backup, 3, 4…
# url_file = "/run/secrets/raycat"   # ссылка из файла вместо url (ровно одно из url и url_file), например Docker secret
# allow_http = false                 # разрешить http:// для этой подписки
# seed = "слово"                     # своё устройство для этой подписки
# update_interval = "12h"            # 10m–30d; не задано: из ответа провайдера, иначе 12h
# allow = ["*Германия*"]             # только узлы, подходящие под маски
# deny = ["*Info*"]                  # узлы, которые не использовать
# priority = ["*NL*"]                # предпочтительные узлы, по порядку

# Резервная подписка: такой же блок целиком. Имя можно не задавать, по порядку станет backup.
# [[subscription]]
# url = "https://example.com/sub/SECOND-LINK"
# app = "happ"
# platform = "android"

[mode]
# proxy: прокси HTTP и SOCKS5 на 127.0.0.1:7890. Через VPN идут только программы, которые им пользуются.
# gateway: через VPN идёт весь трафик там, где запущен raycat.
#   В Docker это только контейнеры с network_mode: service:raycat, остальной сервер работает как обычно.
#   Службой на сервере это весь сервер и его контейнеры (нужны nftables и iproute2).
type = "proxy"
# kill_switch и lan действуют только в gateway; listen, auth и auth_file — только в proxy.
# Ключи не для выбранного режима raycat не применяет и предупреждает.
# Дополнительно:
# listen = "127.0.0.1:7890"          # адрес прокси, для type = "proxy"
# auth = "user:change-me"            # вход в прокси: логин 1–128, пароль 8–128 символов; off: без пароля, только в доверенной сети
# auth_file = "/run/secrets/proxy"   # то же, но логин и пароль читаются из файла
# kill_switch = true                 # не пускать трафик мимо VPN, пока он недоступен; только gateway, по умолчанию true
# lan = false                        # пускать устройства локальной сети через шлюз; только gateway, по умолчанию false
# lan_interface = "br-lan"           # интерфейс устройств; при нескольких частных интерфейсах обязателен.
#                                    # Без него raycat выбирает единственный частный интерфейс. Если
#                                    # кандидатов несколько (даже с default route у одного из них), это ошибка;
#                                    # если единственный несёт default route — предупреждение.
# lan_subnets = ["192.168.1.0/24"]   # подсети устройств; только при lan = true; по умолчанию подсети интерфейса
# Контейнеры в обычной bridge-сети через VPN не идут: используйте network_mode:
# service:raycat или отдельный VPN-sidecar. При kill_switch службой на хосте их
# пересылаемый трафик блокируется (fail-closed), а не направляется в VPN.

[routing]
# Российские домены и подсети идут напрямую, мимо VPN: банки, госуслуги и т. п.
ru_direct = false
# Дополнительно:
# provider = false                   # применять маршрутизацию, которую присылает провайдер

# ── Дополнительно ────────────────────────────────────────────────────────
# Отдельные таблицы. Раскомментируйте заголовок и нужные строки; сами таблицы выше
# уже настроены, их ключи меняются в их блоках.

# Выбор узла:
# [selection]
# check_url = "https://www.gstatic.com/generate_204"   # адрес для проверки узла
# check_interval = "30s"             # как часто проверять узлы: от 5s до 10m
# failures = 3                       # сколько проверок подряд без ответа делают узел недоступным
# switch_gain = "150ms"              # на сколько узел должен быть быстрее, чтобы переключиться
# return_delay = "5m"                # через сколько вернуться на приоритетный узел
# prefer_speed = true                # учитывать свежие замеры скорости при выборе узла
# speed_ttl = "6h"                   # сколько времени замер скорости считается свежим: от 1m до 7d
# pin = "main/NL-1"                  # всегда использовать этот узел: «подписка/узел»

# Устройство, которое видит провайдер:
# [device]
# seed = "любое слово или фраза"     # одинаково на всех серверах; без него raycat создаёт сам
# machine_id = "00000000000000000000000000000000"   # готовый идентификатор из 32 символов
# hostname = "server"                # имя компьютера в заголовках; по умолчанию выбирает raycat
# model = "server"                   # модель устройства
# manufacturer = "generic"           # производитель
# os_version = "Linux"               # версия системы
# locale = "ru"                      # язык системы

# Дополнительные выходы: отдельные прокси-порты на петле и источники шлюза.
# Не больше 32 выходов. Выход направляет трафик в одну подписку (subscription)
# или один узел (node); задавать можно только одно из этих полей.
# [[exit]]
# name = "media"
# listen = "127.0.0.1:7891"          # только петлевой адрес; порт ненулевой, не занят другим выходом и mode.listen;
#                                    # в gateway нельзя занимать 1023 (блокировка правил) и 12345 (прозрачный перехват)
# sources = ["192.168.1.50/32"]      # для gateway: только IPv4, до 32 непересекающихся подсетей; их трафик идёт через выход
# subscription = "main"              # все узлы подписки
#
# [[exit]]
# name = "work"
# listen = "127.0.0.1:7892"
# node = "main/NL-1"                 # один узел: «подписка/имя узла»

# DNS для xray и fakedns (не для служебных HTTP-запросов raycat):
# [dns]
# resolvers = ["1.1.1.1", "8.8.8.8"]   # от 1 до 8 IP для xray/fakedns; по умолчанию 1.1.1.1 и 8.8.8.8
# Служебные HTTP-запросы raycat (подписки, проверка узлов) используют RAYCAT_DNS=ip[,ip]
# вместо /etc/resolv.conf; без пригодного сервера — 1.1.1.1 и 8.8.8.8 с предупреждением.

# Ядро xray:
# [xray]
# path = "/usr/libexec/raycat/xray"  # абсолютный путь к исполняемому файлу; от root — владелец root, права 0755 (без записи для группы и всех), каталоги без записи для всех
# memory_limit = "96MiB"             # лимит памяти: от 16MiB до 16GiB
# tcp_congestion = "auto"            # auto: BBR, если хост это позволяет; off; или имя алгоритма
# xhttp_connections = 4              # соединения XHTTP: от 1 до 16; не задано: как у провайдера

# Журнал:
# [log]
# level = "info"                     # error, warn, info или debug

# Свои правила: какие сайты и адреса пускать мимо VPN, через VPN или блокировать.
# Обычно весь трафик идёт через VPN. Правила нужны для исключений, например сайт банка напрямую.
# Проверяются сверху вниз и важнее ru_direct, срабатывает первое подошедшее. На каждое правило свой блок.
# [[routing.rule]]
# domains = ["example.ru", "*.example.org"]   # example.ru: только это имя; *.example.org: и поддомены
# ips = ["203.0.113.0/24"]           # IPv4 или IPv6: подсеть или одиночный адрес
# action = "direct"                  # direct: мимо VPN; proxy: через VPN; block: заблокировать
EOF
}

print_plan() {
  say "План (--dry-run, система не изменена):"
  say "  версия:       $asset_version, сборка $target$suffix"
  if [ -n "$from" ]; then
    say "  источник:     каталог $from"
  else
    say "  источник:     $base/$archive"
  fi
  say "  проверка:     контрольная сумма по SHA256SUMS$(plan_attestation)"
  say "  установить:   $BIN"
  say "                $XRAY"
  say "                $COMP_BASH, $COMP_ZSH, $COMP_FISH (если есть в архиве)"
  say "                $MAN_PAGE, $LICENSE_FILE (если есть в архиве)"
  if [ -e "$CONFIG" ]; then
    say "  настройки:    $CONFIG уже есть, не меняется"
  else
    say "  настройки:    создать $CONFIG (0600) из примера"
  fi
  if have_systemd; then
    say "  служба:       $UNIT, systemctl daemon-reload, enable"
    if [ -z "$start" ]; then
      say "                запуск не выполняется (--no-start)"
    elif [ ! -e "$CONFIG" ]; then
      say "                без запуска: сначала укажите ссылку подписки: sudo raycat init --force"
    elif [ ! -e "$UNIT" ]; then
      say "                запустить (systemctl start raycat)"
    else
      say "                перезапустить, только если файлы изменятся"
    fi
  else
    say "  служба:       systemd не найден, служба не настраивается"
  fi
}

plan_attestation() {
  case $attest in
    '' | no) return 0 ;;
  esac
  if [ -n "$from" ]; then
    return 0
  fi
  if have gh && gh auth status >/dev/null 2>&1; then
    printf ' и gh attestation verify'
  elif [ "$attest" = require ]; then
    printf ' (обязательно: нужен gh и вход в него, иначе установка остановится)'
  else
    printf ' (gh не найден или не авторизован: проверка происхождения будет пропущена)'
  fi
}

service_is_active() {
  systemctl is-active --quiet raycat
}

# Ждёт, пока служба станет active и продержится так хотя бы две проверки.
# Type=simple успевает показать active до ошибки exec (203/EXEC), поэтому одного
# is-active мало: мгновенный active в начале не считается успешным запуском.
wait_active() {
  tries=0
  active=0
  while [ "$tries" -lt 8 ]; do
    if service_is_active; then
      active=$((active + 1))
      if [ "$active" -ge 2 ]; then
        return 0
      fi
    else
      if systemctl is-failed --quiet raycat >/dev/null 2>&1; then
        return 1
      fi
      active=0
    fi
    tries=$((tries + 1))
    sleep 1
  done
  return 1
}

# Сохраняет текущий файл в $tmp/.prev: при неудачном обновлении его вернут на место.
save_previous() {
  if [ -f "$1" ] && [ ! -L "$1" ]; then
    cp -p "$1" "$prev/$2" || die "не удалось сохранить $1 для отката"
    return 0
  fi
  return 1
}

save_installed() {
  prev=$tmp/.prev
  mkdir -m 0700 "$prev" || die "не удалось создать $prev для отката"
  if save_previous "$BIN" raycat; then
    prev_raycat=1
  fi
  if save_previous "$XRAY" xray; then
    prev_xray=1
  fi
  if save_previous "$UNIT" raycat.service; then
    prev_unit=1
  fi
  if save_previous "$COMP_BASH" raycat.bash; then
    prev_comp_bash=1
  fi
  if save_previous "$COMP_ZSH" _raycat; then
    prev_comp_zsh=1
  fi
  if save_previous "$COMP_FISH" raycat.fish; then
    prev_comp_fish=1
  fi
  if save_previous "$MAN_PAGE" raycat.1; then
    prev_man=1
  fi
  if save_previous "$LICENSE_FILE" LICENSE; then
    prev_license=1
  fi
}

# Возвращает файл из $tmp/.prev или убирает новый, если прежнего не было.
restore_file() {
  if [ -n "$3" ]; then
    cp -p "$prev/$2" "$1.new.$$" || return 1
    if ! mv -f "$1.new.$$" "$1"; then
      rm -f "$1.new.$$"
      return 1
    fi
  else
    rm -f "$1" || return 1
  fi
}

restore_previous() {
  ok=1
  if have_systemd && [ -z "$prev_unit" ]; then
    systemctl disable raycat >/dev/null 2>&1 || true
  fi
  restore_file "$BIN" raycat "$prev_raycat" || ok=
  restore_file "$XRAY" xray "$prev_xray" || ok=
  restore_file "$UNIT" raycat.service "$prev_unit" || ok=
  restore_file "$COMP_BASH" raycat.bash "$prev_comp_bash" || ok=
  restore_file "$COMP_ZSH" _raycat "$prev_comp_zsh" || ok=
  restore_file "$COMP_FISH" raycat.fish "$prev_comp_fish" || ok=
  restore_file "$MAN_PAGE" raycat.1 "$prev_man" || ok=
  restore_file "$LICENSE_FILE" LICENSE "$prev_license" || ok=
  if have_systemd; then
    systemctl daemon-reload || ok=
    if [ -n "$prev_unit" ]; then
      if [ -n "$service_enabled_before" ]; then
        systemctl enable raycat >/dev/null 2>&1 || ok=
      else
        systemctl disable raycat >/dev/null 2>&1 || true
      fi
    fi
    if [ -n "$prev_raycat" ] && [ -n "$start" ] && [ -n "$service_was_active" ]; then
      if [ -n "$started_new" ]; then
        systemctl restart raycat || true
      else
        systemctl start raycat || true
      fi
      if wait_active; then
        say "Предыдущая версия raycat снова работает."
      else
        warn "предыдущую службу не удалось запустить: journalctl -u raycat -n 50 --no-pager"
        ok=
      fi
    fi
  fi
  [ -n "$ok" ]
}

# Ошибка после замены файлов: вернуть прежнюю версию и выйти ненулевым кодом.
fail_install() {
  warn "$1"
  if [ -n "$prev_raycat$prev_xray$prev_unit" ] ||
    [ -n "$prev_comp_bash$prev_comp_zsh$prev_comp_fish$prev_man$prev_license" ]; then
    say "Возвращаю предыдущую версию raycat."
    if restore_previous; then
      say "Предыдущая версия восстановлена."
    else
      warn "предыдущую версию восстановить не полностью: проверьте файлы и службу вручную"
    fi
  else
    warn "предыдущей версии raycat нет: откат невозможен, установленные файлы оставлены для разбора"
  fi
  if have_systemd; then
    warn "установка не завершена: журнал службы: journalctl -u raycat -n 50 --no-pager"
  else
    warn "установка не завершена"
  fi
  exit 1
}

# `check` требует кэш подписок и падает без него, а `config` разбирает файл и
# проверяет значения без сети и состояния — этого достаточно до перезапуска.
check_config() {
  if ! "$BIN" config --config "$CONFIG" >/dev/null 2>/dev/null; then
    fail_install "raycat $asset_version не принял настройки $CONFIG"
  fi
  say "Новый raycat прочитал настройки $CONFIG без ошибок."
}

setup_service() {
  was_installed=1
  if [ ! -e "$UNIT" ]; then
    was_installed=0
  fi
  put "$pkg_dir/systemd/raycat.service" 0644 "$UNIT"
  unit_changed=$put_new
  if [ "$unit_changed" = 1 ]; then
    systemctl daemon-reload
  fi
  systemctl enable raycat >/dev/null 2>&1 ||
    fail_install "не удалось включить службу: systemctl enable raycat"
  if [ -z "$start" ]; then
    say "Служба включена, но не запущена и не перезапущена (--no-start)."
  elif [ -n "$fresh_config" ]; then
    say "Служба включена, но пока не запущена. После указания ссылки подписки выполните:"
    say "  sudo systemctl start raycat"
  elif [ "$was_installed" = 0 ]; then
    started_new=1
    systemctl start raycat || true
    if ! wait_active; then
      fail_install "служба raycat не поднялась после установки"
    fi
    say "Служба raycat запущена."
  elif [ "$bins_changed" = 1 ] || [ "$unit_changed" = 1 ]; then
    if service_is_active; then
      started_new=1
      systemctl restart raycat || true
      if ! wait_active; then
        fail_install "служба raycat не поднялась после обновления"
      fi
      say "Служба raycat запущена."
    else
      say "Служба остановлена и остаётся остановленной: sudo systemctl start raycat"
    fi
  elif service_is_active; then
    say "Файлы не изменились, службу перезапускать не нужно."
  else
    say "Служба остановлена: sudo systemctl start raycat"
  fi
}

check_gateway_tools() {
  missing=
  for tool in nft ip; do
    if ! have "$tool"; then
      missing="$missing $tool"
    fi
  done
  if [ -n "$missing" ]; then
    say "Для режима шлюза нужны nftables и iproute2 (не найдены:$missing); режиму прокси они не нужны."
  fi
}

do_install() {
  need_root
  for tool in tar awk sed grep tr sort head install mktemp; do
    have "$tool" || die "нужна команда $tool, её нет в системе"
  done
  detect_target
  tmp=$(mktemp -d) || die "не удалось создать временный каталог"
  resolve_release
  if [ -n "$dry" ]; then
    print_plan
    return 0
  fi

  say "Устанавливаю raycat $asset_version ($target$suffix)."
  fetch_asset "$archive" "$tmp/$archive" 209715200
  verify_checksum
  verify_attestation
  unpack

  if have_systemd; then
    if service_is_active; then
      service_was_active=1
    fi
    if systemctl is-enabled --quiet raycat >/dev/null 2>&1; then
      service_enabled_before=1
    fi
  fi
  save_installed

  put_program "$pkg_dir/xray" 0755 "$XRAY"
  put_program "$pkg_dir/raycat" 0755 "$BIN"
  put_optional "$pkg_dir/completions/raycat.bash" "$COMP_BASH"
  put_optional "$pkg_dir/completions/_raycat" "$COMP_ZSH"
  put_optional "$pkg_dir/completions/raycat.fish" "$COMP_FISH"
  put_optional "$pkg_dir/man/raycat.1" "$MAN_PAGE"
  put_optional "$pkg_dir/LICENSE" "$LICENSE_FILE"

  fresh_config=
  if [ -e "$CONFIG" ]; then
    say "Настройки $CONFIG сохранены без изменений."
  else
    install -d -m 0700 "$CONFIG_DIR"
    write_example_config >"$tmp/config.toml"
    install -m 0600 "$tmp/config.toml" "$CONFIG"
    fresh_config=1
    say "Создан пример настроек $CONFIG. Укажите ссылку подписки: sudo raycat init --force"
  fi

  check_config

  if have_systemd; then
    setup_service
  else
    say "systemd не найден: служба не настроена. Запуск вручную от root:"
    say "  $BIN daemon"
    say "Автозапуск настройте средствами вашей init-системы. Если демон уже запущен"
    say "вручную, перезапустите его, чтобы он начал использовать новые файлы."
  fi
  check_gateway_tools

  # Успех: копии для отката больше не нужны (на ошибке их убирает cleanup).
  rm -rf "$prev" 2>/dev/null || true

  if running=$("$BIN" --version 2>&1); then
    label=$running
  else
    warn "$BIN не запускается ($running): подходит ли сборка этому процессору и ядру?"
    label=raycat
  fi
  say ""
  say "Готово: $label установлен."
  say "  настройки:  $CONFIG"
  say "  состояние:  $STATE_DIR"
  if have_systemd; then
    say "  журнал:     journalctl -u raycat -f"
  fi
  say "  команды:    sudo raycat status | nodes | tui (справка: raycat --help)"
  say "  обновление: повторите установку"
  say "  удаление:    curl -fsSL https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/install.sh | sudo sh -s -- --uninstall"
}

act() {
  if [ -n "$dry" ]; then
    say "  выполнить: $*"
  else
    "$@"
  fi
}

do_uninstall() {
  need_root
  if [ -n "$dry" ]; then
    say "План (--dry-run, система не изменена):"
  fi
  if have_systemd; then
    if [ -e "$UNIT" ] || systemctl cat raycat >/dev/null 2>&1; then
      act systemctl disable --now raycat || true
    fi
    act rm -f "$UNIT"
    act systemctl daemon-reload
  else
    say "systemd не найден: если демон запущен вручную, остановите его сами."
  fi
  # Правила перехвата живут в ядре и после аварийной остановки. Снимаем их до
  # удаления программы; команда идемпотентна и не требует xray или настроек.
  if [ -x "$BIN" ]; then
    act "$BIN" netfilter cleanup ||
      warn "правила перехвата могли остаться: проверьте nft list ruleset и ip rule"
  fi
  act rm -f "$BIN" "$XRAY" "$COMP_BASH" "$COMP_ZSH" "$COMP_FISH" "$MAN_PAGE" "$LICENSE_FILE"
  act rmdir /usr/libexec/raycat /usr/local/share/doc/raycat 2>/dev/null || true
  if [ -n "$purge" ]; then
    act rm -rf "$CONFIG_DIR" "$STATE_DIR"
    if [ -z "$dry" ]; then
      say "Настройки и состояние удалены; устройство для провайдера при новой установке создастся заново."
    fi
  elif [ -z "$dry" ]; then
    say "Настройки ($CONFIG_DIR) и состояние ($STATE_DIR) сохранены; удалить их тоже: --uninstall --purge."
  fi
  if [ -z "$dry" ]; then
    say "raycat удалён."
  fi
}

main() {
  exec </dev/null
  umask 022
  trap cleanup EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  parse_args "$@"
  if [ -n "$uninstall" ]; then
    do_uninstall
  else
    do_install
  fi
}

main "$@"
