#!/usr/bin/env bash
# Продвижение образов dev-выпуска в stable: те же digest получают неизменяемые теги X.Y.Z
# и X.Y.Z-noaes, затем (после публикации GitHub Release) rolling-теги latest, X.Y и
# latest-noaes. Перед этим проверяется аттестация образов с закреплением исходников и
# workflow; теги ставит закреплённый crane (.github/release/crane.sh), без apt и skopeo.
#   REGISTRY=<реестр/имя> REPO=<владелец/репозиторий> DEV_VERSION=<версия dev> VERSION=<X.Y.Z>
#   SOURCE_DIGEST=<коммит dev> [SOURCE_REF=refs/heads/main] [SIGNER_DIGEST=<коммит>]
#   [DRY_RUN=true] promote-images.sh [immutable|rolling|all]
set -euo pipefail

dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$dir/lib.sh"

registry=${REGISTRY:?не задан REGISTRY}
repo=${REPO:?не задан REPO}
dev=${DEV_VERSION:?не задана DEV_VERSION}
version=${VERSION:?не задана VERSION}
source_digest=${SOURCE_DIGEST:?не задан SOURCE_DIGEST}
source_ref=${SOURCE_REF:-refs/heads/main}
signer_digest=${SIGNER_DIGEST:-$source_digest}
minor=${version%.*}
phase=${1:-all}
case $phase in
  immutable | rolling | all) ;;
  *) fail "неизвестная фаза $phase: допустимо immutable, rolling или all" ;;
esac

index=$(digest_of "$registry:$dev")
noaes=$(digest_of "$registry:$dev-noaes")
echo "dev $dev: список $index, noaes $noaes"

for digest in "$index" "$noaes"; do
  gh attestation verify "oci://$registry@$digest" \
    --repo "$repo" \
    --signer-workflow "$repo/.github/workflows/release-dev.yml" \
    --source-ref "$source_ref" \
    --source-digest "$source_digest" \
    --signer-digest "$signer_digest" \
    --deny-self-hosted-runners
done

if [ "${DRY_RUN:-false}" = true ]; then
  if [ "$phase" != rolling ]; then
    echo "Сухой прогон: $registry@$index получил бы неизменяемые теги $version и $version-noaes"
  fi
  if [ "$phase" != immutable ]; then
    echo "Сухой прогон: $registry@$index получил бы rolling-теги latest, $minor; $registry@$noaes — latest-noaes"
  fi
  exit 0
fi

if [ "$phase" != rolling ]; then
  for pair in "$version:$index" "$version-noaes:$noaes"; do
    tag=${pair%%:*}
    digest=${pair#*:}
    if have=$(digest_of "$registry:$tag" 2>/dev/null); then
      [ "$have" = "$digest" ] || fail "неизменяемый тег $tag уже указывает на $have, а не на $digest"
    else
      retag "$registry" "$digest" "$tag"
      [ "$(digest_of "$registry:$tag")" = "$digest" ] || fail "тег $tag указывает не на $digest"
    fi
  done
fi

if [ "$phase" != immutable ]; then
  REPO="$registry" INDEX="$index" NOAES="$noaes" ROLLING=latest MINOR_TAG="$minor" \
    INSECURE_REGISTRY="${INSECURE_REGISTRY:-}" bash "$dir/rolling-tags.sh"
fi
