#!/usr/bin/env bash
# Проверка скачанных ресурсов выпуска (dev или stable): набор файлов, SHA256SUMS и аттестации.
# SBOM необязателен: в выпусках до его добавления его нет, а если он есть — только полным набором.
# Аттестация проверяется у того workflow, который выпускает эту версию, с закреплением
# ветки и только github-hosted раннеров. Для dev-выпуска дополнительно закрепляются коммит
# исходников и коммит workflow (он совпадает с тегом). Stable-выпуск workflow собирает на
# main из чужой dev-сборки, поэтому тег stable указывает на коммит dev, а не на коммит
# workflow, и пины коммитов к stable не применяются.
#   REPO=<владелец/репозиторий> SOURCE_DIGEST=<коммит> [SOURCE_REF=refs/heads/main]
#   [SIGNER_DIGEST=<коммит>] [SKIP_ATTESTATION=1] verify-dev.sh <каталог> <версия>
set -euo pipefail

dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$dir/lib.sh"

assets=${1:?не указан каталог ресурсов}
version=${2:?не указана версия}
case $version in
  *-dev.*) signer=release-dev.yml ;;
  *) signer=release-stable.yml ;;
esac

sboms=()
for arch in amd64 arm64 arm64-noaes; do
  name="sbom-${version}-${arch}.spdx.json"
  if [ -f "$assets/$name" ]; then
    sboms+=("$name")
  fi
done
case ${#sboms[@]} in
  0) ;;
  3) ;;
  *) fail "неполный набор SBOM в $assets: нужно 0 или 3 файла sbom-${version}-*.spdx.json" ;;
esac

expected=$({
  echo SHA256SUMS
  for suffix in "${ARCHIVE_SUFFIXES[@]}"; do
    echo "raycat-${version}-${suffix}.tar.gz"
  done
  if [ ${#sboms[@]} -gt 0 ]; then
    printf '%s\n' "${sboms[@]}"
  fi
} | LC_ALL=C sort)
actual=$(find "$assets" -mindepth 1 -maxdepth 1 -printf '%f\n' | LC_ALL=C sort)
[ "$expected" = "$actual" ] || fail "набор файлов dev-выпуска отличается от ожидаемого:
$actual"

sums_files=$(find "$assets" -mindepth 1 -maxdepth 1 -type f \( -name 'raycat-*.tar.gz' -o -name '*.spdx.json' \) -printf '%f\n' | LC_ALL=C sort)
listed=$(awk '{ f = $2; sub(/^\*/, "", f); print f }' "$assets/SHA256SUMS" | LC_ALL=C sort)
[ "$listed" = "$sums_files" ] || fail "SHA256SUMS в $assets не совпадает с файлами выпуска:
$listed"

(cd "$assets" && sha256sum -c SHA256SUMS)

if [ -z "${SKIP_ATTESTATION:-}" ]; then
  repo=${REPO:?не задан REPO}
  source_ref=${SOURCE_REF:-refs/heads/main}
  verify_args=(
    --repo "$repo"
    --signer-workflow "$repo/.github/workflows/$signer"
    --source-ref "$source_ref"
    --deny-self-hosted-runners
  )
  if [ "$signer" = release-dev.yml ]; then
    source_digest=${SOURCE_DIGEST:?не задан SOURCE_DIGEST}
    signer_digest=${SIGNER_DIGEST:-$source_digest}
    verify_args+=(--source-digest "$source_digest" --signer-digest "$signer_digest")
  fi
  files=()
  for suffix in "${ARCHIVE_SUFFIXES[@]}"; do
    files+=("$assets/raycat-${version}-${suffix}.tar.gz")
  done
  for sbom in "${sboms[@]}"; do
    files+=("$assets/$sbom")
  done
  for file in "${files[@]}"; do
    gh attestation verify "$file" "${verify_args[@]}"
  done
fi
