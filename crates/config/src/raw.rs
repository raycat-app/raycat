use std::collections::BTreeSet;

use serde::Deserialize;

#[derive(Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(
    feature = "schema",
    schemars(
        title = "Настройки raycat",
        description = "Файл настроек raycat в формате TOML.",
        extend("$id" = "https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/config.schema.json"),
        extend("required" = ["subscription"]),
    )
)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Raw {
    /// Что сообщается провайдеру об устройстве.
    pub(crate) device: RawDevice,
    /// Подписки (`[[subscription]]`): первая основная, остальные резервные. Нужна хотя бы одна, если подписка не задана переменными окружения.
    #[cfg_attr(feature = "schema", schemars(extend("minItems" = 1)))]
    pub(crate) subscription: Vec<RawSubscription>,
    /// Выбор узла: проверки доступности, переключение, закрепление.
    pub(crate) selection: RawSelection,
    /// Режим работы: прокси или шлюз.
    pub(crate) mode: RawMode,
    /// DNS-серверы для xray и fakedns. Служебные HTTP-запросы raycat (подписки, проверка узлов) их не используют: для них есть переменная окружения `RAYCAT_DNS`.
    pub(crate) dns: RawDns,
    /// Маршрутизация, которую присылает провайдер.
    pub(crate) routing: RawRouting,
    /// Дополнительные выходы (`[[exit]]`): отдельный прокси-порт через выбранную подписку или узел. До 32 выходов.
    #[cfg_attr(feature = "schema", schemars(extend("maxItems" = 32)))]
    pub(crate) exit: Vec<RawExit>,
    /// Исполняемый файл и параметры xray.
    pub(crate) xray: RawXray,
    /// Журнал.
    pub(crate) log: RawLog,
    /// Переменные окружения, которые задали значения (например `RAYCAT_LAN`).
    #[cfg_attr(feature = "schema", schemars(skip))]
    #[serde(skip)]
    pub(crate) from_env: BTreeSet<&'static str>,
}

#[derive(Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub(crate) struct RawDevice {
    /// Слово, по которому провайдер узнаёт устройство на любом сервере. Не задано: raycat создаёт машинный идентификатор сам. Непустая строка до 256 символов; нельзя вместе с `machine_id`.
    pub(crate) seed: Option<String>,
    /// Идентификатор устройства из 32 шестнадцатеричных символов, если провайдер его уже знает. Не задано: raycat создаёт его сам.
    pub(crate) machine_id: Option<String>,
    /// Имя компьютера в заголовках запроса к провайдеру. Не задано: значение выбирает raycat. Непустая строка до 128 символов, без управляющих символов.
    pub(crate) hostname: Option<String>,
    /// Модель устройства в заголовках запроса к провайдеру. Не задано: значение выбирает raycat. Непустая строка до 128 символов, без управляющих символов.
    pub(crate) model: Option<String>,
    /// Производитель устройства в заголовках запроса к провайдеру. Не задано: значение выбирает raycat. Непустая строка до 128 символов, без управляющих символов.
    pub(crate) manufacturer: Option<String>,
    /// Версия операционной системы в заголовках запроса к провайдеру. Не задано: значение выбирает raycat. Непустая строка до 128 символов, без управляющих символов.
    pub(crate) os_version: Option<String>,
    /// Язык системы в заголовках запроса к провайдеру, например `ru`. Не задано: значение выбирает raycat. Непустая строка до 128 символов, без управляющих символов.
    pub(crate) locale: Option<String>,
}

