#!/usr/bin/env bash
# Версия dev-выпуска для HEAD: следующая stable по коммитам с прошлой stable и «-dev.N»,
# N — номер запуска workflow (RUN_NUMBER). Результат — в $GITHUB_OUTPUT (по умолчанию stdout):
# version, tag, last_tag (прошлая stable), previous (прошлый dev-тег), skip.
# PINNED_VERSION=<X.Y.Z> — номер, зафиксированный в начале CI: если текущая следующая stable
# отличается (stable-тег появился во время проверок), skip=true и выпуск не публикуется.
set -euo pipefail

dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
run_number=${RUN_NUMBER:?не задан RUN_NUMBER}
[[ $run_number =~ ^[0-9]+$ ]] || {
  echo "ОШИБКА: RUN_NUMBER не число: $run_number" >&2
  exit 1
}

last_tag=$(bash "$dir/stable-tag.sh" HEAD)
current=$(bash "$dir/next-version.sh" HEAD)
next=$current
skip=false
if [ -n "${PINNED_VERSION:-}" ]; then
  [[ $PINNED_VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
    echo "ОШИБКА: PINNED_VERSION не вида X.Y.Z: $PINNED_VERSION" >&2
    exit 1
  }
  if [ "$PINNED_VERSION" != "$current" ]; then
    echo "ВНИМАНИЕ: следующая stable изменилась во время CI ($PINNED_VERSION -> $current), dev-выпуск не публикуется" >&2
    skip=true
  fi
  next=$PINNED_VERSION
fi
version="${next}-dev.${run_number}"
previous=$(git describe --tags --abbrev=0 --match 'v*-dev.*' HEAD 2>/dev/null || true)

echo "Прошлая stable: ${last_tag:-нет}; прошлая dev: ${previous:-нет}; версия: $version; пропуск: $skip" >&2
{
  echo "version=$version"
  echo "tag=v$version"
  echo "last_tag=$last_tag"
  echo "previous=$previous"
  echo "skip=$skip"
} >>"${GITHUB_OUTPUT:-/dev/stdout}"
