#!/usr/bin/env bash
# Тесты логики выпуска на выдуманных данных: версии, классификация и решение о продвижении,
# заметки, сборка и пересборка архивов, работа с git, теги образов через crane и порядок
# выпуска (черновик → проверка файлов → публикация). Запуск: bash .github/release/test.sh
set -uo pipefail

dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$dir/lib.sh"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

check() {
  if [ "$2" = "$3" ]; then
    echo "ok    $1"
  else
    echo "FAIL  $1"
    echo "  ожидалось: $2"
    echo "  получено:  $3"
    failures=$((failures + 1))
  fi
}

contains() {
  case $1 in
    *"$2"*) echo yes ;;
    *) echo no ;;
  esac
}

# Версии

version() {
  printf '%s\n' "$2" | bash "$dir/version.sh" "$1"
}

check "версия: feat поднимает minor" 0.1.0 "$(version 0.0.0 '{"subject":"feat: возможность"}')"
check "версия: fix поднимает patch" 0.0.1 "$(version 0.0.0 '{"subject":"fix: ошибка"}')"
check "версия: feat сильнее fix" 0.4.0 "$(version 0.3.1 $'{"subject":"fix: а"}\n{"subject":"feat(x): б"}')"
check "версия: до 1.0 breaking поднимает minor" 0.4.0 "$(version 0.3.1 '{"subject":"feat!: слом"}')"
check "версия: minor с двумя цифрами" 0.10.0 "$(version 0.9.9 '{"subject":"feat: а"}')"
check "версия: с 1.0 breaking в футере поднимает major" 2.0.0 "$(version 1.2.3 '{"subject":"fix: а","breaking":true}')"
check "версия: с 1.0 feat поднимает minor" 1.3.0 "$(version 1.2.3 '{"subject":"feat: а"}')"
check "версия: прочее поднимает patch" 1.2.4 "$(version 1.2.3 '{"subject":"docs: а"}')"
check "версия: без коммитов patch" 1.2.4 "$(version 1.2.3 '')"
if bash "$dir/version.sh" abc </dev/null >/dev/null 2>&1; then
  check "версия: неверная база отклоняется" error ok
else
  check "версия: неверная база отклоняется" error error
fi

# Решение о продвижении

DAY=86400
NOW=1000000
SRC='["crates/raycat/src/main.rs"]'
EMU='["crates/emulation/profiles/happ.toml"]'

cm() {
  jq -cn --arg sha "$1" --arg subject "$2" --argjson files "$3" --argjson labels "${4:-[]}" --argjson breaking "${5:-false}" \
    '{sha: $sha, subject: $subject, files: $files, labels: $labels, breaking: $breaking}'
}

bd() {
  jq -cn --arg tag "$1" --arg sha "$2" --argjson at "$((NOW - $3))" '{tag: $tag, sha: $sha, published_at: $at}'
}

plan() {
  bash "$dir/plan.sh" --commits "$work/commits.jsonl" --builds "$work/builds.jsonl" --now "$NOW" "$@"
}

summary() {
  jq -r '"\(.promote) \(.tag) \(.version)"'
}

{
  cm c1 "feat: возможность" "$SRC"
  cm c2 "fix(emulation): профиль" "$EMU"
} >"$work/commits.jsonl"
{
  bd v0.2.0-dev.1 c1 $((4 * DAY))
  bd v0.2.0-dev.2 c2 $((2 * 3600))
} >"$work/builds.jsonl"
check "auto: свежая эмуляция ждёт, берётся прошлая сборка" "true v0.2.0-dev.1 0.2.0" "$(plan --last 0.1.0 | summary)"

{
  bd v0.2.0-dev.1 c1 $((4 * DAY))
  bd v0.2.0-dev.2 c2 $((25 * 3600))
} >"$work/builds.jsonl"
check "auto: эмуляция выдержана за 24 часа" "true v0.2.0-dev.2 0.2.0" "$(plan --last 0.1.0 | summary)"
check "стоп-релиз останавливает продвижение" false "$(plan --last 0.1.0 --stop | jq -r .promote)"
check "стоп-релиз останавливает и ручной запуск" false "$(plan --last 0.1.0 --stop --mode manual --requested v0.2.0-dev.2 --ignore-wait | jq -r .promote)"

{
  cm c1 "feat: возможность" "$SRC"
  cm c2 "fix: ошибка" "$SRC"
} >"$work/commits.jsonl"
{
  bd v0.2.0-dev.1 c1 $((4 * DAY))
  bd v0.2.0-dev.2 c2 $((2 * DAY))
} >"$work/builds.jsonl"
check "auto: код ждёт 3 суток" "true v0.2.0-dev.1 0.2.0" "$(plan --last 0.1.0 | summary)"

{
  bd v0.2.0-dev.2 c2 $((4 * DAY))
} >"$work/builds.jsonl"
check "auto: срок считается от первой сборки с изменением" "true v0.2.0-dev.2 0.2.0" "$(plan --last 0.1.0 | summary)"

{
  cm c1 "feat: возможность" "$SRC"
  cm c2 "fix: ошибка" "$SRC"
  cm c3 "fix: ещё ошибка" "$SRC"
} >"$work/commits.jsonl"
check "auto: коммит без сборки не мешает" 3 "$(plan --last 0.1.0 | jq -r '.entries | length')"
check "auto: коммит без сборки не входит в выпуск" "true v0.2.0-dev.2 0.2.0" "$(plan --last 0.1.0 | summary)"

: >"$work/builds.jsonl"
check "auto: без dev-сборок продвигать нечего" false "$(plan --last 0.1.0 | jq -r .promote)"

{
  cm c1 "feat: возможность" "$SRC"
  cm c2 "fix: ошибка" '[".github/versions.toml"]'
} >"$work/commits.jsonl"
{
  bd v0.2.0-dev.1 c1 $((4 * DAY))
  bd v0.2.0-dev.2 c2 60
} >"$work/builds.jsonl"
check "auto: смена версии xray не ждёт, сразу в stable" "true v0.2.0-dev.2 0.2.0" "$(plan --last 0.1.0 | summary)"
{
  bd v0.2.0-dev.1 c1 $((4 * DAY))
  bd v0.2.0-dev.2 c2 $((25 * 3600))
} >"$work/builds.jsonl"
check "auto: смена версии xray продвигается и с возрастом сборки больше суток" "true v0.2.0-dev.2 0.2.0" "$(plan --last 0.1.0 | summary)"
{
  cm c1 "chore: версия xray" '[".github/versions.toml"]'
  cm c2 "chore: версия и код" '[".github/versions.toml","crates/raycat/src/main.rs"]'
} >"$work/commits.jsonl"
check "классы: версия xray отдельно, а с кодом — код" "xray,code" "$(plan --last 0.1.0 | jq -r '[.entries[].category] | join(",")')"
check "сроки: версия xray 0 ч, с кодом 72 ч" "0,72" "$(plan --last 0.1.0 | jq -r '[.entries[].wait / 3600] | join(",")')"