#[derive(Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(
    feature = "schema",
    schemars(
        extend("required" = ["app", "platform"]),
        extend(
            "oneOf" = [
                { "required": ["url"] },
                { "required": ["url_file"] }
            ]
        ),
        extend(
            "dependentRequired" = {
                "url": ["app", "platform"],
                "url_file": ["app", "platform"]
            }
        ),
        extend(
            "allOf" = [
                {
                    "if": {
                        "properties": { "app": { "const": "happ" } },
                        "required": ["app"]
                    },
                    "then": {
                        "properties": { "platform": { "enum": ["windows", "android"] } }
                    }
                },
                {
                    "if": {
                        "properties": { "app": { "const": "incy" } },
                        "required": ["app"]
                    },
                    "then": {
                        "properties": { "platform": { "enum": ["android", "desktop"] } }
                    }
                }
            ]
        ),
    )
)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawSubscription {
    /// Имя подписки для команд и `selection.pin`: от 1 до 64 символов, без `/` и управляющих символов. Имена не повторяются. Не задано: `main` для первой подписки, `backup` для второй, дальше `3`, `4`…
    pub(crate) name: Option<String>,
    /// Ссылка подписки: `https://…` (`http://` только с `allow_http = true`), до 2048 символов, без логина и пароля. Обязательна, если не задан `url_file`. Это секрет.
    pub(crate) url: Option<String>,
    /// Путь к файлу с одной ссылкой (до 4 килобайт), например Docker secret. Вместе с `url` не задаётся.
    pub(crate) url_file: Option<String>,
    /// Разрешает `http://` для этой подписки. По умолчанию `false`: по http ссылка и ответ передаются открыто.
    pub(crate) allow_http: Option<bool>,
    /// Приложение, которое имитирует raycat: `happ` или `incy`. Обязательно.
    #[cfg_attr(feature = "schema", schemars(extend("enum" = ["happ", "incy"])))]
    pub(crate) app: Option<String>,
    /// Платформа, которую имитирует raycat: `windows`, `android` или `desktop`. Для `happ` доступны `windows` и `android`, для `incy` — `android` и `desktop`. Обязательно.
    #[cfg_attr(feature = "schema", schemars(extend("enum" = ["windows", "android", "desktop"])))]
    pub(crate) platform: Option<String>,
    /// Собственное устройство для этой подписки вместо `device.seed`. Непустая строка до 256 символов.
    pub(crate) seed: Option<String>,
    /// Как часто обновлять подписку, например `12h`: от `10m` до `30d`. Не задано: интервал из ответа провайдера, а если его нет, `12h`.
    pub(crate) update_interval: Option<String>,
    /// Белый список масок имён узлов: `*` — любое число символов, `?` — один символ, регистр не важен. Пусто — все узлы. До 256 масок.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(extend("maxItems" = 256)))]
    pub(crate) allow: Vec<String>,
    /// Чёрный список масок: узлы, подходящие под маску, не используются. До 256 масок.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(extend("maxItems" = 256)))]
    pub(crate) deny: Vec<String>,
    /// Предпочтительные маски узлов по порядку: чем раньше маска, тем выше приоритет. До 256 масок.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(extend("maxItems" = 256)))]
    pub(crate) priority: Vec<String>,
}

#[derive(Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub(crate) struct RawSelection {
    /// Адрес для проверки доступности узлов: `https://` или `http://`. По умолчанию `https://www.gstatic.com/generate_204`.
    pub(crate) check_url: Option<String>,
    /// Как часто проверять узлы, например `30s`: от `5s` до `10m`. По умолчанию `30s`.
    pub(crate) check_interval: Option<String>,
    /// Сколько проверок подряд без ответа делают узел недоступным: целое от 1 до 20. По умолчанию 3.
    #[cfg_attr(feature = "schema", schemars(extend("minimum" = 1, "maximum" = 20)))]
    pub(crate) failures: Option<i64>,
    /// На сколько узел того же приоритета должен быть быстрее текущего, чтобы переключиться, например `150ms`: от `0ms` до `60s`. По умолчанию `150ms`.
    pub(crate) switch_gain: Option<String>,
    /// Сколько приоритетный узел должен непрерывно работать, прежде чем на него вернуться, например `5m`: от `0ms` до `24h`. По умолчанию `5m`.
    pub(crate) return_delay: Option<String>,
    /// Учитывать свежие замеры скорости при выборе и переключении узла. По умолчанию `true`.
    pub(crate) prefer_speed: Option<bool>,
    /// Сколько времени замер скорости считается свежим, например `6h`: от `1m` до `7d`. По умолчанию `6h`.
    pub(crate) speed_ttl: Option<String>,
    /// Закреплённый узел в виде `имя подписки/имя узла`, например `основная/NL-1`. Подписка должна быть в настройках.
    pub(crate) pin: Option<String>,
}

