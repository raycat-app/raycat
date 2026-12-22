#!/usr/bin/env bash
# Ежедневная уборка репозитория: ветки закрытых PR ботов, старые артефакты и кэши.
# Запускается из maintenance.yml; локально можно с DRY=1.
#   REPO=<владелец/репозиторий> GH_TOKEN=... bash .github/maintenance.sh
set -euo pipefail

repo=${REPO:?не задан REPO}
: "${GH_TOKEN:?не задан GH_TOKEN}"
dry=${DRY:-0}
artifact_days=${ARTIFACT_DAYS:-14}
cache_days=${CACHE_DAYS:-14}

run() {
  if [ "$dry" = 1 ]; then
    printf 'dry-run:'
    printf ' %s' "$@"
    printf '\n'
  else
    "$@" >/dev/null
  fi
}

# Ветки ботов и Dependabot без открытого PR после закрытия или слияния.
branches=$(gh api --paginate "repos/$repo/branches?per_page=100" --jq '.[] | [.name, .protected] | @tsv')
while IFS=$'\t' read -r branch protected; do
  [ -n "$branch" ] || continue
  [ "$branch" = main ] && continue
  [ "$protected" = false ] || continue
  case $branch in
    bot/* | dependabot/*) ;;
    *) continue ;;
  esac
  open=$(gh pr list --repo "$repo" --head "$branch" --state open --json number --jq 'length')
  if [ "$open" = 0 ]; then
    echo "Удаляю ветку без открытого PR: $branch"
    run gh api -X DELETE "repos/$repo/git/refs/heads/$branch"
  fi
done <<<"$branches"

cutoff=$(( $(date -u +%s) - artifact_days * 86400 ))
# shellcheck disable=SC2016 # $cutoff раскрывает jq, а не оболочка
artifacts=$(gh api --paginate "repos/$repo/actions/artifacts?per_page=100" \
  --jq --argjson cutoff "$cutoff" '.artifacts[] | select((.created_at | fromdateiso8601) < $cutoff) | .id')
while IFS= read -r id; do
  [ -n "$id" ] || continue
  echo "Удаляю старый артефакт: $id"
  run gh api -X DELETE "repos/$repo/actions/artifacts/$id"
done <<<"$artifacts"

cutoff=$(( $(date -u +%s) - cache_days * 86400 ))
# shellcheck disable=SC2016 # $cutoff раскрывает jq, а не оболочка
caches=$(gh api --paginate "repos/$repo/actions/caches?per_page=100" \
  --jq --argjson cutoff "$cutoff" '.actions_caches[] | select((.last_accessed_at | fromdateiso8601) < $cutoff) | .id')
while IFS= read -r id; do
  [ -n "$id" ] || continue
  echo "Удаляю старый кэш: $id"
  run gh api -X DELETE "repos/$repo/actions/caches/$id"
done <<<"$caches"