{
  cm c1 "feat: возможность" "$SRC"
  cm c2 "fix: профиль и код" '["crates/emulation/profiles/happ.toml","crates/raycat/src/main.rs"]'
} >"$work/commits.jsonl"
check "auto: эмуляция вместе с кодом ждёт 3 суток" "true v0.2.0-dev.1 0.2.0" "$(plan --last 0.1.0 | summary)"

{
  cm c1 "feat!: слом совместимости" "$SRC"
} >"$work/commits.jsonl"
{
  bd v0.2.0-dev.1 c1 $((4 * DAY))
} >"$work/builds.jsonl"
check "auto: breaking только вручную" false "$(plan --last 0.1.0 | jq -r .promote)"
check "auto: причина названа" yes "$(contains "$(plan --last 0.1.0 | jq -r .reason)" "только вручную")"
check "ручной запуск: breaking до 1.0 даёт minor" "true v0.2.0-dev.1 0.2.0" "$(plan --last 0.1.0 --mode manual --requested v0.2.0-dev.1 | summary)"
check "ручной запуск: нет такой сборки" false "$(plan --last 0.1.0 --mode manual --requested v9.9.9-dev.9 | jq -r .promote)"

{
  bd v0.2.0-dev.1 c1 3600
} >"$work/builds.jsonl"
check "ручной запуск: срок соблюдается" false "$(plan --last 0.1.0 --mode manual --requested v0.2.0-dev.1 | jq -r .promote)"
check "ручной запуск: срок можно игнорировать" "true v0.2.0-dev.1 0.2.0" "$(plan --last 0.1.0 --mode manual --requested v0.2.0-dev.1 --ignore-wait | summary)"

{
  bd v2.0.0-dev.1 c1 3600
} >"$work/builds.jsonl"
check "мажорная версия: breaking с 1.0, вручную" "true v2.0.0-dev.1 2.0.0" "$(plan --last 1.0.0 --mode manual --requested v2.0.0-dev.1 --ignore-wait | summary)"
check "мажорная версия: автоматически нельзя" false "$(plan --last 1.0.0 | jq -r .promote)"

{
  cm c1 "refactor: переработка" "$SRC"
  cm c2 "fix: закрыта уязвимость" "$SRC" '["безопасность"]'
  cm c3 "feat: возможность" "$SRC"
} >"$work/commits.jsonl"
{
  bd v0.1.1-dev.1 c1 3600
  bd v0.1.1-dev.2 c2 3000
  bd v0.2.0-dev.3 c3 600
} >"$work/builds.jsonl"
check "hotfix: уходит сразу, без последующих изменений" "true v0.1.1-dev.2 0.1.1" "$(plan --last 0.1.0 | summary)"

{
  cm c1 "refactor: переработка" "$SRC"
  cm c2 "fix: ошибка" "$SRC"
} >"$work/commits.jsonl"
{
  bd v0.1.1-dev.1 c1 3600
  bd v0.1.1-dev.2 c2 3000
} >"$work/builds.jsonl"
check "hotfix: без метки не срочный" false "$(plan --last 0.1.0 | jq -r .promote)"

{
  cm c1 "refactor: переработка" "$SRC"
  cm c2 "docs: описание уязвимости" "$SRC" '["безопасность"]'
} >"$work/commits.jsonl"
check "hotfix: нужен заголовок fix" false "$(plan --last 0.1.0 | jq -r .promote)"

{
  cm c1 "feat!: слом" "$SRC" '[]' true
  cm c2 "fix: закрыта уязвимость" "$SRC" '["безопасность"]'
} >"$work/commits.jsonl"
check "hotfix не обходит breaking" false "$(plan --last 0.1.0 | jq -r .promote)"

: >"$work/commits.jsonl"
check "нет изменений: продвигать нечего" false "$(plan --last 0.1.0 | jq -r .promote)"

{
  cm c1 "chore: служебное" '[".github/versions.toml"]'
  cm c2 "fix: профиль" "$EMU"
  cm c3 "fix: профиль и захват" '["crates/emulation/profiles/a.toml","crates/emulation/captures/a.http"]'
  cm c4 "fix: профиль и код" '["crates/emulation/profiles/a.toml","crates/raycat/src/main.rs"]'
  cm c5 "chore: пустой коммит" '[]'
  cm c6 "feat!: слом" "$SRC"
  cm c7 "fix: уязвимость" "$SRC" '["безопасность"]'
  cm c8 "chore: конфиг" "$SRC" '[]' true
} >"$work/commits.jsonl"
check "классы коммитов" "xray,emulation,emulation,code,code,breaking,hotfix,breaking" "$(plan --last 0.1.0 | jq -r '[.entries[].category] | join(",")')"
check "сроки коммитов, ч" "0,24,24,72,72,72,0,72" "$(plan --last 0.1.0 | jq -r '[.entries[].wait / 3600] | join(",")')"

{
  cm c1 "feat: возможность" "$SRC"
  cm c2 "chore: подсети РФ" '["crates/routing/data/ru-ipv4.txt"]'
} >"$work/commits.jsonl"
check "классы: подсети РФ отдельно" "code,data" "$(plan --last 0.1.0 | jq -r '[.entries[].category] | join(",")')"
check "сроки: подсети РФ 24 ч" "72,24" "$(plan --last 0.1.0 | jq -r '[.entries[].wait / 3600] | join(",")')"
{
  bd v0.2.0-dev.1 c1 $((4 * DAY))
  bd v0.2.0-dev.2 c2 $((2 * 3600))
} >"$work/builds.jsonl"
check "auto: подсети РФ ждут сутки" "true v0.2.0-dev.1 0.2.0" "$(plan --last 0.1.0 | summary)"
{
  bd v0.2.0-dev.1 c1 $((4 * DAY))
  bd v0.2.0-dev.2 c2 $((25 * 3600))
} >"$work/builds.jsonl"
check "auto: подсети РФ продвигаются через сутки" "true v0.2.0-dev.2 0.2.0" "$(plan --last 0.1.0 | summary)"

# Заметки

