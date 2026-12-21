<div align="center">

<picture>
  <source media="(prefers-color-scheme: light)" srcset="assets/logo-light.svg">
  <img src="assets/logo.svg" alt="raycat" width="200">
</picture>

# raycat

**Менеджер VPN-подписок для Linux-серверов**<br>
Для нужных контейнеров, всего сервера или домашней сети.

[![Версия](https://img.shields.io/github/v/release/raycat-app/raycat?include_prereleases&style=flat-square&label=версия&color=2d333b)](https://github.com/raycat-app/raycat/releases)
[![Rust](https://img.shields.io/badge/Rust-1.88%2B-2d333b?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Платформы](https://img.shields.io/badge/Linux-x86__64%20·%20arm64%20·%20armv7-2d333b?style=flat-square&logo=linux&logoColor=white)](https://github.com/raycat-app/raycat/releases)
[![Docker](https://img.shields.io/badge/Docker-ghcr.io-2d333b?style=flat-square&logo=docker&logoColor=white)](https://github.com/raycat-app/raycat/pkgs/container/raycat)
[![Лицензия](https://img.shields.io/badge/лицензия-MIT-2d333b?style=flat-square)](../LICENSE)

[Установка](#установка) · [Режимы работы](#режимы-работы) · [Управление](#управление) · [Настройки](#настройки) · [Поддержка](#поддержка) · [English](README.en.md)

[Сообщить об ошибке](https://github.com/raycat-app/raycat/issues/new?template=bug.yml) · [Предложить улучшение](https://github.com/raycat-app/raycat/issues/new?template=feature.yml)

<br>

<img src="assets/tui.png" alt="raycat tui: обзор" width="100%">

</div>

<br>

raycat получает VPN-подписку у провайдера и поддерживает туннель на Linux-сервере. Трафик выбранных контейнеров, всего сервера или устройств домашней сети направляется через VPN без настройки отдельных приложений.

Подписка запрашивается так же, как это делают Happ (Windows и Android) и INCY (Android и Desktop), поэтому raycat работает и с провайдерами, которые выдают подписку только своим приложениям. Туннель строится на [Xray-core](https://github.com/XTLS/Xray-core). Поддерживаются резервные подписки, автоматический выбор узла при сбое, исключение узлов по маскам и прямой доступ к российским ресурсам. Если доступных узлов нет, killswitch блокирует трафик мимо VPN.

## Установка

### Docker

Образы публикуются только для amd64 и arm64; для 32-битного Raspberry Pi (armv7) используйте установщик или архивы.

Через VPN направляются только контейнеры, подключённые к raycat. Остальные контейнеры и сам сервер работают без изменений.

`raycat/config.toml`:

```toml
[[subscription]]
url = "https://…"       # ссылка подписки
app = "happ"            # приложение, которое принимает провайдер: happ или incy
platform = "windows"    # happ: windows или android; incy: android или desktop

[mode]
type = "gateway"
```

> [!CAUTION]
> Ссылка подписки равнозначна паролю. Не публикуйте её и не храните в открытых репозиториях.

`compose.yml` рядом с каталогом `raycat`, где `app` — ваше приложение:

```yaml
services:
  raycat:
    image: ghcr.io/raycat-app/raycat
    restart: unless-stopped
    cap_add: [NET_ADMIN, NET_BIND_SERVICE]
    sysctls:
      net.ipv4.ip_unprivileged_port_start: 1024
    dns: [1.1.1.1]
    environment:
      XDG_CONFIG_HOME: /root/.config   # куда TUI пишет tui.toml
    volumes:
      - ./raycat:/etc/raycat
      - raycat-state:/var/lib/raycat
      - raycat-tui:/root/.config/raycat   # вид TUI: значки и скрытые узлы

  app:
    image: ваше-приложение
    network_mode: service:raycat   # направляет трафик контейнера через VPN
    depends_on:
      raycat:
        condition: service_healthy
        restart: true

volumes:
  raycat-state:
  raycat-tui:
```

> [!WARNING]
> Контейнер в обычной bridge-сети (`network_mode` по умолчанию) через VPN не идёт: в Docker с сетью по умолчанию, как в примере выше, правила raycat его не видят. При `kill_switch = true` служба raycat на хосте блокирует такой пересылаемый трафик, а не направляет его в туннель, поэтому при запуске службой bridge-контейнеры остаются без выхода в интернет. Это сделано намеренно: лучше отказ, чем утечка. Поддерживаемый путь для контейнеров — `network_mode: service:raycat` или отдельный VPN-sidecar.

```sh
chmod 600 raycat/config.toml   # в файле ссылка подписки
docker compose up -d
docker compose exec raycat raycat tui
```

> [!NOTE]
> Демон работает от root и читает файл настроек только с правами `0600` (или строже): файл, доступный группе или остальным на чтение или запись (`644`, `640`, `664`, `666`, `777`), отклоняется, потому что содержит ссылку подписки и `xray.path`, а другой пользователь мог бы его подменить. Файл, принадлежащий пользователю хоста, принимается с предупреждением — так выглядит bind mount `./raycat:/etc/raycat`. Если контейнер запущен с `cap_drop: [ALL]`, root без `CAP_DAC_OVERRIDE` читает только свой файл: передайте настройки root (`sudo chown -R 0:0 ./raycat`). Каталог состояния `raycat-state` тоже должен принадлежать root; если том смонтирован с хоста, передайте его root (`chown -R 0:0`).

### Служба на сервере

```sh
curl -fsSL https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/install.sh | sudo sh
sudo raycat init --force      # ссылка вводится скрыто; мастер спросит приложение, платформу и режим
sudo systemctl start raycat
sudo raycat tui
```

> [!TIP]
> В `sudo raycat init --force` ссылка подписки вводится скрыто и не остаётся в истории. Не передавайте её флагом `--subscription`: она видна в `/proc/<pid>/cmdline` и истории оболочки. Для автоматизации без терминала: `printf '%s\n' "$URL" | sudo raycat init --subscription-file - --force --mode gateway --app happ --platform windows`; без TTY неуказанные флаги получают значения по умолчанию (happ/windows/proxy), а `init` печатает выбранные значения и подсказку. `--subscription-file ПУТЬ` читает ссылку из файла с правами `0600`.

Установщик проверяет происхождение архива через `gh attestation verify` и workflow
`release-stable.yml` (для `--channel dev` — `release-dev.yml`). Нужен `gh` с выполненным
`gh auth login`: без него установка останавливается до изменений. Отключить проверку явно:
`--no-attestation`, задать свой workflow:
`--signer-workflow владелец/репозиторий/.github/workflows/файл.yml`.

<p align="right"><a href="#raycat">наверх</a></p>

## Режимы работы

<table>
<tr><th width="260">Через VPN</th><th width="470">Способ запуска</th><th width="270">Параметры</th></tr>
<tr><td><b>Выбранные контейнеры</b></td><td>raycat в Docker, у контейнеров <code>network_mode: service:raycat</code></td><td><code>type = "gateway"</code></td></tr>
<tr><td><b>Весь сервер</b></td><td>raycat как служба systemd</td><td><code>type = "gateway"</code></td></tr>
<tr><td><b>Отдельные программы</b></td><td>прокси HTTP и SOCKS5 на <code>127.0.0.1:7890</code></td><td><code>type = "proxy"</code></td></tr>
<tr><td><b>Домашняя сеть</b></td><td>raycat в сети хоста, сервер указан шлюзом на устройствах</td><td><code>type = "gateway"</code>, <code>lan = true</code></td></tr>
</table>

> [!IMPORTANT]
> Killswitch действует в режиме `gateway`: без туннеля трафик и DNS-запросы не выходят наружу. Если правило маршрутизации или маршрут перехвата пропадут, помеченные пакеты отбросит запасное blackhole-правило, а демон вернёт правила при следующей проверке. Пересылаемый трафик bridge-контейнеров, ВМ и чужих netns через VPN не идёт; при запуске службой на хосте kill switch блокирует его. Для контейнеров нужен `network_mode: service:raycat` или отдельный VPN-sidecar. В режиме `proxy` программы, не использующие прокси, обращаются в сеть напрямую.

Сборки доступны для x86_64, arm64 и armv7, включая Raspberry Pi.

<p align="right"><a href="#raycat">наверх</a></p>

## Управление

`raycat tui` выводит состояние, узлы, подписки, журнал и настройки на одном экране и поддерживает мышь. Основные настройки изменяются прямо в интерфейсе.

Вид интерфейса (значки стран, скрытые маски и палитра `colors = "auto|16|256|none"`) хранится отдельно от настроек демона: `$XDG_CONFIG_HOME/raycat/tui.toml`, по умолчанию `~/.config/raycat/tui.toml`, при запуске через `sudo` — `/root/.config/raycat/tui.toml`. `auto` учитывает `TERM` и `COLORFGBG`, а непустой `NO_COLOR` и `TERM=dumb` отключают цвет при любом значении. В Docker без отдельного тома этот файл теряется; том для него добавлен в пример `compose.yml`.

<p align="center">
  <img src="assets/tui-nodes.png" alt="raycat tui: узлы" width="49%">
  <img src="assets/tui-settings.png" alt="raycat tui: настройки" width="49%">
</p>

Основные действия доступны и в интерфейсе, и из командной строки. Команды в таблице — для сервера: клиентские команды обращаются к сокету root, поэтому выполняйте их через `sudo`; в Docker — через `docker compose exec raycat …`.

<table>
<tr><th width="360">Действие</th><th width="340">В <code>raycat tui</code></th><th width="320">Команда</th></tr>
<tr><td>Состояние туннеля и подписок</td><td>вкладка <kbd>1</kbd> «Обзор»</td><td><code>raycat status</code></td></tr>
<tr><td>Список узлов</td><td>вкладка <kbd>2</kbd> «Узлы»</td><td><code>raycat nodes</code></td></tr>
<tr><td>Закрепить узел</td><td>вкладка <kbd>2</kbd> «Узлы», <kbd>p</kbd></td><td><code>raycat use &lt;узел&gt;</code></td></tr>
<tr><td>Вернуть автоматический выбор</td><td><kbd>a</kbd> с любой вкладки</td><td><code>raycat use auto</code></td></tr>
<tr><td>Обновить подписки</td><td><kbd>u</kbd> с любой вкладки; на вкладке «Подписки» — выбранную</td><td><code>raycat update</code></td></tr>
<tr><td>Проверить скорость</td><td>вкладка <kbd>1</kbd> «Обзор», <kbd>s</kbd>; для выбранного узла — вкладка <kbd>2</kbd> «Узлы», <kbd>t</kbd></td><td><code>raycat speedtest</code></td></tr>
<tr><td>Фильтр узлов по подписке</td><td>вкладка <kbd>2</kbd> «Узлы», <kbd>s</kbd></td><td><code>raycat nodes --subscription &lt;имя&gt;</code></td></tr>
<tr><td>Исключить узел из автовыбора</td><td>вкладка <kbd>2</kbd> «Узлы», <kbd>x</kbd></td><td>маска <code>deny</code> в настройках подписки</td></tr>
<tr><td>Изменить маски подписки</td><td>вкладка <kbd>3</kbd> «Подписки», <kbd>m</kbd></td><td><code>allow</code>, <code>deny</code> и <code>priority</code> в файле настроек</td></tr>
<tr><td>Изменить настройки</td><td>вкладка <kbd>5</kbd></td><td>файл настроек и <code>raycat reload</code></td></tr>
<tr><td>Проверить файл настроек</td><td>—</td><td><code>sudo raycat check</code></td></tr>
<tr><td>Диагностика: настройки, состояние, демон, xray, шлюз</td><td>—</td><td><code>sudo raycat doctor</code></td></tr>
<tr><td>Объяснить маршрут домена или IP</td><td>—</td><td><code>sudo raycat route &lt;домен|IP&gt;</code></td></tr>
<tr><td>Снять правила после аварии</td><td>—</td><td><code>sudo systemctl stop raycat; sudo raycat netfilter cleanup</code></td></tr>
</table>

Остальные клавиши показывает <kbd>?</kbd> в интерфейсе, остальные команды — `raycat --help`.

<p align="right"><a href="#raycat">наверх</a></p>

## Настройки

Настройки хранятся в одном файле: `/etc/raycat/config.toml` на сервере или `raycat/config.toml` в примере с Docker. Все параметры с пояснениями приведены в [примере настроек](../deploy/config.example.toml). При опечатке в названии параметра raycat предлагает правильный вариант. Схема и raycat проверяют, что `app` и `platform` совместимы: для `happ` доступны `windows` и `android`, для `incy` — `android` и `desktop`.

> [!TIP]
> После изменения файла выполните `sudo raycat reload`. Параметры, которые можно применить без перезапуска, вступят в силу сразу; для остальных будет указано, что требуется перезапуск.

<details>
<summary><b>Правила маршрутизации</b></summary>

<br>

По умолчанию весь трафик направляется через VPN. Правила задают исключения: например, сайт банка открывается напрямую, а отдельный российский сайт, наоборот, через VPN.

```toml
[routing]
ru_direct = true

[[routing.rule]]
domains = ["mybank.example"]
action = "direct"             # direct: в обход VPN

[[routing.rule]]
domains = ["*.example.ru"]    # *.example.ru: сайт и его поддомены
action = "proxy"              # proxy: через VPN, block: блокировать
```

Правила проверяются сверху вниз, применяется первое подходящее. Они имеют приоритет над `ru_direct`. Вместо `domains` или вместе с ними можно указать `ips`: подсети или отдельные адреса.

</details>

<details>
<summary><b>Выбор узла</b></summary>

<br>

Узлы выбираются по порядку подписок и масок `priority`, затем по свежим замерам скорости, затем по задержке. Свежим считается замер не старше `selection.speed_ttl` (по умолчанию 6 часов). Замеры хранятся в `speeds.json` в каталоге состояния; `prefer_speed = false` отключает их учёт. Команда `sudo raycat speedtest --all` по очереди измеряет живые узлы. Последний замер виден в подробностях узла в TUI, оба параметра меняются на вкладке «Настройки».

</details>

<details>
<summary><b>Дополнительные выходы</b></summary>

<br>

Блок `[[exit]]` создаёт отдельный прокси-порт на петле и/или направляет трафик выбранных адресов шлюза через одну подписку или один узел.

```toml
[[exit]]
name = "media"
listen = "127.0.0.1:7891"
sources = ["192.168.1.50/32"]   # только в режиме gateway
subscription = "main"            # все узлы подписки

[[exit]]
name = "work"
listen = "127.0.0.1:7892"
node = "main/NL-1"               # один узел: «подписка/имя узла»
```

`listen` принимает только петлевой адрес, порты выходов не повторяются и не совпадают с `mode.listen`; в режиме `gateway` нельзя занимать порты `1023` (блокировка правил перехвата) и `12345` (прозрачный перехват). Поля `subscription` и `node` взаимоисключающие, всего выходов не больше 32. `sources` принимает только IPv4-подсети (до 32 на выход), они не должны пересекаться. Без `sources` выход доступен как прокси на петлевом порту. Если узлы выхода не найдены, его трафик идёт через обычный автовыбор.

</details>

<details>
<summary><b>Домашняя сеть</b></summary>

<br>

raycat должен работать в сетевом пространстве хоста: как служба или в Docker с `network_mode: host`.

```toml
[mode]
type = "gateway"
lan = true
lan_interface = "eth1"     # интерфейс, в который смотрит локальная сеть
```

Без `lan_interface` raycat выбирает единственный частный интерфейс. Если частных интерфейсов несколько (например, LAN и Docker, даже когда один из них несёт маршрут по умолчанию), это ошибка с требованием указать `lan_interface`; если единственный интерфейс несёт маршрут по умолчанию, raycat предупреждает. На многопортовом хосте всегда задавайте `lan_interface` явно.

На устройстве или в DHCP маршрутизатора укажите адрес сервера в качестве шлюза и DNS-сервера. Включать `ip_forward` не требуется, SSH и другие службы хоста продолжают работать. `sudo raycat check` показывает перехватываемый интерфейс и подсети. Если адрес интерфейса или подсеть сменятся, демон пересчитает их не чаще раза в 5 минут и заменит правила.

</details>

<details>
<summary><b>Переменные окружения</b></summary>

<br>

Переопределяют значения из файла настроек, что удобно в Docker.

<table>
<tr><th width="560">Переменная</th><th width="440">Параметр</th></tr>
<tr><td><code>RAYCAT_SUBSCRIPTION</code>, <code>RAYCAT_SUBSCRIPTION_FILE</code></td><td>ссылка первой подписки или файл с ней</td></tr>
<tr><td><code>RAYCAT_APP</code>, <code>RAYCAT_PLATFORM</code></td><td>приложение и платформа первой подписки</td></tr>
<tr><td><code>RAYCAT_MODE</code>, <code>RAYCAT_KILL_SWITCH</code>, <code>RAYCAT_LAN</code>, <code>RAYCAT_LISTEN</code></td><td>режим работы</td></tr>
<tr><td><code>RAYCAT_PROXY_AUTH</code>, <code>RAYCAT_PROXY_AUTH_FILE</code></td><td>логин и пароль прокси: <code>логин:пароль</code>, логин 1–128, пароль 8–128 символов</td></tr>
<tr><td><code>RAYCAT_SEED</code>, <code>RAYCAT_LOG</code></td><td>устройство и уровень журнала</td></tr>
<tr><td><code>RAYCAT_DNS</code></td><td>DNS-серверы для служебных HTTP-запросов raycat (подписки, проверка узлов) вместо <code>/etc/resolv.conf</code>, формат <code>ip[,ip]</code>; без него при отсутствии пригодного сервера используется <code>1.1.1.1</code>/<code>8.8.8.8</code> с предупреждением. На <code>[dns].resolvers</code> для xray/fakedns не влияет</td></tr>
<tr><td><code>RAYCAT_CONFIG</code>, <code>RAYCAT_STATE_DIR</code>, <code>RAYCAT_SOCKET</code></td><td>пути</td></tr>
</table>

<code>[dns].resolvers</code> задаёт DNS только для xray и fakedns; служебные HTTP-запросы raycat берут серверы из <code>RAYCAT_DNS</code> или <code>/etc/resolv.conf</code>.

</details>

<details>
<summary><b>Устранение неполадок</b></summary>

<br>

**Провайдер не выдаёт узлы.** Выполните `sudo raycat fetch <подписка>`: команда покажет ответ провайдера. Ошибки 403 и 404 обычно означают, что требуется другое приложение или платформа. Также возможны исчерпанный лимит устройств или истёкший срок подписки.

**`raycat status` сообщает, что демон не запущен.** Проверьте `sudo systemctl status raycat` и `journalctl -u raycat -n 100`. Клиентские команды выполняются через `sudo`.

**Нужно понять, что именно не работает.** `sudo raycat doctor` проверит настройки и права файла, каталог состояния и machine-id, ответ демона, xray и кэшированный конфиг, правила перехвата, утечку DNS Docker в режиме шлюза и производительность. Команда ничего не создаёт и не меняет, работает даже с битым файлом настроек, не печатает ссылки подписок и ключи. `raycat doctor --json` выводит поля `ok`, `failures`, `warnings` и `checks`; у каждой проверки есть `group`, `name`, `title`, `status` (`ok`, `warn`, `fail`), `message` и необязательное `hint`. Код возврата 1 при ошибках; предупреждения код не меняют. Запускайте через `sudo`, иначе служба и кэш от root могут быть недоступны.

**Куда пойдёт домен или адрес?** `sudo raycat route example.ru` покажет без сети и запущенного демона, какое правило сработало: встроенные приватные сети, свои `[[routing.rule]]` по порядку, пресет «Россия напрямую», профиль провайдера из кэша подписок, выход из `[[exit]]` по источнику или балансировщик `auto` по умолчанию. Для IP-адреса учитываются `ips`-правила и приватные сети; для домена только `domains` с точной границей метки (`*.example.ru` не ловит `notexample.ru`). `--source IP` выбирает выход по адресу источника. `--json` выводит поля `target`, `kind`, `source`, `action`, `via`, `layer`, `rule_index`, `matcher`, `reason`, `node`, `provider`, `order`; пустые необязательные поля опускаются. Запускайте с `sudo`: без него кэш подписок службы не читается и правила провайдера не видны.

**После аварийной остановки остались правила перехвата.** Демон снимает их сам при штатной остановке, а установщик — при удалении. Если процесс убили (`kill -9`, OOM, сбой питания), выполните вручную:

```sh
sudo systemctl stop raycat
sudo raycat netfilter cleanup
```

`netfilter cleanup` идемпотентна и не требует xray и подписок: имя таблицы nftables, метка перехвата и таблица маршрутизации фиксированы, а `/etc/raycat/config.toml` читается только для проверки (если файл не читается, выводится предупреждение и используются значения по умолчанию).

**Второй экземпляр не запускается.** Правилами перехвата владеет один процесс в одном сетевом пространстве имён: демон всё время работы держит привилегированный TCP-порт 1023 на `127.0.0.1` (нужен `CAP_NET_BIND_SERVICE`). Ядро атомарно выдаёт порт одному владельцу и освобождает его при завершении процесса, поэтому после аварии блокировка не зависает; непривилегированный пользователь в том же netns занять порт не может (если `net.ipv4.ip_unprivileged_port_start` не ниже 1024 — так по умолчанию на хосте и в примере Docker с `sysctls`). Файла блокировки нет, а область действия — один netns. В Docker у каждого контейнера свой netns, поэтому блокировки независимы; общий netns бывает только при `network_mode: host`, `network_mode: service:<сервис>` или `network_mode: container:<контейнер>` (например, `service:raycat`). Остановите лишний экземпляр в том же netns: `sudo systemctl stop raycat` или `docker stop …`. Поэтому в режиме `gateway` порт `1023` нельзя указывать в `[[exit]].listen`.

**Шлюз в Docker не запускается.** Требуются `cap_add: [NET_ADMIN, NET_BIND_SERVICE]` и `dns: [1.1.1.1]`, как в примере.

**Настройки из интерфейса не сохраняются в Docker.** Монтируйте каталог, а не отдельный файл, как в примере.

**Низкая скорость на Raspberry Pi 3 и 4.** Эти процессоры не поддерживают аппаратное ускорение AES. Установщик выбирает подходящую сборку автоматически, включая `-noaes` для arm64 и armv7; 32-битный Pi (armv7) ставьте установщиком или из архива. Docker-образы есть только для amd64 и arm64, а тег `-noaes` — только для arm64: на 64-битном Pi используйте, например, `:latest-noaes`.

</details>

<details>
<summary><b>Обновления и проверка сборок</b></summary>

<br>

Выпуски выходят по двум каналам. `dev` собирается из каждого изменения, `stable` выпускается автоматически после выдержки сборки на канале dev. Обновления Xray-core и исправления уязвимостей выпускаются без выдержки. Для обновления установки на сервере повторите команду установки, настройки сохраняются. Перед перезапуском установщик проверяет, что новый raycat читает настройки. Если настройки не приняты или служба не поднялась, бинарники и юнит возвращаются к прежней версии, служба запускается снова, а установка завершается с кодом ошибки. При первой установке прежней версии нет, поэтому установщик только сообщает об ошибке. Удаление: `curl -fsSL https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/install.sh | sudo sh -s -- --uninstall` (или скачайте `install.sh` и выполните `sudo sh install.sh --uninstall`).

Архивы и образы подписаны аттестациями GitHub. Для проверки архивов войдите в GitHub CLI (`gh auth login`), а для образа из ghcr.io — в реестр (`docker login ghcr.io`):

```sh
gh auth login
gh attestation verify raycat-X.Y.Z-x86_64-linux-musl.tar.gz --repo raycat-app/raycat
docker login ghcr.io
gh attestation verify oci://ghcr.io/raycat-app/raycat:latest --repo raycat-app/raycat
```

</details>

<p align="right"><a href="#raycat">наверх</a></p>

## Поддержка

Вопросы обсуждаются в [Discussions](https://github.com/raycat-app/raycat/discussions), об ошибках сообщайте в [Issues](https://github.com/raycat-app/raycat/issues). Не публикуйте ссылку подписки и вывод `raycat identity`. Об уязвимостях сообщайте [приватно](https://github.com/raycat-app/raycat/security/advisories/new).

Распространяется по лицензии [MIT](../LICENSE).

## Основано на

[![Rust](https://img.shields.io/badge/Rust-2d333b?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/) [![Xray-core](https://img.shields.io/badge/Xray--core-2d333b?style=flat-square)](https://github.com/XTLS/Xray-core) [![Ratatui](https://img.shields.io/badge/Ratatui-2d333b?style=flat-square)](https://ratatui.rs/)
