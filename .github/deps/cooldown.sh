#!/usr/bin/env bash
# Версия для точечного обновления с выдержкой: обычные исправления берут только версию не моложе
# COOLDOWN_DAYS дней, security-fix (уязвимость или небезопасный код) — самую новую. Кандидаты
# только стабильные (X.Y.Z), не отозванные и новее текущей версии.
#   cooldown.sh <текущая версия> <security true|false> <JSON ответа crates.io>
# Печатает выбранную версию или ничего, если подходящей нет.
# Для тестов: COOLDOWN_DAYS (по умолчанию 7), COOLDOWN_NOW (секунды, по умолчанию сейчас).
set -euo pipefail

current=${1:?не указана текущая версия}
security=${2:?не указан признак security-fix}
file=${3:?не указан JSON crates.io}

fail() {
  echo "ОШИБКА: $*" >&2
  exit 1
}

[ -f "$file" ] || fail "нет файла версий: $file"
case $security in
  true | false) ;;
  *) fail "security должен быть true или false: $security" ;;
esac

days=${COOLDOWN_DAYS:-7}
now=${COOLDOWN_NOW:-$(date -u +%s)}
[[ $days =~ ^[0-9]+$ ]] || fail "COOLDOWN_DAYS не число: $days"
[[ $now =~ ^[0-9]+$ ]] || fail "COOLDOWN_NOW не число секунд: $now"
cutoff=$((now - days * 86400))

newer() {
  [ "$1" != "$2" ] && [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | tail -n 1)" = "$1" ]
}

best=
while IFS=$'\t' read -r num created yanked; do
  [[ $num =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || continue
  [ "$yanked" = false ] || continue
  newer "$num" "$current" || continue
  if [ "$security" != true ]; then
    published=$(date -u -d "$created" +%s 2>/dev/null) || fail "дата публикации $num не разобрана: $created"
    [ "$published" -le "$cutoff" ] || continue
  fi
  if [ -z "$best" ] || newer "$num" "$best"; then
    best=$num
  fi
done < <(jq -r '.versions[] | [.num, .created_at, (.yanked | tostring)] | @tsv' "$file")

printf '%s' "$best"
