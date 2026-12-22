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

Подписка запрашивается так же, как это делают Happ (Windows и Android) и INCY (Android и Desktop), поэтому raycat работает и с провайдерами, которые выдают подписку только своим приложениям. Туннель строится на [Xray-core](https://github.com/XTLS/Xray-core). Поддерживаются резервные подписки, автоматический выбор узла при сбое, выбор узла по скорости, исключение узлов по маскам и прямой доступ к российским ресурсам. Если доступных узлов нет, killswitch блокирует трафик мимо VPN.

## Установка

### Docker

Через VPN направляются только контейнеры, подключённые к raycat. Остальные контейнеры и сам сервер работают без изменений.

`raycat/config.toml`:

```toml
[[subscription]]
url = "https://…"       # ссылка подписки
app = "happ"            # приложение, которое принимает провайдер: happ или incy
platform = "windows"    # windows или android (для incy: android или desktop)

[mode]
type = "gateway"
```

> [!CAUTION]
> Ссылка подписки равнозначна паролю. Не публикуйте её и не храните в открытых репозиториях.

`compose.yml` рядом с каталогом `raycat`, где `app` означает ваше приложение:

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

Контейнеры без `network_mode: service:raycat` в bridge-сети через VPN не идут. При включённом killswitch служба на хосте блокирует их пересылаемый трафик, а не направляет в VPN.

```sh
chmod 600 raycat/config.toml   # в файле ссылка подписки
docker compose up -d
docker compose exec raycat raycat tui
```

### Служба на сервере

```sh
curl -fsSL https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/install.sh | sudo sh
sudo raycat init --force      # ссылка вводится скрыто; мастер спросит приложение, платформу и режим
sudo systemctl start raycat
sudo raycat tui
```

Для неинтерактивной настройки используйте `init --force` с `--subscription-file` (путь или `-` для stdin) и флагами `--app`, `--platform`, `--mode`. Установщик всегда проверяет контрольную сумму архива; если `gh` установлен и авторизован, он также проверяет происхождение через `gh attestation verify`, а без `gh` или входа пропускает эту проверку с предупреждением. Отключить проверку происхождения: `--no-attestation`, сделать её обязательной: `--require-attestation`.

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
> Killswitch действует в режиме `gateway`: без туннеля трафик и DNS-запросы не выходят наружу. Демон возвращает пропавшие правила перехвата при следующей проверке, а помеченные пакеты до этого отбрасывает blackhole-правило. В режиме `proxy` программы, не использующие прокси, обращаются в сеть напрямую.

Сборки доступны для x86_64, arm64 и armv7, включая Raspberry Pi. Docker-образы есть для amd64 и arm64.

<p align="right"><a href="#raycat">наверх</a></p>

## Управление

`raycat tui` выводит состояние, узлы, подписки, журнал и настройки на одном экране и поддерживает мышь. Основные настройки изменяются прямо в интерфейсе.

<p align="center">
  <img src="assets/tui-nodes.png" alt="raycat tui: узлы" width="49%">
  <img src="assets/tui-settings.png" alt="raycat tui: настройки" width="49%">
</p>

Основные действия доступны и в интерфейсе, и из командной строки. Команды в таблице выполняются на сервере через `sudo` (в Docker через `docker compose exec raycat …`).

<table>
<tr><th width="360">Действие</th><th width="340">В <code>raycat tui</code></th><th width="320">Команда</th></tr>
<tr><td>Состояние туннеля и подписок</td><td>вкладка <kbd>1</kbd> «Обзор»</td><td><code>raycat status</code></td></tr>
<tr><td>Список узлов</td><td>вкладка <kbd>2</kbd> «Узлы»</td><td><code>raycat nodes</code></td></tr>
<tr><td>Закрепить узел</td><td>вкладка <kbd>2</kbd> «Узлы», <kbd>p</kbd></td><td><code>raycat use &lt;узел&gt;</code></td></tr>
<tr><td>Вернуть автоматический выбор</td><td><kbd>a</kbd> с любой вкладки</td><td><code>raycat use auto</code></td></tr>
<tr><td>Обновить подписки</td><td><kbd>u</kbd> с любой вкладки; на вкладке «Подписки» выбранную</td><td><code>raycat update</code></td></tr>
<tr><td>Проверить скорость</td><td>вкладка <kbd>1</kbd>, <kbd>s</kbd>; для выбранного узла вкладка <kbd>2</kbd>, <kbd>t</kbd></td><td><code>raycat speedtest</code></td></tr>
<tr><td>Фильтр узлов по подписке</td><td>вкладка <kbd>2</kbd> «Узлы», <kbd>s</kbd></td><td><code>raycat nodes --subscription &lt;имя&gt;</code></td></tr>
<tr><td>Исключить узел из автовыбора</td><td>вкладка <kbd>2</kbd> «Узлы», <kbd>x</kbd></td><td>маска <code>deny</code> в настройках подписки</td></tr>
<tr><td>Изменить маски подписки</td><td>вкладка <kbd>3</kbd> «Подписки», <kbd>m</kbd></td><td><code>allow</code>, <code>deny</code> и <code>priority</code> в файле настроек</td></tr>
<tr><td>Изменить настройки</td><td>вкладка <kbd>5</kbd></td><td>файл настроек и <code>raycat reload</code></td></tr>
<tr><td>Проверить файл настроек</td><td>—</td><td><code>sudo raycat check</code></td></tr>
<tr><td>Диагностика настроек, состояния, демона, xray и шлюза</td><td>—</td><td><code>sudo raycat doctor</code></td></tr>
<tr><td>Объяснить маршрут домена или IP</td><td>—</td><td><code>sudo raycat route &lt;домен|IP&gt;</code></td></tr>
<tr><td>Снять правила после аварии</td><td>—</td><td><code>sudo systemctl stop raycat; sudo raycat netfilter cleanup</code></td></tr>
</table>

Остальные клавиши показывает <kbd>?</kbd> в интерфейсе, остальные команды: `raycat --help`.

<p align="right"><a href="#raycat">наверх</a></p>

## Настройки

Настройки хранятся в одном файле: `/etc/raycat/config.toml` на сервере или `raycat/config.toml` в примере с Docker. Все параметры с пояснениями приведены в [примере настроек](../deploy/config.example.toml). При опечатке в названии параметра raycat предлагает правильный вариант. Схема проверяет совместимость `app` и `platform`: для `happ` доступны `windows` и `android`, для `incy` доступны `android` и `desktop`.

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

Узлы выбираются по порядку подписок и маскам `priority`, затем по свежим замерам скорости, затем по задержке. Замер считается свежим в течение `selection.speed_ttl` (по умолчанию 6 часов); `prefer_speed = false` отключает учёт скорости. `sudo raycat speedtest --all` измеряет живые узлы по очереди. Параметры меняются на вкладке «Настройки».

</details>

<details>
<summary><b>Дополнительные выходы</b></summary>

<br>

Блок `[[exit]]` создаёт отдельный прокси-порт на петлевом адресе, а в режиме `gateway` также направляет трафик выбранных адресов через одну подписку или один узел.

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

`listen` принимает только петлевой адрес, порты выходов не повторяются. Поля `subscription` и `node` взаимоисключающие. В режиме `gateway` поле `sources` принимает только IPv4-подсети, они не должны пересекаться. Всего можно задать до 32 выходов. Если узлы выхода не найдены, его трафик идёт через обычный автовыбор.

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

На хосте с несколькими интерфейсами укажите `lan_interface` явно. На устройстве или в DHCP маршрутизатора укажите адрес сервера как шлюз и DNS-сервер. Включать `ip_forward` не требуется, SSH и другие службы хоста продолжают работать. `sudo raycat check` показывает перехватываемый интерфейс и подсети.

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
<tr><td><code>RAYCAT_PROXY_AUTH</code>, <code>RAYCAT_PROXY_AUTH_FILE</code></td><td>логин и пароль прокси</td></tr>
<tr><td><code>RAYCAT_SEED</code>, <code>RAYCAT_LOG</code></td><td>устройство и уровень журнала</td></tr>
<tr><td><code>RAYCAT_DNS</code></td><td>DNS для служебных запросов raycat, формат <code>ip[,ip]</code></td></tr>
<tr><td><code>RAYCAT_CONFIG</code>, <code>RAYCAT_STATE_DIR</code>, <code>RAYCAT_SOCKET</code></td><td>пути</td></tr>
</table>

</details>

<details>
<summary><b>Устранение неполадок</b></summary>

<br>

**Провайдер не выдаёт узлы.** Выполните `sudo raycat fetch <подписка>`: команда покажет ответ провайдера. Ошибки 403 и 404 обычно означают, что требуется другое приложение или платформа. Также возможны исчерпанный лимит устройств или истёкший срок подписки.

**`raycat status` сообщает, что демон не запущен.** Проверьте `sudo systemctl status raycat` и `journalctl -u raycat -n 100`.

**Нужно понять, что не работает.** `sudo raycat doctor` проверит настройки, права, каталог состояния, демона, xray, правила перехвата и производительность. Команда ничего не меняет и не печатает секреты; `--json` выводит отчёт для скриптов.

**Куда пойдёт домен или адрес.** `sudo raycat route example.ru` покажет сработавшее правило, включая `[[exit]]` и профиль провайдера. Для выбора выхода по адресу источника используйте `--source IP`, для машинного вывода: `--json`.

**После аварийной остановки остались правила перехвата.** Остановите службу и очистите правила:

```sh
sudo systemctl stop raycat
sudo raycat netfilter cleanup
```

**Второй экземпляр не запускается.** Правилами перехвата в одном сетевом пространстве имён владеет только один демон raycat.

**Шлюз в Docker не запускается.** Требуются `cap_add: [NET_ADMIN, NET_BIND_SERVICE]`, `sysctls` из примера и `dns: [1.1.1.1]`.

**Настройки из интерфейса не сохраняются в Docker.** Монтируйте каталог, а не отдельный файл, как в примере.

**Низкая скорость на Raspberry Pi 3 и 4.** Эти процессоры не поддерживают аппаратное ускорение AES. Установщик выбирает сборку с `-noaes` автоматически. Docker-образы есть для amd64 и arm64, тег `-noaes` есть для arm64.

</details>

<details>
<summary><b>Обновления и проверка сборок</b></summary>

<br>

Выпуски выходят по двум каналам. `dev` собирается из каждого изменения, `stable` выпускается автоматически после выдержки сборки на канале dev. Обновления Xray-core и исправления уязвимостей выпускаются без выдержки. Для обновления установки на сервере повторите команду установки, настройки сохраняются. Перед перезапуском установщик проверяет, что новый raycat читает настройки, и откатывает файлы при ошибке. Удаление: `curl -fsSL https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/install.sh | sudo sh -s -- --uninstall`.

Архивы и образы подписаны аттестациями GitHub. Проверить архив:

```sh
gh attestation verify raycat-X.Y.Z-x86_64-linux-musl.tar.gz --repo raycat-app/raycat
```

</details>

<p align="right"><a href="#raycat">наверх</a></p>

## Поддержка

Вопросы обсуждаются в [Discussions](https://github.com/raycat-app/raycat/discussions), об ошибках сообщайте в [Issues](https://github.com/raycat-app/raycat/issues). Не публикуйте ссылку подписки и вывод `raycat identity`. Об уязвимостях сообщайте [приватно](https://github.com/raycat-app/raycat/security/advisories/new).

Распространяется по лицензии [MIT](../LICENSE).

## Основано на

[![Rust](https://img.shields.io/badge/Rust-2d333b?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/) [![Xray-core](https://img.shields.io/badge/Xray--core-2d333b?style=flat-square)](https://github.com/XTLS/Xray-core) [![Ratatui](https://img.shields.io/badge/Ratatui-2d333b?style=flat-square)](https://ratatui.rs/)
