# shellcheck shell=bash
# Общие функции скриптов выпуска; подключается через source.

# shellcheck disable=SC2034
ARCHIVE_SUFFIXES=(
  x86_64-linux-musl
  aarch64-linux-musl
  aarch64-linux-musl-noaes
  armv7-linux-musleabihf
  armv7-linux-musleabihf-noaes
)

fail() {
  echo "ОШИБКА: $*" >&2
  exit 1
}

# pack <каталог> <имя> <файл .tar.gz>: воспроизводимый архив каталога <имя> из <каталога>.
# Порядок, владелец и время заданы, поэтому один набор файлов даёт одни и те же байты.
pack() {
  [ -n "${SOURCE_DATE_EPOCH:-}" ] || fail "SOURCE_DATE_EPOCH не задан"
  LC_ALL=C tar --sort=name --owner=0 --group=0 --numeric-owner --format=gnu \
    --mtime="@${SOURCE_DATE_EPOCH}" -C "$1" -cf - "$2" | gzip -n -9 >"$3"
}

# fingerprint <каталог>: хэши и права всех файлов каталога для сравнения содержимого.
fingerprint() {
  (
    cd "$1" || exit 1
    find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum
    find . -printf '%m %y %p\n' | LC_ALL=C sort
  )
}

# digest_of <образ>: digest манифеста по тегу или ссылке; ошибка, если образ не прочитан.
digest_of() {
  local digest
  if ! digest=$(set -o pipefail; docker buildx imagetools inspect --raw "$1" | sha256sum | cut -d' ' -f1); then
    return 1
  fi
  printf 'sha256:%s\n' "$digest"
}

# write_sha256sums <каталог>: SHA256SUMS для архивов raycat-*.tar.gz и *.spdx.json.
write_sha256sums() {
  local dir=$1
  (
    cd "$dir" || exit 1
    local files
    files=$(find . -maxdepth 1 -type f \( -name 'raycat-*.tar.gz' -o -name '*.spdx.json' \) -printf '%f\n' | LC_ALL=C sort)
    [ -n "$files" ] || fail "в $dir нет файлов для SHA256SUMS"
    printf '%s\n' "$files" | while IFS= read -r f; do sha256sum "$f"; done > SHA256SUMS
  )
}

# retag <репозиторий> <digest> <тег>...: новые теги на тот же манифест без изменения digest.
# crane tag ставит тег на существующий манифест, поэтому digest не меняется (imagetools create
# заворачивает одиночный образ в новый список). crane ставит .github/release/crane.sh.
retag() {
  local repo=$1 digest=$2 tag
  shift 2
  local args=()
  if [ "${INSECURE_REGISTRY:-}" = true ]; then
    args+=(--insecure)
  fi
  for tag in "$@"; do
    crane tag "${args[@]}" "$repo@$digest" "$tag"
  done
}
