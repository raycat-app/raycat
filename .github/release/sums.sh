#!/usr/bin/env bash
# Пересобирает SHA256SUMS в каталоге выпуска: архивы raycat-*.tar.gz и SBOM *.spdx.json.
#   sums.sh <каталог>
set -euo pipefail

dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$dir/lib.sh"

write_sha256sums "${1:?не указан каталог}"
