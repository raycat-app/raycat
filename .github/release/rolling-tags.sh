#!/usr/bin/env bash
# Переключает rolling-теги образа на уже опубликованный digest: latest и X.Y
# (и latest-noaes). Неизменяемые теги версии не трогает.
#   REPO=<реестр/имя> INDEX=<digest> NOAES=<digest> ROLLING=latest [MINOR_TAG=X.Y]
#   [INSECURE_REGISTRY=true] rolling-tags.sh
set -euo pipefail

dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$dir/lib.sh"

repo=${REPO:?не задан REPO}
index=${INDEX:?не задан INDEX}
noaes=${NOAES:?не задан NOAES}
rolling=${ROLLING:?не задан ROLLING}
if [ -n "${MINOR_TAG:-}" ]; then
  rolling_tags=("$rolling" "$MINOR_TAG")
else
  rolling_tags=("$rolling")
fi

retag "$repo" "$index" "${rolling_tags[@]}"
for tag in "${rolling_tags[@]}"; do
  [ "$(digest_of "$repo:$tag")" = "$index" ] || fail "тег $tag указывает не на $index"
done

retag "$repo" "$noaes" "$rolling-noaes"
[ "$(digest_of "$repo:$rolling-noaes")" = "$noaes" ] || fail "тег $rolling-noaes указывает не на $noaes"

echo "rolling-теги $(printf '%s, ' "${rolling_tags[@]}" | sed 's/, $//') и $rolling-noaes указывают на $index и $noaes"