#[derive(Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(
    feature = "schema",
    schemars(
        extend("required" = ["name", "listen"]),
        extend(
            "oneOf" = [
                { "required": ["subscription"] },
                { "required": ["node"] }
            ]
        ),
    )
)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawExit {
    /// Имя выхода для журнала и вывода команд: от 1 до 64 символов, без `/` и управляющих символов. Имена выходов не повторяются.
    pub(crate) name: Option<String>,
    /// Адрес mixed-прокси выхода: только петлевой, например `127.0.0.1:7891`; порт ненулевой, не занят другим выходом и `mode.listen`. В режиме `gateway` нельзя занимать порты `1023` (блокировка правил перехвата) и `12345` (прозрачный перехват).
    pub(crate) listen: Option<String>,
    /// Подсети источников в режиме шлюза, только IPv4, например `192.168.1.50/32`: трафик этих адресов идёт через выход. До 32 подсетей, сети не пересекаются. Действует только в режиме `gateway`.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(extend("maxItems" = 32)))]
    pub(crate) sources: Vec<String>,
    /// Имя подписки, все узлы которой образуют выход. Вместе с `node` не задаётся.
    pub(crate) subscription: Option<String>,
    /// Один узел выхода в виде `имя подписки/имя узла`, например `main/NL-1`. Вместе с `subscription` не задаётся.
    pub(crate) node: Option<String>,
}

#[derive(Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub(crate) struct RawMode {
    /// Режим работы: `proxy` — прокси для программ на сервере, `gateway` — шлюз, через который идёт весь трафик сервера. По умолчанию `proxy`.
    #[cfg_attr(feature = "schema", schemars(extend("enum" = ["proxy", "gateway"])))]
    #[serde(rename = "type")]
    pub(crate) kind: Option<String>,
    /// Адрес прокси в режиме `proxy`, например `127.0.0.1:7890`. По умолчанию `127.0.0.1:7890`; порт `0` недопустим.
    pub(crate) listen: Option<String>,
    /// Блокировать трафик, когда VPN недоступен, — только в режиме `gateway`. По умолчанию `true`.
    pub(crate) kill_switch: Option<bool>,
    /// Пропускать через шлюз устройства локальной сети — только в режиме `gateway`. По умолчанию `false`.
    pub(crate) lan: Option<bool>,
    /// Интерфейс, с которого приходят пакеты устройств сети, например `br-lan`. Не задано: частный интерфейс без маршрута по умолчанию; при нескольких кандидатах нужен явный выбор. Действует только при `lan = true`.
    pub(crate) lan_interface: Option<String>,
    /// Подсети устройств в виде CIDR, например `192.168.1.0/24`: от 1 до 32, только `IPv4`. Не задано: подсети интерфейса. Действует только при `lan = true`.
    #[cfg_attr(feature = "schema", schemars(extend("minItems" = 1, "maxItems" = 32)))]
    pub(crate) lan_subnets: Option<Vec<String>>,
    /// Вход в прокси: `off` или `логин:пароль`: логин от 1 до 128 символов, пароль от 8 до 128 символов. Обязателен, если прокси слушает не петлевой адрес, например `0.0.0.0`; `off` снимает это требование. Нельзя вместе с `auth_file`. Это секрет.
    pub(crate) auth: Option<String>,
    /// Путь к файлу (до 1 килобайта) с `off` или `логин:пароль`: то же, что `auth`, но значение читается из файла. Нельзя вместе с `auth`.
    pub(crate) auth_file: Option<String>,
}

