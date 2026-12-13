#!/usr/bin/env bash
# Ставит закреплённый crane (google/go-containerregistry) в PATH последующих шагов задачи:
# реестр не требует apt и пакетов из дистрибутива в привилегированных release-задачах.
# Версия и sha256 закреплены; при несовпадении суммы скрипт падает до установки.
#   bash .github/release/crane.sh
# Для тестов: CRANE_UNAME_M подменяет `uname -m`.
set -euo pipefail

version=0.22.1
machine=${CRANE_UNAME_M:-$(uname -m)}
case $machine in
  x86_64 | amd64)
    arch=x86_64
    sha256=0ab7a1d6932a213aed964ce97666c3077fe691c8606413674a8b3e0b9ec4cda0
    ;;
  aarch64 | arm64)
    arch=arm64
    sha256=898c0cff975f898a33e8c4580bdafb0e7c02c7faa33374e946762f97c4ab7110
    ;;
  *)
    echo "ОШИБКА: для $machine нет закреплённого crane" >&2
    exit 1
    ;;
esac

url=https://github.com/google/go-containerregistry/releases/download/v${version}/go-containerregistry_Linux_${arch}.tar.gz
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

curl -fsSL --retry 5 --retry-all-errors --proto '=https' --proto-redir '=https' -o "$tmp/crane.tar.gz" "$url"
echo "$sha256  $tmp/crane.tar.gz" | sha256sum -c -
tar -xzf "$tmp/crane.tar.gz" -C "$tmp" crane

bin=${RUNNER_TEMP:-/tmp}/raycat-bin
mkdir -p "$bin"
install -m 755 "$tmp/crane" "$bin/crane"
if [ -n "${GITHUB_PATH:-}" ]; then
  printf '%s\n' "$bin" >> "$GITHUB_PATH"
fi
export PATH="$bin:$PATH"
crane version