{
  cm c1 "feat(gateway): шлюз для LAN (#5)" "$SRC"
  cm c2 "fix: утечка DNS & кэш (#6)" "$SRC"
  cm c3 "chore(deps): обновить serde с 1.0.1 до 1.0.2 (#9)" "$SRC"
  cm c4 "feat: второй вариант (#7)" "$SRC"
  cm c5 "feat!: слом (#10)" "$SRC"
  cm c6 "Слитый коммит без типа" "$SRC"
} >"$work/commits.jsonl"
notes=$(bash "$dir/notes.sh" <"$work/commits.jsonl")
check "заметки: группа новых возможностей" yes "$(contains "$notes" "### Новое")"
check "заметки: область перед описанием" yes "$(contains "$notes" "- gateway: шлюз для LAN (#5)")"
check "заметки: новые выше старых" "- второй вариант (#7)" "$(grep -A4 '### Новое' <<<"$notes" | sed -n 3p)"
check "заметки: исправления" yes "$(contains "$notes" "- утечка DNS & кэш (#6)")"
check "заметки: несовместимые изменения" yes "$(contains "$notes" "### Несовместимые изменения")"
check "заметки: служебное" yes "$(contains "$notes" "- deps: обновить serde с 1.0.1 до 1.0.2 (#9)")"
check "заметки: заголовок без типа остаётся" yes "$(contains "$notes" "- Слитый коммит без типа")"
check "заметки: тип коммита не торчит" no "$(contains "$notes" "feat:")"

dev_notes=$(printf '%s\n' "$notes" | bash "$dir/make-notes.sh" dev 0.2.0-dev.7 raycat-app/raycat v0.1.0)
check "заметки dev: образ" yes "$(contains "$dev_notes" "docker pull ghcr.io/raycat-app/raycat:0.2.0-dev.7")"
check "заметки dev: с какого тега" yes "$(contains "$dev_notes" "<summary><h2>Изменения с v0.1.0</h2></summary>")"
check "заметки dev: изменения раскрыты" yes "$(contains "$dev_notes" "<details open>")"
check "заметки dev: группа свёрнута с числом пунктов" yes "$(contains "$dev_notes" "<summary><h3>Новое · 2</h3></summary>")"
check "заметки dev: служебное с числом пунктов" yes "$(contains "$dev_notes" "<summary><h3>Служебное · 2</h3></summary>")"
check "заметки dev: заголовков групп не осталось" no "$(contains "$dev_notes" "### ")"
check "заметки dev: блоки закрыты" "$(grep -c "<details" <<<"$dev_notes")" "$(grep -c "</details>" <<<"$dev_notes")"
check "заметки dev: проверка подлинности свёрнута" yes "$(contains "$dev_notes" "<summary><h2>Проверка подлинности</h2></summary>")"
check "заметки dev: тег канала" yes "$(contains "$dev_notes" "(также :dev)")"
check "заметки dev: образ без AES в том же блоке" yes "$(contains "$dev_notes" "docker pull ghcr.io/raycat-app/raycat:0.2.0-dev.7-noaes")"
check "заметки dev: установщик с версией" yes "$(contains "$dev_notes" "sudo sh -s -- --version 0.2.0-dev.7")"
check "заметки dev: символ & не ломается" yes "$(contains "$dev_notes" "- утечка DNS & кэш (#6)")"
check "заметки dev: проверка аттестации" yes "$(contains "$dev_notes" "gh attestation verify oci://ghcr.io/raycat-app/raycat:0.2.0-dev.7 --repo raycat-app/raycat")"
check "заметки dev: плейсхолдеров не осталось" no "$(contains "$dev_notes" "@")"
stable_notes=$(printf '%s\n' "- а" | bash "$dir/make-notes.sh" stable 0.2.0 raycat-app/raycat "" 0.2.0-dev.7)
check "заметки stable: короткий тег минорной версии" yes "$(contains "$stable_notes" ":latest и :0.2)")"
check "заметки stable: исходная dev-сборка" yes "$(contains "$stable_notes" "0.2.0-dev.7")"
check "заметки stable: без тега начала нет «с»" yes "$(contains "$stable_notes" "<summary><h2>Изменения</h2></summary>")"
check "заметки stable: плейсхолдеров не осталось" no "$(contains "$stable_notes" "@")"
check "заметки: пустой список" yes "$(contains "$(printf '' | bash "$dir/make-notes.sh" dev 0.2.0-dev.7 raycat-app/raycat)" "Изменений нет.")"

# git: теги, диапазоны, версия dev

repo="$work/repo"
git init -q "$repo"
g() {
  git -C "$repo" -c user.name=test -c user.email=test@example.com -c commit.gpgsign=false "$@"
}
mkdir -p "$repo/crates/emulation/profiles"
echo a >"$repo/a.txt"
g add -A
g commit -q -m "feat: первый"
g tag v0.1.0
g tag v0.9.0
echo b >"$repo/crates/emulation/profiles/p.toml"
g add -A
g commit -q -m "fix: профиль" -m "BREAKING CHANGE: меняется формат"
g tag v0.10.0
g tag v0.10.1-dev.2
echo c >"$repo/c.txt"
g add -A
g commit -q -m "feat: третий"

in_repo() {
  (cd "$repo" && "$@")
}

check "stable-тег: версии сравниваются по числам, dev не считается" v0.10.0 "$(in_repo bash "$dir/stable-tag.sh" HEAD)"
check "stable-тег: только достижимые" v0.9.0 "$(in_repo bash "$dir/stable-tag.sh" HEAD~2)"
repo_dev_only="$work/repo-dev-only"
git init -q "$repo_dev_only"
echo x >"$repo_dev_only/x"
git -C "$repo_dev_only" add -A
git -C "$repo_dev_only" -c user.name=test -c user.email=test@example.com -c commit.gpgsign=false commit -q -m "feat: х"
git -C "$repo_dev_only" tag v0.1.0-dev.1
check "stable-тег: только dev-теги — пусто" "" "$(cd "$repo_dev_only" && bash "$dir/stable-tag.sh" HEAD)"
check "collect: число коммитов диапазона" 2 "$(in_repo bash "$dir/collect.sh" v0.9.0 HEAD | wc -l | tr -d ' ')"
check "collect: вся история без базы" 3 "$(in_repo bash "$dir/collect.sh" "" HEAD | wc -l | tr -d ' ')"
check "collect: файлы и футер breaking" "fix: профиль true crates/emulation/profiles/p.toml" \
  "$(in_repo bash "$dir/collect.sh" v0.9.0 HEAD | head -n 1 | jq -r '[.subject, .breaking, (.files | join(" "))] | join(" ")')"
check "collect: файлы корневого коммита" "a.txt" "$(in_repo bash "$dir/collect.sh" "" HEAD | head -n 1 | jq -r '.files | join(" ")')"
check "collect: коммит без футера" false "$(in_repo bash "$dir/collect.sh" v0.10.0 HEAD | head -n 1 | jq -r .breaking)"

: >"$work/gh-output"
in_repo env RUN_NUMBER=57 GITHUB_OUTPUT="$work/gh-output" bash "$dir/dev-version.sh" 2>/dev/null
check "dev-версия: следующая stable и номер запуска" "version=0.11.0-dev.57" "$(grep '^version=' "$work/gh-output")"
check "dev-версия: тег" "tag=v0.11.0-dev.57" "$(grep '^tag=' "$work/gh-output")"
check "dev-версия: прошлая stable" "last_tag=v0.10.0" "$(grep '^last_tag=' "$work/gh-output")"
check "dev-версия: прошлая dev" "previous=v0.10.1-dev.2" "$(grep '^previous=' "$work/gh-output")"
check "dev-версия: без фиксации не пропускается" "skip=false" "$(grep '^skip=' "$work/gh-output")"
check "следующая версия: та же, что в dev-версии" "0.11.0" "$(in_repo bash "$dir/next-version.sh")"
: >"$work/gh-output"
in_repo env RUN_NUMBER=57 PINNED_VERSION=0.11.0 GITHUB_OUTPUT="$work/gh-output" bash "$dir/dev-version.sh" 2>/dev/null
check "dev-версия: зафиксированная совпадает" "version=0.11.0-dev.57 skip=false" \
  "$(grep -E '^(version|skip)=' "$work/gh-output" | paste -sd ' ' -)"
: >"$work/gh-output"
in_repo env RUN_NUMBER=57 PINNED_VERSION=0.12.0 GITHUB_OUTPUT="$work/gh-output" bash "$dir/dev-version.sh" 2>/dev/null
check "dev-версия: зафиксированная отличается — пропуск" "version=0.12.0-dev.57 skip=true" \
  "$(grep -E '^(version|skip)=' "$work/gh-output" | paste -sd ' ' -)"

# Архивы

inputs="$work/inputs"
mkdir -p "$inputs"
for name in raycat-x86_64 raycat-aarch64 raycat-armv7 xray-x86_64 xray-aarch64 xray-aarch64-noaes xray-armv7 xray-armv7-noaes \
  LICENSE README.md raycat.bash _raycat raycat.fish raycat.1 raycat.service; do
  echo "$name" >"$inputs/$name"
done

export SOURCE_DATE_EPOCH=1700000000
bash "$dir/package.sh" 0.2.0-dev.7 "$inputs" "$work/dev-a"
bash "$dir/package.sh" 0.2.0-dev.7 "$inputs" "$work/dev-b"
check "архивы: воспроизводимы" "$(cat "$work/dev-a/SHA256SUMS")" "$(cat "$work/dev-b/SHA256SUMS")"
check "архивы: пять архивов и суммы" 6 "$(find "$work/dev-a" -type f | wc -l | tr -d ' ')"
check "архивы: суммы сходятся" ok "$(cd "$work/dev-a" && sha256sum -c SHA256SUMS >/dev/null && echo ok)"

name=raycat-0.2.0-dev.7-armv7-linux-musleabihf-noaes
expected_members=$(
  printf '%s\n' "$name/" "$name/LICENSE" "$name/README.md" "$name/completions/" "$name/completions/_raycat" \
    "$name/completions/raycat.bash" "$name/completions/raycat.fish" "$name/man/" "$name/man/raycat.1" "$name/raycat" \
    "$name/systemd/" "$name/systemd/raycat.service" "$name/xray" | LC_ALL=C sort
)
check "архивы: состав" "$expected_members" "$(tar -tzf "$work/dev-a/$name.tar.gz" | LC_ALL=C sort)"

mkdir -p "$work/x-plain" "$work/x-noaes"
tar -xzf "$work/dev-a/raycat-0.2.0-dev.7-armv7-linux-musleabihf.tar.gz" -C "$work/x-plain"
tar -xzf "$work/dev-a/$name.tar.gz" -C "$work/x-noaes"
archive_diff=$(LC_ALL=C diff -rq "$work/x-plain/raycat-0.2.0-dev.7-armv7-linux-musleabihf" "$work/x-noaes/$name")
check "архивы: noaes отличается одним файлом" 1 "$(printf '%s\n' "$archive_diff" | wc -l | tr -d ' ')"
check "архивы: noaes отличается только xray" yes "$(contains "$archive_diff" "/xray and ")"
check "архивы: noaes берёт xray без AES" "xray-armv7-noaes" "$(cat "$work/x-noaes/$name/xray")"
check "архивы: бинарник исполняемый" 755 "$(stat -c %a "$work/x-noaes/$name/raycat")"
check "архивы: служебные файлы без прав на исполнение" 644 "$(stat -c %a "$work/x-noaes/$name/systemd/raycat.service")"

bash "$dir/repack.sh" 0.2.0-dev.7 0.2.0 "$work/dev-a" "$work/stable"
check "stable: имена архивов" "$(printf 'raycat-0.2.0-%s.tar.gz\n' "${ARCHIVE_SUFFIXES[@]}" | LC_ALL=C sort | paste -sd ' ')" \
  "$(cd "$work/stable" && find . -maxdepth 1 -type f -name 'raycat-*.tar.gz' -printf '%f\n' | LC_ALL=C sort | paste -sd ' ')"
check "stable: суммы сходятся" ok "$(cd "$work/stable" && sha256sum -c SHA256SUMS >/dev/null && echo ok)"
printf '{}\n' >"$work/stable/sbom-0.2.0-amd64.spdx.json"
bash "$dir/sums.sh" "$work/stable"
check "суммы: SBOM включён в SHA256SUMS" yes "$(contains "$(cat "$work/stable/SHA256SUMS")" "sbom-0.2.0-amd64.spdx.json")"
check "суммы: SBOM сходится" ok "$(cd "$work/stable" && sha256sum -c SHA256SUMS >/dev/null && echo ok)"
mkdir -p "$work/x-stable"
tar -xzf "$work/stable/raycat-0.2.0-x86_64-linux-musl.tar.gz" -C "$work/x-stable"
mkdir -p "$work/x-dev"
tar -xzf "$work/dev-a/raycat-0.2.0-dev.7-x86_64-linux-musl.tar.gz" -C "$work/x-dev"
check "stable: файлы те же, что в dev" "$(fingerprint "$work/x-dev/raycat-0.2.0-dev.7-x86_64-linux-musl")" \
  "$(fingerprint "$work/x-stable/raycat-0.2.0-x86_64-linux-musl")"
check "stable: каталог внутри архива переименован" raycat-0.2.0-x86_64-linux-musl "$(ls "$work/x-stable")"

rm "$work/dev-a/raycat-0.2.0-dev.7-armv7-linux-musleabihf.tar.gz"
if bash "$dir/repack.sh" 0.2.0-dev.7 0.2.0 "$work/dev-a" "$work/stable-broken" 2>/dev/null; then
  check "stable: нет архива — ошибка" error ok
else
  check "stable: нет архива — ошибка" error error
fi

# Проверка набора файлов dev-выпуска (без сети)

bash "$dir/package.sh" 0.2.0-dev.7 "$inputs" "$work/dev-c"
check "проверка dev-выпуска: полный набор" ok "$(SKIP_ATTESTATION=1 bash "$dir/verify-dev.sh" "$work/dev-c" 0.2.0-dev.7 >/dev/null 2>&1 && echo ok)"
for arch in amd64 arm64 arm64-noaes; do
  printf '{}\n' >"$work/dev-c/sbom-0.2.0-dev.7-$arch.spdx.json"
done
bash "$dir/sums.sh" "$work/dev-c"
check "проверка dev-выпуска: SBOM" ok "$(SKIP_ATTESTATION=1 bash "$dir/verify-dev.sh" "$work/dev-c" 0.2.0-dev.7 >/dev/null 2>&1 && echo ok)"
check "проверка dev-выпуска: SBOM в SHA256SUMS" yes "$(contains "$(cat "$work/dev-c/SHA256SUMS")" "sbom-0.2.0-dev.7-amd64.spdx.json")"
printf 'повреждено\n' >>"$work/dev-c/sbom-0.2.0-dev.7-amd64.spdx.json"
check "проверка dev-выпуска: испорченный SBOM" error "$(SKIP_ATTESTATION=1 bash "$dir/verify-dev.sh" "$work/dev-c" 0.2.0-dev.7 >/dev/null 2>&1 && echo ok || echo error)"
printf '{}\n' >"$work/dev-c/sbom-0.2.0-dev.7-amd64.spdx.json"
bash "$dir/sums.sh" "$work/dev-c"
rm "$work/dev-c/sbom-0.2.0-dev.7-arm64.spdx.json"
bash "$dir/sums.sh" "$work/dev-c"
check "проверка dev-выпуска: неполный SBOM" error "$(SKIP_ATTESTATION=1 bash "$dir/verify-dev.sh" "$work/dev-c" 0.2.0-dev.7 >/dev/null 2>&1 && echo ok || echo error)"
rm "$work/dev-c"/sbom-0.2.0-dev.7-*.spdx.json
bash "$dir/sums.sh" "$work/dev-c"
echo лишнее >"$work/dev-c/extra.txt"
check "проверка dev-выпуска: лишний файл" error "$(SKIP_ATTESTATION=1 bash "$dir/verify-dev.sh" "$work/dev-c" 0.2.0-dev.7 >/dev/null 2>&1 && echo ok || echo error)"
rm "$work/dev-c/extra.txt"
echo повреждено >>"$work/dev-c/raycat-0.2.0-dev.7-x86_64-linux-musl.tar.gz"
check "проверка dev-выпуска: испорченный архив" error "$(SKIP_ATTESTATION=1 bash "$dir/verify-dev.sh" "$work/dev-c" 0.2.0-dev.7 >/dev/null 2>&1 && echo ok || echo error)"

# Проверка dev-выпуска: аттестации закреплены на ветке, коммите исходников, коммите
# workflow и только github-hosted раннерах.
bash "$dir/package.sh" 0.2.0-dev.7 "$inputs" "$work/dev-att"
for arch in amd64 arm64 arm64-noaes; do
  printf '{}\n' >"$work/dev-att/sbom-0.2.0-dev.7-$arch.spdx.json"
done
bash "$dir/sums.sh" "$work/dev-att"
mkdir -p "$work/gh-att-bin"
cat >"$work/gh-att-bin/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$GH_ATTEST_LOG"
[ "$1 $2" = "attestation verify" ] || exit 1
exit 0
EOF
chmod +x "$work/gh-att-bin/gh"
sha_a=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
sha_b=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
: >"$work/attest.log"
if PATH="$work/gh-att-bin:$PATH" GH_ATTEST_LOG="$work/attest.log" REPO=raycat-app/raycat \
  SOURCE_DIGEST="$sha_a" SIGNER_DIGEST="$sha_b" bash "$dir/verify-dev.sh" "$work/dev-att" 0.2.0-dev.7 >/dev/null; then
  check "проверка dev-выпуска: аттестация с закреплением" ok ok
else
  check "проверка dev-выпуска: аттестация с закреплением" ok error
fi
check "проверка dev-выпуска: проверяются архивы и SBOM" 8 "$(wc -l <"$work/attest.log" | tr -d ' ')"
check "проверка dev-выпуска: source-ref" yes "$(contains "$(cat "$work/attest.log")" "--source-ref refs/heads/main")"
check "проверка dev-выпуска: source-digest" yes "$(contains "$(cat "$work/attest.log")" "--source-digest $sha_a")"
check "проверка dev-выпуска: signer-digest" yes "$(contains "$(cat "$work/attest.log")" "--signer-digest $sha_b")"
check "проверка dev-выпуска: только github-hosted" yes "$(contains "$(cat "$work/attest.log")" "--deny-self-hosted-runners")"
check "проверка dev-выпуска: workflow ci" yes "$(contains "$(cat "$work/attest.log")" "--signer-workflow raycat-app/raycat/.github/workflows/ci.yml")"
if PATH="$work/gh-att-bin:$PATH" GH_ATTEST_LOG="$work/attest.log" REPO=raycat-app/raycat \
  bash "$dir/verify-dev.sh" "$work/dev-att" 0.2.0-dev.7 >/dev/null 2>&1; then
  check "проверка dev-выпуска: без source-digest ошибка" error ok
else
  check "проверка dev-выпуска: без source-digest ошибка" error error
fi

# Stable-выпуск workflow собирает на main из dev-сборки, поэтому тег указывает на коммит dev,
# а не на коммит workflow: проверяются workflow и ветка, но не digest тега.
cp -R "$work/dev-att" "$work/stable-att"
for f in "$work/stable-att"/*0.2.0-dev.7*; do
  mv "$f" "${f/0.2.0-dev.7/0.2.0}"
done
bash "$dir/sums.sh" "$work/stable-att"
: >"$work/attest.log"
if PATH="$work/gh-att-bin:$PATH" GH_ATTEST_LOG="$work/attest.log" REPO=raycat-app/raycat \
  SOURCE_DIGEST="$sha_a" SIGNER_DIGEST="$sha_b" bash "$dir/verify-dev.sh" "$work/stable-att" 0.2.0 >/dev/null; then
  check "проверка stable-выпуска: аттестация без пина коммита" ok ok
else
  check "проверка stable-выпуска: аттестация без пина коммита" ok error
fi
stable_attest_log=$(cat "$work/attest.log")
check "проверка stable-выпуска: проверяются архивы и SBOM" 8 "$(wc -l <"$work/attest.log" | tr -d ' ')"
check "проверка stable-выпуска: source-ref" yes "$(contains "$stable_attest_log" "--source-ref refs/heads/main")"
check "проверка stable-выпуска: без source-digest" no "$(contains "$stable_attest_log" "--source-digest")"
check "проверка stable-выпуска: без signer-digest" no "$(contains "$stable_attest_log" "--signer-digest")"
check "проверка stable-выпуска: workflow stable" yes "$(contains "$stable_attest_log" "--signer-workflow raycat-app/raycat/.github/workflows/release-stable.yml")"

# Установщик: происхождение архива закреплено на workflow, ветке и github-hosted; для dev ещё коммит тега.
mkdir -p "$work/gh-install-bin" "$work/install-root"
cat >"$work/gh-install-bin/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$GH_INSTALL_LOG"
case "$1 $2" in
  "auth status") exit 0 ;;
  "api repos/raycat-app/raycat/commits/v"*)
    printf '%s\n' "$GH_INSTALL_SHA"
    exit 0
    ;;
  "attestation verify") exit 0 ;;
  *)
    echo "fake gh: неожиданная команда $*" >&2
    exit 1
    ;;
esac
EOF
chmod +x "$work/gh-install-bin/gh"
echo x >"$work/install-root/raycat-0.2.0-x86_64-linux-musl.tar.gz"
echo x >"$work/install-root/raycat-0.2.0-dev.7-x86_64-linux-musl.tar.gz"
sed '$d' deploy/install.sh >"$work/install-lib.sh"
# shellcheck disable=SC2034
install_verify() (
  # shellcheck disable=SC1091
  . "$work/install-lib.sh"
  tmp=$1
  attest=${2-1}
  asset_version=${3:-0.2.0}
  archive=raycat-$asset_version-x86_64-linux-musl.tar.gz
  from=
  signer=
  verify_attestation
)
: >"$work/install-attest.log"
if PATH="$work/gh-install-bin:$PATH" GH_INSTALL_LOG="$work/install-attest.log" GH_INSTALL_SHA="$sha_a" \
  install_verify "$work/install-root" >/dev/null; then
  check "установщик: stable-архив подтверждён без пина коммита" ok ok
else
  check "установщик: stable-архив подтверждён без пина коммита" ok error
fi
install_log=$(cat "$work/install-attest.log")
check "установщик: source-ref" yes "$(contains "$install_log" "--source-ref refs/heads/main")"
check "установщик: stable без source-digest" no "$(contains "$install_log" "--source-digest")"
check "установщик: stable без signer-digest" no "$(contains "$install_log" "--signer-digest")"
check "установщик: только github-hosted" yes "$(contains "$install_log" "--deny-self-hosted-runners")"
check "установщик: signer-workflow" yes "$(contains "$install_log" "--signer-workflow raycat-app/raycat/.github/workflows/release-stable.yml")"
: >"$work/install-attest.log"
if PATH="$work/gh-install-bin:$PATH" GH_INSTALL_LOG="$work/install-attest.log" GH_INSTALL_SHA="$sha_a" \
  install_verify "$work/install-root" 1 0.2.0-dev.7 >/dev/null; then
  check "установщик: dev-архив подтверждён с пином коммита" ok ok
else
  check "установщик: dev-архив подтверждён с пином коммита" ok error
fi
dev_install_log=$(cat "$work/install-attest.log")
check "установщик: dev source-digest из тега релиза" yes "$(contains "$dev_install_log" "--source-digest $sha_a")"
check "установщик: dev signer-digest" yes "$(contains "$dev_install_log" "--signer-digest $sha_a")"
check "установщик: dev signer-workflow" yes "$(contains "$dev_install_log" "--signer-workflow raycat-app/raycat/.github/workflows/ci.yml")"
: >"$work/install-attest.log"
if PATH="$work/gh-install-bin:$PATH" GH_INSTALL_LOG="$work/install-attest.log" GH_INSTALL_SHA="$sha_a" \
  install_verify "$work/install-root" "" >/dev/null; then
  check "установщик: --no-attestation не вызывает gh attestation" 0 "$(wc -l <"$work/install-attest.log" | tr -d ' ')"
else
  check "установщик: --no-attestation не вызывает gh attestation" 0 error
fi

# Обновление xray без нового кода

fake_xray="$work/xray-fake"
printf '%s\n' '#!/bin/sh' 'echo "Xray 26.10.21 (Xray, Penetrates Everything.) 35ce4b5 (go1.27.3 linux/amd64)"' >"$fake_xray"
chmod +x "$fake_xray"
check "xray-version: версия из вывода" 26.10.21 "$(bash "$dir/xray-version.sh" "$fake_xray")"
printf '%s\n' '#!/bin/sh' 'echo "что-то другое"' >"$work/xray-unknown"
chmod +x "$work/xray-unknown"
if bash "$dir/xray-version.sh" "$work/xray-unknown" >/dev/null 2>&1; then
  check "xray-version: без строки версии — ошибка" error ok
else
  check "xray-version: без строки версии — ошибка" error error
fi

decide() {
  bash "$dir/xray-decide.sh" "$@" | sed -n 's/^update=//p;s/^version=//p' | paste -sd '|' -
}

check "xray-decide: новый xray в main — выпуск патча" "true|0.1.1" "$(decide 26.10.21 26.9.30 v0.1.0 false)"
check "xray-decide: stable уже с этим xray — ничего" "false|" "$(decide 26.10.21 26.10.21 v0.1.0 false)"
check "xray-decide: стоп-релиз отменяет выпуск" "false|" "$(decide 26.10.21 26.9.30 v0.1.0 true)"
check "xray-decide: стоп-релиз назван в причине" yes "$(contains "$(bash "$dir/xray-decide.sh" 26.10.21 26.9.30 v0.1.0 true)" "стоп-релиз")"
check "xray-decide: без stable — ничего" "false|" "$(decide 26.10.21 "" "" false)"
check "xray-decide: stable с xray новее main — ничего" "false|" "$(decide 26.9.30 26.10.21 v0.1.0 false)"
check "xray-decide: версии сравниваются по числам" "true|0.1.1" "$(decide 26.10.2 26.9.30 v0.1.0 false)"
check "xray-decide: dev-база сухого прогона, патч+1" "true|0.1.10" "$(decide 26.10.21 26.9.30 v0.1.9-dev.4 false)"
check "xray-decide: причина названа" yes "$(contains "$(bash "$dir/xray-decide.sh" 26.10.21 26.9.30 v0.1.0 false)" "xray 26.10.21 новее xray 26.9.30 в v0.1.0")"
check "xray-decide: версия xray в main выведена" yes "$(contains "$(bash "$dir/xray-decide.sh" 26.10.21 26.9.30 v0.1.0 false)" "xray=26.10.21")"
if bash "$dir/xray-decide.sh" 26.10 26.9.30 v0.1.0 false >/dev/null 2>&1; then
  check "xray-decide: неверная версия в main — ошибка" error ok
else
  check "xray-decide: неверная версия в main — ошибка" error error
fi
if bash "$dir/xray-decide.sh" 26.10.21 26.9.30 0.1.0 false >/dev/null 2>&1; then
  check "xray-decide: тег без v — ошибка" error ok
else
  check "xray-decide: тег без v — ошибка" error error
fi

xray_notes=$(bash "$dir/make-notes.sh" xray 0.2.1 raycat-app/raycat v0.2.0 0123456789abcdef </dev/null)
check "заметки xray: заголовок" yes "$(contains "$xray_notes" "Обновление xray до ")"
check "заметки xray: прошлая stable с теми же файлами" yes "$(contains "$xray_notes" "его файлы те же, что в v0.2.0")"
check "заметки xray: коммит main" yes "$(contains "$xray_notes" "коммита 0123456.")"
check "заметки xray: образ" yes "$(contains "$xray_notes" "docker pull ghcr.io/raycat-app/raycat:0.2.1")"
check "заметки xray: плейсхолдеров не осталось" no "$(contains "$xray_notes" "@")"
if bash "$dir/make-notes.sh" xray 0.2.1 raycat-app/raycat "" "" </dev/null >/dev/null 2>&1; then
  check "заметки xray: без коммита — ошибка" error ok
else
  check "заметки xray: без коммита — ошибка" error error
fi

xray_new="$work/xray-new"
mkdir -p "$xray_new"
for name in xray-x86_64 xray-aarch64 xray-aarch64-noaes xray-armv7 xray-armv7-noaes; do
  echo "$name-new" >"$xray_new/$name"
done
bash "$dir/package.sh" 0.2.0 "$inputs" "$work/prev"
bash "$dir/xray-repack.sh" 0.2.0 0.2.1 "$work/prev" "$xray_new" "$work/refresh"
check "xray-repack: имена архивов" "$(printf 'raycat-0.2.1-%s.tar.gz\n' "${ARCHIVE_SUFFIXES[@]}" | LC_ALL=C sort | paste -sd ' ')" \
  "$(cd "$work/refresh" && find . -maxdepth 1 -type f -name 'raycat-*.tar.gz' -printf '%f\n' | LC_ALL=C sort | paste -sd ' ')"
check "xray-repack: суммы сходятся" ok "$(cd "$work/refresh" && sha256sum -c SHA256SUMS >/dev/null && echo ok)"
mkdir -p "$work/x-refresh" "$work/x-prev"
tar -xzf "$work/refresh/raycat-0.2.1-armv7-linux-musleabihf-noaes.tar.gz" -C "$work/x-refresh"
check "xray-repack: xray заменён" "xray-armv7-noaes-new" "$(cat "$work/x-refresh/raycat-0.2.1-armv7-linux-musleabihf-noaes/xray")"
tar -xzf "$work/refresh/raycat-0.2.1-x86_64-linux-musl.tar.gz" -C "$work/x-refresh"
tar -xzf "$work/prev/raycat-0.2.0-x86_64-linux-musl.tar.gz" -C "$work/x-prev"
check "xray-repack: меняется только xray" 1 "$(diff -rq "$work/x-prev/raycat-0.2.0-x86_64-linux-musl" "$work/x-refresh/raycat-0.2.1-x86_64-linux-musl" | wc -l | tr -d ' ')"
check "xray-repack: xray исполняемый" 755 "$(stat -c %a "$work/x-refresh/raycat-0.2.1-x86_64-linux-musl/xray")"
rm "$xray_new/xray-armv7"
if bash "$dir/xray-repack.sh" 0.2.0 0.2.2 "$work/prev" "$xray_new" "$work/refresh-broken" 2>/dev/null; then
  check "xray-repack: нет файла xray — ошибка" error ok
else
  check "xray-repack: нет файла xray — ошибка" error error
fi

# Продвижение тегов: закреплённый crane, без skopeo и apt.

fake_bin="$work/fake-bin"
mkdir -p "$fake_bin"
cat >"$fake_bin/docker" <<'EOF'
#!/usr/bin/env bash
if [ "$1" = buildx ] && [ "$2" = imagetools ] && [ "$3" = inspect ] && [ "$4" = --raw ]; then
  case "$5" in
    *:present)
      printf '{"schemaVersion":2}'
      exit 0
      ;;
    *)
      echo 'ERROR: not found' >&2
      exit 1
      ;;
  esac
fi
echo "fake docker: неожиданная команда $*" >&2
exit 1
EOF
chmod +x "$fake_bin/docker"
expected_digest="sha256:$(printf '%s' '{"schemaVersion":2}' | sha256sum | cut -d' ' -f1)"
check "digest_of: digest существующего тега" "$expected_digest" \
  "$(PATH="$fake_bin:$PATH" digest_of example.test/raycat:present)"
if missing_digest=$(PATH="$fake_bin:$PATH" digest_of example.test/raycat:missing 2>/dev/null); then
  check "digest_of: отсутствующий тег — ошибка" error ok
else
  check "digest_of: отсутствующий тег — ошибка" error error
fi
check "digest_of: при ошибке ничего не печатает" "" "$missing_digest"
cat >"$fake_bin/crane" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$CRANE_LOG"
EOF
chmod +x "$fake_bin/crane"
: >"$work/crane.log"
CRANE_LOG="$work/crane.log" PATH="$fake_bin:$PATH" INSECURE_REGISTRY=true \
  retag ghcr.io/raycat-app/raycat sha256:abc latest 0.2.0
check "retag: crane tag без изменения digest" \
  $'tag --insecure ghcr.io/raycat-app/raycat@sha256:abc latest\ntag --insecure ghcr.io/raycat-app/raycat@sha256:abc 0.2.0' \
  "$(cat "$work/crane.log")"
: >"$work/crane.log"
CRANE_LOG="$work/crane.log" PATH="$fake_bin:$PATH" retag example.test/raycat sha256:def stable
check "retag: без insecure" 'tag example.test/raycat@sha256:def stable' "$(cat "$work/crane.log")"

if CRANE_UNAME_M=riscv64 bash "$dir/crane.sh" >/dev/null 2>&1; then
  check "crane: неизвестная архитектура — ошибка" error ok
else
  check "crane: неизвестная архитектура — ошибка" error error
fi

# Порядок выпуска: черновик с проверкой файлов, затем публикация; повторный запуск безопасен.

tag=v9.9.9
sha_a=1111111111111111111111111111111111111111
sha_b=2222222222222222222222222222222222222222
mkdir -p "$work/gh-bin" "$work/gh-state" "$work/rel-assets"
cat >"$work/gh-bin/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
state=${GH_STATE:?}
[ "$1" = release ] || { echo "fake gh: неизвестная команда $*" >&2; exit 1; }
sub=$2
shift 2
case $sub in
  view)
    tag=$1
    shift
    [ -f "$state/$tag.draft" ] || { echo "release not found" >&2; exit 1; }
    case "$*" in
      *'--json assets'*) cat "$state/$tag.assets" ;;
      *'--json targetCommitish'*) cat "$state/$tag.target" ;;
      *'--json tagName'*) printf '%s\n' "$tag" ;;
      *'--json isDraft'*)
        if [ "$(cat "$state/$tag.draft")" = 1 ]; then echo true; else echo false; fi
        ;;
      *)
        if [ "$(cat "$state/$tag.draft")" = 1 ]; then echo true; else echo false; fi
        ;;
    esac
    ;;
  create)
    tag=$1
    shift
    : >"$state/$tag.assets"
    echo 1 >"$state/$tag.draft"
    target=
    files=()
    while [ $# -gt 0 ]; do
      case $1 in
        --target) target=$2; shift 2 ;;
        --title | --notes-file) shift 2 ;;
        --draft | --prerelease | --latest) shift ;;
        --*) shift ;;
        *) files+=("$1"); shift ;;
      esac
    done
    printf '%s\n' "$target" >"$state/$tag.target"
    for f in "${files[@]}"; do
      case $f in *.tar.gz | *SHA256SUMS | *.spdx.json) ;; *) continue ;; esac
      printf '%s\tsha256:%s\t%s\n' "$(basename "$f")" "$(sha256sum "$f" | cut -d' ' -f1)" "$(stat -c %s "$f")" >>"$state/$tag.assets"
    done
    ;;
  upload)
    tag=$1
    shift
    for f in "$@"; do
      case $f in --*) continue ;; esac
      name=$(basename "$f")
      awk -F '\t' -v n="$name" '$1 != n' "$state/$tag.assets" >"$state/$tag.assets.new"
      mv "$state/$tag.assets.new" "$state/$tag.assets"
      printf '%s\tsha256:%s\t%s\n' "$name" "$(sha256sum "$f" | cut -d' ' -f1)" "$(stat -c %s "$f")" >>"$state/$tag.assets"
    done
    ;;
  edit)
    tag=$1
    shift
    for arg in "$@"; do
      if [ "$arg" = --draft=false ]; then
        echo 0 >"$state/$tag.draft"
      fi
    done
    ;;
  *)
    echo "fake gh: неизвестная подкоманда $sub" >&2
    exit 1
    ;;
esac
EOF
chmod +x "$work/gh-bin/gh"

printf 'a' >"$work/rel-assets/raycat-0.2.0-x86_64-linux-musl.tar.gz"
printf 'b' >"$work/rel-assets/raycat-0.2.0-aarch64-linux-musl.tar.gz"
for arch in amd64 arm64 arm64-noaes; do
  printf '{"spdxVersion":"SPDX-2.3"}\n' >"$work/rel-assets/sbom-0.2.0-$arch.spdx.json"
done
bash "$dir/sums.sh" "$work/rel-assets"
echo заметки >"$work/notes.md"

rel() {
  PATH="$work/gh-bin:$PATH" GH_STATE="$work/gh-state" bash "$dir/release.sh" "$@"
}

rel draft "$tag" "$sha_a" "$work/notes.md" "$work/rel-assets" >/dev/null
check "выпуск: черновик создан" 1 "$(cat "$work/gh-state/$tag.draft")"
check "выпуск: коммит черновика сохранён" "$sha_a" "$(cat "$work/gh-state/$tag.target")"
check "выпуск: в черновике все файлы" 6 "$(wc -l <"$work/gh-state/$tag.assets" | tr -d ' ')"
check "выпуск: SBOM в черновике" 3 "$(awk -F '\t' '$1 ~ /\.spdx\.json$/ {n++} END {print n+0}' "$work/gh-state/$tag.assets")"
rel draft "$tag" "$sha_a" "$work/notes.md" "$work/rel-assets" >/dev/null
check "выпуск: повторный черновик не дублирует файлы" 6 "$(wc -l <"$work/gh-state/$tag.assets" | tr -d ' ')"
if rel draft "$tag" "$sha_b" "$work/notes.md" "$work/rel-assets" >/dev/null 2>&1; then
  check "выпуск: черновик с другим коммитом не переиспользуется" error ok
else
  check "выпуск: черновик с другим коммитом не переиспользуется" error error
fi
check "выпуск: коммит черновика не изменился" "$sha_a" "$(cat "$work/gh-state/$tag.target")"
if rel verify "$tag" "$sha_a" "$work/rel-assets" >/dev/null 2>&1; then
  check "выпуск: файлы и digest сходятся" ok ok
else
  check "выпуск: файлы и digest сходятся" ok error
fi
if rel verify "$tag" "$sha_b" "$work/rel-assets" >/dev/null 2>&1; then
  check "выпуск: verify проверяет коммит" error ok
else
  check "выпуск: verify проверяет коммит" error error
fi
printf 'c' >>"$work/rel-assets/raycat-0.2.0-x86_64-linux-musl.tar.gz"
if rel verify "$tag" "$sha_a" "$work/rel-assets" >/dev/null 2>&1; then
  check "выпуск: изменённый файл не проходит проверку" error ok
else
  check "выпуск: изменённый файл не проходит проверку" error error
fi
printf 'a' >"$work/rel-assets/raycat-0.2.0-x86_64-linux-musl.tar.gz"
rel publish "$tag" >/dev/null
check "выпуск: публикация снимает черновик" 0 "$(cat "$work/gh-state/$tag.draft")"
if rel publish "$tag" >/dev/null 2>&1; then
  check "выпуск: повторная публикация безопасна" ok ok
else
  check "выпуск: повторная публикация безопасна" ok error
fi
if rel draft "$tag" "$sha_a" "$work/notes.md" "$work/rel-assets" >/dev/null 2>&1; then
  check "выпуск: опубликованный не перезаписывается" 0 "$(cat "$work/gh-state/$tag.draft")"
else
  check "выпуск: опубликованный не перезаписывается" 0 error
fi

if [ "$failures" -ne 0 ]; then
  echo "Провалено проверок: $failures"
  exit 1
fi
echo "Все проверки пройдены"