/// DNS-серверы для самого xray и fakedns; служебные HTTP-запросы raycat используют `RAYCAT_DNS` или `/etc/resolv.conf`.
#[derive(Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub(crate) struct RawDns {
    /// IP-адреса DNS-серверов для xray и fakedns: от 1 до 8. По умолчанию `1.1.1.1` и `8.8.8.8`. Не влияет на служебные HTTP-запросы raycat (`RAYCAT_DNS`).
    #[cfg_attr(feature = "schema", schemars(extend("minItems" = 1, "maxItems" = 8)))]
    pub(crate) resolvers: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub(crate) struct RawRouting {
    /// Применять маршрутизацию, которую присылает провайдер. По умолчанию `false`.
    pub(crate) provider: Option<bool>,
    /// Пресет «Россия напрямую»: российские домены и подсети идут мимо VPN. По умолчанию `false`.
    pub(crate) ru_direct: Option<bool>,
    /// Свои правила (`[[routing.rule]]`): проверяются сверху вниз, применяется первое подошедшее. До 256 правил.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(extend("maxItems" = 256)))]
    pub(crate) rule: Vec<RawRule>,
}

#[derive(Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(
    feature = "schema",
    schemars(
        extend("required" = ["action"]),
        extend(
            "anyOf" = [
                {
                    "required": ["domains"],
                    "properties": { "domains": { "minItems": 1 } }
                },
                {
                    "required": ["ips"],
                    "properties": { "ips": { "minItems": 1 } }
                }
            ]
        ),
        extend(
            "dependentRequired" = {
                "domains": ["action"],
                "ips": ["action"]
            }
        ),
    )
)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawRule {
    /// Домены: `example.ru` — только это имя; `*.example.ru` — сам домен и все его поддомены. Без `http://`, пути и порта; только латинские буквы, цифры и «-» (кириллицу записывайте в punycode, например `xn--p1ai`). До 4096 записей.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(extend("maxItems" = 4096)))]
    pub(crate) domains: Vec<String>,
    /// IP-адреса и подсети IPv4 или IPv6: `203.0.113.0/24`, `2001:db8::/32`, одиночный адрес `198.51.100.7`. До 4096 записей.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(extend("maxItems" = 4096)))]
    pub(crate) ips: Vec<String>,
    /// Что делать с трафиком: `direct` — напрямую, мимо VPN; `proxy` — через VPN; `block` — заблокировать. Обязательно. Нужен хотя бы один из ключей `domains` или `ips`.
    #[cfg_attr(feature = "schema", schemars(extend("enum" = ["direct", "proxy", "block"])))]
    pub(crate) action: Option<String>,
}

#[derive(Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub(crate) struct RawXray {
    /// Абсолютный путь к исполняемому файлу xray, например `/usr/libexec/raycat/xray`. По умолчанию `/usr/libexec/raycat/xray`. При запуске от root файл должен принадлежать root, быть исполняемым (обычно 0755), без права записи для группы и всех, а каталоги в пути — без записи для всех.
    #[cfg_attr(feature = "schema", schemars(extend("pattern" = "^/")))]
    pub(crate) path: Option<String>,
    /// Лимит памяти процесса xray, например `96MiB`: от `16MiB` до `16GiB`. По умолчанию `96MiB`. Единицы: `B`, `KiB`, `MiB`, `GiB`.
    pub(crate) memory_limit: Option<String>,
    /// Алгоритм управления перегрузкой TCP: `auto` (BBR, если хост это позволяет), `off` или имя алгоритма ядра, например `bbr` или `cubic`. До 15 символов: латиница, цифры, «-» и «_». По умолчанию `auto`.
    #[cfg_attr(feature = "schema", schemars(extend("pattern" = "^[A-Za-z0-9_-]{1,15}$")))]
    pub(crate) tcp_congestion: Option<String>,
    /// Число параллельных соединений XHTTP: целое от 1 до 16. Не задано: как у провайдера.
    #[cfg_attr(feature = "schema", schemars(extend("minimum" = 1, "maximum" = 16)))]
    pub(crate) xhttp_connections: Option<i64>,
}

#[derive(Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub(crate) struct RawLog {
    /// Уровень журнала: `error`, `warn`, `info` или `debug`. По умолчанию `info`.
    #[cfg_attr(feature = "schema", schemars(extend("enum" = ["error", "warn", "info", "debug"])))]
    pub(crate) level: Option<String>,
}
