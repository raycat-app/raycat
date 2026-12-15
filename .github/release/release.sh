#!/usr/bin/env bash
# Порядок stable-выпуска без гонки: сначала черновик со всеми файлами и проверкой их digest,
# затем внешние изменения (образы и аттестации), затем публикация. Повторный запуск безопасен:
# черновик обновляется и перезаливается в том же коммите, опубликованный выпуск не меняется,
# публикация повторяется без ошибки. Если существующий черновик или тег указывает на другой
# коммит, операция падает, а не перезаписывает чужие файлы. Ошибки называют файл или состояние
# выпуска.
#   release.sh draft <тег> <коммит> <заметки> <каталог файлов: архивы, SHA256SUMS, *.spdx.json>
#   release.sh verify <тег> <коммит> <каталог файлов>
#   release.sh publish <тег>
set -euo pipefail

dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$dir/lib.sh"

op=${1:?не указана операция: draft, verify или publish}

asset_files() {
  local assets=$1
  [ -d "$assets" ] || fail "нет каталога файлов выпуска: $assets"
  find "$assets" -maxdepth 1 -type f \( -name '*.tar.gz' -o -name SHA256SUMS -o -name '*.spdx.json' \) -print | LC_ALL=C sort
}

same_commit() {
  local got=$1 want=$2 resolved
  if [[ "$want" =~ ^[0-9a-fA-F]{40}$ ]]; then
    :
  else
    resolved=$(git rev-parse --verify --quiet "${want}^{commit}" 2>/dev/null) || return 1
    want=$resolved
  fi
  if [[ "$got" =~ ^[0-9a-fA-F]{40}$ ]]; then
    [ "${got,,}" = "${want,,}" ]
    return
  fi
  resolved=$(git rev-parse --verify --quiet "${got}^{commit}" 2>/dev/null) || return 1
  [ "${resolved,,}" = "${want,,}" ]
}

check_release_target() {
  local tag=$1 sha=$2 target tag_name local_tag
  target=$(gh release view "$tag" --json targetCommitish --jq .targetCommitish) ||
    fail "не удалось прочитать коммит выпуска $tag"
  same_commit "$target" "$sha" || fail "выпуск $tag указывает на коммит $target, а не на $sha"
  tag_name=$(gh release view "$tag" --json tagName --jq .tagName) ||
    fail "не удалось прочитать тег выпуска $tag"
  [ "$tag_name" = "$tag" ] || fail "выпуск $tag имеет тег $tag_name, а не $tag"
  if local_tag=$(git rev-parse --verify --quiet "refs/tags/$tag^{commit}" 2>/dev/null); then
    same_commit "$local_tag" "$sha" || fail "тег $tag указывает на коммит $local_tag, а не на $sha"
  fi
}

draft() {
  local tag=$2 sha=$3 notes=$4 assets=$5
  [ -f "$notes" ] || fail "нет файла заметок: $notes"
  local -a files
  mapfile -t files < <(asset_files "$assets")
  [ "${#files[@]}" -gt 0 ] || fail "в $assets нет файлов выпуска"
  if gh release view "$tag" >/dev/null 2>&1; then
    local state
    state=$(gh release view "$tag" --json isDraft --jq .isDraft)
    if [ "$state" != true ]; then
      echo "выпуск $tag уже опубликован: черновик и файлы не меняются"
      return 0
    fi
    check_release_target "$tag" "$sha"
    gh release edit "$tag" --title "$tag" --notes-file "$notes"
    gh release upload "$tag" "${files[@]}" --clobber
    echo "черновик $tag обновлён: ${#files[@]} файлов"
  else
    gh release create "$tag" "${files[@]}" --draft --target "$sha" --title "$tag" --notes-file "$notes"
    echo "черновик $tag создан: ${#files[@]} файлов"
  fi
}

verify() {
  local tag=$2 sha=$3 assets=$4
  local -a files
  mapfile -t files < <(asset_files "$assets")
  [ "${#files[@]}" -gt 0 ] || fail "в $assets нет файлов выпуска"
  check_release_target "$tag" "$sha"
  local listing
  listing=$(mktemp)
  gh release view "$tag" --json assets --jq '.assets[] | [.name, (.digest // ""), (.size | tostring)] | @tsv' >"$listing" ||
    fail "не удалось прочитать файлы выпуска $tag"
  local file name sum size line digest actual_size
  local -a names=()
  for file in "${files[@]}"; do
    name=$(basename "$file")
    names+=("$name")
    sum=$(sha256sum "$file" | cut -d' ' -f1)
    size=$(stat -c %s "$file")
    line=$(awk -F '\t' -v n="$name" '$1 == n' "$listing")
    [ -n "$line" ] || fail "в выпуске $tag нет файла $name"
    digest=$(printf '%s\n' "$line" | cut -f2)
    actual_size=$(printf '%s\n' "$line" | cut -f3)
    if [ -n "$digest" ]; then
      [ "$digest" = "sha256:$sum" ] || fail "digest $name в выпуске $tag не совпал: $digest, ожидался sha256:$sum"
    else
      [ "$actual_size" = "$size" ] || fail "размер $name в выпуске $tag не совпал: $actual_size, ожидался $size"
    fi
  done
  local name extra
  while IFS=$'\t' read -r name _; do
    [ -n "$name" ] || continue
    extra=1
    for file in "${names[@]}"; do
      if [ "$file" = "$name" ]; then
        extra=
        break
      fi
    done
    [ -z "$extra" ] || fail "в выпуске $tag лишний файл: $name"
  done <"$listing"
  rm -f "$listing"
  echo "файлы выпуска $tag совпали: ${#files[@]}"
}

publish() {
  local tag=$2 state
  state=$(gh release view "$tag" --json isDraft --jq .isDraft) ||
    fail "нет выпуска $tag"
  if [ "$state" = true ]; then
    gh release edit "$tag" --draft=false --latest
    echo "выпуск $tag опубликован"
  else
    echo "выпуск $tag уже опубликован"
  fi
  state=$(gh release view "$tag" --json isDraft --jq .isDraft)
  [ "$state" = false ] || fail "выпуск $tag остался черновиком"
}

case $op in
  draft) draft "$@" ;;
  verify) verify "$@" ;;
  publish) publish "$@" ;;
  *) fail "неизвестная операция: $op (draft, verify или publish)" ;;
esac
