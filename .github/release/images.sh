#!/usr/bin/env bash
# Публикация образов выпуска из образов CI без пересборки.
#   REPO=<реестр/имя> VERSION=<версия> ROLLING=dev [MINOR_TAG=X.Y] [DEFER_ROLLING=true]
#   IMAGES=<каталог image-*.tar.gz> OUT=<файл> images.sh
# Тегает: <версия> (список amd64+arm64) и <версия>-noaes (только arm64), а также <ROLLING>,
# <ROLLING>-noaes и MINOR_TAG, если DEFER_ROLLING не true. С DEFER_ROLLING=true rolling-теги
# переключает отдельный шаг после аттестаций и публикации выпуска.
# Служебные теги <версия>-amd64 и <версия>-arm64 нужны для сборки списка и остаются в реестре.
# В OUT пишутся строки index=, amd64=, arm64=, noaes= с digest.
set -euo pipefail

dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$dir/lib.sh"

repo=${REPO:?не задан REPO}
version=${VERSION:?не задан VERSION}
rolling=${ROLLING:?не задан ROLLING}
images=${IMAGES:?не задан IMAGES}
out=${OUT:?не задан OUT}

push_image() {
  gunzip -c "$images/$1" | docker load
  docker tag raycat:ci "$repo:$2"
  attempt=1
  while ! docker push "$repo:$2"; do
    if [ "$attempt" -ge 4 ]; then
      fail "не удалось опубликовать $repo:$2 после $attempt попыток"
    fi
    echo "повтор публикации $repo:$2 ($attempt/4)" >&2
    sleep $((attempt * 5))
    attempt=$((attempt + 1))
  done
  docker rmi "$repo:$2" raycat:ci
}

push_image image-amd64.tar.gz "$version-amd64"
push_image image-arm64.tar.gz "$version-arm64"
docker buildx imagetools create --tag "$repo:$version" "$repo:$version-amd64" "$repo:$version-arm64"
index=$(digest_of "$repo:$version")

push_image image-arm64-noaes.tar.gz "$version-noaes"
noaes=$(digest_of "$repo:$version-noaes")

amd64=$(docker buildx imagetools inspect --raw "$repo:$version" \
  | jq -r '[.manifests[] | select(.platform.architecture == "amd64") | .digest] | first // empty')
arm64=$(docker buildx imagetools inspect --raw "$repo:$version" \
  | jq -r '[.manifests[] | select(.platform.architecture == "arm64") | .digest] | first // empty')

[ -n "$amd64" ] || fail "в списке образов нет amd64"
[ -n "$arm64" ] || fail "в списке образов нет arm64"

if [ "${DEFER_ROLLING:-false}" != true ]; then
  retag "$repo" "$index" "$rolling"
  [ "$(digest_of "$repo:$rolling")" = "$index" ] || fail "тег $rolling не указывает на $version"
  retag "$repo" "$noaes" "$rolling-noaes"
  [ "$(digest_of "$repo:$rolling-noaes")" = "$noaes" ] || fail "тег $rolling-noaes не указывает на $version-noaes"
  if [ -n "${MINOR_TAG:-}" ]; then
    retag "$repo" "$index" "$MINOR_TAG"
    [ "$(digest_of "$repo:$MINOR_TAG")" = "$index" ] || fail "тег $MINOR_TAG указывает не на $index"
  fi
fi

{
  echo "index=$index"
  echo "amd64=$amd64"
  echo "arm64=$arm64"
  echo "noaes=$noaes"
} >>"$out"
cat "$out"
