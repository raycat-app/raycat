//! Получение подписки: запрос как у приложения, перенаправления, запасные адреса,
//! проверка ответа и запись в кэш.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use jiff::tz::TimeZone;
use raycat_config::{Config, Platform as ConfigPlatform, Subscription};
use raycat_emulation::{Arch, Device, Emulation, Platform, machine_id_from_seed};
use raycat_http::{Client, Request, Response, Scheme, Url, redact};
use raycat_subscription::{Analysis, Problem, ProviderInfo, Routing, analyze};
use raycat_xray::Node;

use crate::log::{self, Latch, Level, hide, info, warn};
use crate::plan;
use crate::schedule::{after_retry_header, interval, is_outage, rejected_delay, retry_delay};
use crate::store::{Store, SubState};
use crate::util::{fnv1a, format_bytes, format_date, now_unix, scrub};

const MAX_REDIRECTS: usize = 5;
const MAX_BODY: usize = 8 * 1024 * 1024;
/// Один бюджет на всё обновление: адреса, перенаправления и чтение тел. Раньше столько
/// ждал каждый запрос, и серия из шести адресов растягивалась на минуты.
pub(crate) const REFRESH_BUDGET: Duration = Duration::from_secs(90);
/// Разброс первых запросов после рестарта: панели не опрашиваются все в одну секунду.
const RESUME_JITTER: u64 = 60;
/// Сколько действует переезд провайдера, если настроенный адрес так и не ответил.
const REPLACED_TTL: u64 = 30 * 24 * 3_600;

/// Откуда взят идентификатор эмулируемого устройства.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    SubscriptionSeed,
    DeviceSeed,
    MachineId,
    StateFile,
}

impl Origin {
    pub(crate) fn describe(self) -> &'static str {
        match self {
            Self::SubscriptionSeed => "seed подписки",
            Self::DeviceSeed => "seed из раздела [device]",
            Self::MachineId => "machine_id из раздела [device]",
            Self::StateFile => "файл machine-id в каталоге состояния",
        }
    }
}

fn machine_id_for(config: &Config, subscription: &Subscription, stored: &str) -> (String, Origin) {
    if let Some(seed) = &subscription.seed {
        return (
            machine_id_from_seed(seed.expose()),
            Origin::SubscriptionSeed,
        );
    }
    if let Some(seed) = &config.device.seed {
        return (machine_id_from_seed(seed.expose()), Origin::DeviceSeed);
    }
    if let Some(id) = &config.device.machine_id {
        return (id.expose().to_owned(), Origin::MachineId);
    }
    (stored.to_owned(), Origin::StateFile)
}

fn system_locale() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
        .unwrap_or_default()
}

fn emulated_device(config: &Config, machine_id: String) -> Device {
    let device = &config.device;
    Device {
        machine_id,
        hostname: device.hostname.clone(),
        model: device.model.clone(),
        manufacturer: device.manufacturer.clone(),
        os_version: device.os_version.clone(),
        hwid: None,
        locale: device.locale.clone().unwrap_or_else(system_locale),
    }
}

fn emulated_platform(platform: ConfigPlatform) -> Platform {
    match platform {
        ConfigPlatform::Windows => Platform::Windows,
        ConfigPlatform::Android => Platform::Android,
        ConfigPlatform::Desktop => Platform::Desktop,
    }
}

fn parse_url(text: &str) -> Option<Url> {
    Url::parse(text).ok()
}

/// Отпечаток подписки для кэша: ссылка, приложение и платформа. От machine-id не зависит.
fn fingerprint(subscription: &Subscription) -> String {
    format!(
        "{:016x}",
        fnv1a(
            format!(
                "{}\0{}\0{}",
                subscription.url.expose(),
                subscription.app.as_str(),
                subscription.platform.as_str()
            )
            .as_bytes()
        )
    )
}

/// Одна подписка из настроек вместе с её эмулируемым устройством и клиентом.
pub(crate) struct Source {
    config: Subscription,
    /// Ссылки всех настроенных подписок: их секретные части вычищаются из текстов
    /// провайдера и ошибок до записи в журнал и API.
    urls: Vec<String>,
    emulation: Emulation,
    client: Client,
    fingerprint: String,
    origin: Origin,
    /// Основной адрес не отвечает, но запасной подошёл: об этом пишется один раз.
    address_problem: Mutex<Latch>,
}

impl Source {
    pub(crate) fn new(
        config: &Config,
        subscription: &Subscription,
        stored_machine_id: &str,
    ) -> Result<Self> {
        let (machine_id, origin) = machine_id_for(config, subscription, stored_machine_id);
        let emulation = Emulation::new(
            subscription.app.as_str(),
            emulated_platform(subscription.platform),
            Arch::X64,
            &emulated_device(config, machine_id),
        )
        .with_context(|| {
            format!(
                "подписка «{}»: не удалось настроить эмуляцию",
                subscription.name
            )
        })?;
        hide(subscription.url.expose(), &subscription.masked_url());
        let fingerprint = fingerprint(subscription);
        let urls = config
            .subscriptions
            .iter()
            .map(|subscription| subscription.url.expose().to_owned())
            .collect();
        Ok(Self {
            config: subscription.clone(),
            urls,
            emulation,
            client: Client {
                max_body: MAX_BODY,
                // В режиме шлюза kill switch выпускает наружу только помеченное.
                mark: plan::own_mark(config),
                ..Client::default()
            },
            fingerprint,
            origin,
            address_problem: Mutex::new(Latch::default()),
        })
    }

    pub(crate) fn name(&self) -> &str {
        &self.config.name
    }

    pub(crate) fn config(&self) -> &Subscription {
        &self.config
    }

    pub(crate) fn emulation(&self) -> &Emulation {
        &self.emulation
    }

    pub(crate) fn origin(&self) -> Origin {
        self.origin
    }

    /// Ссылки настроенных подписок как строки для [`scrub`].
    pub(crate) fn urls(&self) -> Vec<&str> {
        self.urls.iter().map(String::as_str).collect()
    }

    pub(crate) fn headers(&self, url: &Url) -> Vec<(String, String)> {
        self.emulation.headers(url, now_unix())
    }

    /// Запрос по адресу, который выбрал пользователь (`provider == false`), или
    /// провайдер. Провайдерский переход перед запросом разрешается, проверяется и
    /// закрепляется: адрес не должен вести во внутреннюю сеть.
    pub(crate) fn send_hop(
        &self,
        url: &Url,
        provider: bool,
        deadline: Instant,
    ) -> Result<Response> {
        self.send_hop_with(url, &self.headers(url), provider, deadline)
    }

    pub(crate) fn send_hop_with(
        &self,
        url: &Url,
        headers: &[(String, String)],
        provider: bool,
        deadline: Instant,
    ) -> Result<Response> {
        let addrs = checked_addresses(&self.client, url, provider, deadline)?;
        self.send_via(url, headers, Some(&addrs), deadline)
    }

    fn send_via(
        &self,
        url: &Url,
        headers: &[(String, String)],
        pinned: Option<&[SocketAddr]>,
        deadline: Instant,
    ) -> Result<Response> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("истёк общий срок обновления подписки");
        }
        let request = Request {
            method: "GET",
            target: &url.target,
            headers,
            body: &[],
        };
        let mut client = self.client.clone();
        client.total_timeout = client.total_timeout.min(left);
        let sent = match pinned {
            Some(addrs) => client.send_pinned(url, addrs, &request),
            None => client.send(url, &request),
        };
        sent.with_context(|| format!("запрос к {}", redact(url)))
    }

    /// Состояние на диске; чужое (для другой ссылки или приложения) считается пустым.
    fn load(&self, store: &Store) -> (SubState, Option<Vec<u8>>) {
        let (state, body) = store.load(self.name());
        if state.source == self.fingerprint {
            (state, body)
        } else {
            let fresh = SubState {
                source: self.fingerprint.clone(),
                ..SubState::default()
            };
            (fresh, None)
        }
    }

    /// Узлы последнего рабочего ответа из кэша.
    pub(crate) fn cached(&self, store: &Store) -> Option<Cached> {
        let (state, body) = self.load(store);
        let mut analysis = analyze(state.status, &state.headers, &body?);
        if analysis.problem.is_some() {
            return None;
        }
        scrub_nodes(&mut analysis.nodes, &self.urls());
        Some(Cached {
            fetched_at: state.fetched_at,
            nodes: analysis.nodes,
            info: analysis.info,
        })
    }

    /// Когда обновлять подписку после рестарта демона: кэшированный срок, но не раньше
    /// текущего момента, плюс разброс. `None` — по подписке ещё ничего не известно.
    /// Будущий срок из файла состояния принимается только при годном кэше ответа:
    /// иначе тело подписки потеряно или повреждено, и ждать его следующего срока нельзя.
    pub(crate) fn resume(&self, store: &Store, now: u64) -> Option<Resume> {
        let (state, _) = self.load(store);
        if state.fetched_at == 0 && state.next_update == 0 && state.failures == 0 {
            return None;
        }
        let cached = self.cached(store).is_some();
        // Сбой без кэша — это ожидание повтора с нарастающей паузой; оно не связано
        // с потерянным телом ответа и сохраняется. Признак прошлого рабочего ответа
        // (fetched_at > 0) без годного тела сбрасывает срок и просит обновление сразу.
        let keep_schedule = cached || (state.fetched_at == 0 && state.failures > 0);
        if !keep_schedule {
            return Some(Resume {
                due_in: Duration::ZERO,
                failures: state.failures,
                last_error: state.last_error,
                next_update: 0,
            });
        }
        let wait = state.next_update.max(now).saturating_sub(now);
        let jitter = fnv1a(self.name().as_bytes()) % RESUME_JITTER;
        Some(Resume {
            due_in: Duration::from_secs(wait.saturating_add(jitter)),
            failures: state.failures,
            last_error: state.last_error,
            next_update: state.next_update,
        })
    }

    /// Куда обращаться по порядку: адрес, на который переехал провайдер, адрес из
    /// настроек, запасной адрес. Провайдерские адреса по http не берутся, если основной
    /// адрес по https. Переезд старше [`REPLACED_TTL`] уступает настроенному адресу, но
    /// остаётся запасным: провайдер мог не вернуть старый адрес.
    fn candidates(&self, state: &SubState, now: u64) -> Vec<Candidate> {
        let configured = parse_url(self.config.url.expose());
        let secure = configured
            .as_ref()
            .is_some_and(|url| url.scheme == Scheme::Https);
        let origin = configured.clone();
        let provider = |url: &Url| {
            origin
                .as_ref()
                .is_none_or(|origin| !same_origin(origin, url))
        };
        let replaced = state.replaced_url.as_deref().and_then(parse_url);
        let replaced_is_fresh =
            state.replaced_at == 0 || now.saturating_sub(state.replaced_at) <= REPLACED_TTL;
        let mut list = Vec::new();
        if let Some(url) = replaced.clone().filter(|_| replaced_is_fresh)
            && !(secure && url.scheme == Scheme::Http)
        {
            let remote = provider(&url);
            push_unique(&mut list, url, remote);
        }
        if let Some(url) = configured {
            push_unique(&mut list, url, false);
        }
        if let Some(url) = replaced
            && !replaced_is_fresh
            && !(secure && url.scheme == Scheme::Http)
        {
            let remote = provider(&url);
            push_unique(&mut list, url, remote);
        }
        if let Some(url) = state.fallback_url.as_deref().and_then(parse_url)
            && !(secure && url.scheme == Scheme::Http)
        {
            let remote = provider(&url);
            push_unique(&mut list, url, remote);
        }
        list
    }
}

/// Что восстановлено из кэша при старте демона.
pub(crate) struct Resume {
    pub(crate) due_in: Duration,
    pub(crate) failures: u32,
    pub(crate) last_error: Option<String>,
    pub(crate) next_update: u64,
}

/// Полное происхождение адреса: схема, хост и порт. Смена любого из них — уже
/// провайдерский переход, даже если хост остался прежним.
pub(crate) fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme == right.scheme && left.host == right.host && left.port == right.port
}

/// Адрес подписки и признак того, что провайдер увёл её на другое происхождение.
/// Адрес из настроек выбран пользователем, поэтому для него допустимы и приватные
/// адреса (self-hosted панель); но резолв и закрепление адресов выполняются всегда,
/// чтобы DNS rebinding не увёл соединение на другой IP. Адрес на чужом origin
/// обязан вести в публичную сеть: токен подписки не должен уйти во внутреннюю сеть.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) url: Url,
    pub(crate) provider: bool,
}

impl Candidate {
    /// Адрес из настроек: пользователь выбрал его сам, в том числе для self-hosted панели.
    pub(crate) fn configured(url: Url) -> Self {
        Self {
            url,
            provider: false,
        }
    }
}

/// Тот же адрес второй раз не добавляется. Адрес из настроек остаётся пользовательским,
/// даже если провайдер прислал его же: его уже выбрал пользователь.
fn push_unique(list: &mut Vec<Candidate>, url: Url, provider: bool) {
    if let Some(known) = list.iter_mut().find(|known| known.url == url) {
        known.provider &= provider;
    } else {
        list.push(Candidate { url, provider });
    }
}

/// Адрес, который предлагает провайдер (переезд или запасной), должен вести в публичную
/// сеть. Loopback, частные, link-local, CGNAT, ULA, unspecified и multicast — не цель
/// запроса с токеном подписки.
fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || o[0] == 0
        || o[0] >= 240
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        // 192.0.0.0/24, 192.88.99.0/24, 192.0.2.0/24 (TEST-NET-1)
        || (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2))
        || (o[0] == 192 && o[1] == 88 && o[2] == 99)
        // 198.18.0.0/15 (benchmark)
        || (o[0] == 198 && (o[1] & 0xfe) == 18)
        // 198.51.100.0/24 (TEST-NET-2), 203.0.113.0/24 (TEST-NET-3)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        // 192.31.196.0/24, 192.52.193.0/24, 192.175.48.0/24 (AS112/special)
        || (o[0] == 192 && o[1] == 31 && o[2] == 196)
        || (o[0] == 192 && o[1] == 52 && o[2] == 193)
        || (o[0] == 192 && o[1] == 175 && o[2] == 48))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let discard = s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0;
    let ipv4_mapped = s[0..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff;
    let ipv4_compatible = s[0..6] == [0, 0, 0, 0, 0, 0];
    let ipv4_translated = s[0..4] == [0, 0, 0, 0] && s[4] == 0xffff && s[5] == 0;
    let nat64 = s[0] == 0x0064 && s[1] == 0xff9b;
    let six_to_four = s[0] == 0x2002;
    let teredo = s[0] == 0x2001 && s[1] == 0;
    let documentation = s[0] == 0x2001 && s[1] == 0x0db8;
    let orchid = s[0] == 0x2001 && matches!(s[1] & 0xfff0, 0x0010 | 0x0020);
    let benchmarking = s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0;
    let documentation_v2 = (s[0] & 0xfff0) == 0x3ff0 && (s[1] & 0xf000) == 0;
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] & 0xffc0) == 0xfec0
        || discard
        || ipv4_mapped
        || ipv4_compatible
        || ipv4_translated
        || nat64
        || six_to_four
        || teredo
        || documentation
        || orchid
        || benchmarking
        || documentation_v2
        || s[0] == 0x5f00
        || ip.to_ipv4().is_some_and(|ip| !public_v4(ip)))
}

/// Разрешает адрес и закрепляет его: соединение пойдёт ровно по проверенным адресам,
/// а для провайдерского перехода все адреса DNS должны быть публичными.
fn checked_addresses(
    client: &Client,
    url: &Url,
    provider: bool,
    deadline: Instant,
) -> Result<Vec<SocketAddr>> {
    let addrs = client
        .resolve_until(url, deadline)
        .with_context(|| format!("проверка адреса {}", redact(url)))?;
    if provider {
        for addr in &addrs {
            if !public_ip(addr.ip()) {
                bail!(
                    "адрес {} для {} ведёт во внутреннюю сеть; провайдерский переход отклонён",
                    addr.ip(),
                    redact(url)
                );
            }
        }
    }
    Ok(addrs)
}

/// Прячет в именах узлов ссылки и секретные части настроенных подписок. Имена
/// вычищаются один раз при загрузке ответа, чтобы селектор, API, TUI и операции
/// с узлами использовали одни и те же безопасные идентификаторы.
fn scrub_nodes(nodes: &mut [Node], urls: &[&str]) {
    for node in nodes {
        let shown = scrub(&node.name, urls);
        if shown != node.name {
            node.name = shown;
        }
    }
}

/// Разбор последнего рабочего ответа подписки из кэша без побочных эффектов.
fn cached_analysis(store: &Store, subscription: &Subscription) -> Option<Analysis> {
    let (state, body) = store.peek(&subscription.name);
    let bytes = body.as_deref()?;
    if state.source != fingerprint(subscription) {
        return None;
    }
    let analysis = analyze(state.status, &state.headers, bytes);
    analysis.problem.is_none().then_some(analysis)
}

/// Профиль маршрутизации из кэша подписки без создания каталогов, machine-id и
/// запросов. Годится только последний рабочий ответ для той же ссылки/приложения.
pub(crate) fn cached_routing(store: &Store, subscription: &Subscription) -> Option<Routing> {
    cached_analysis(store, subscription)?.info.routing
}

/// Узлы последнего рабочего ответа подписки из кэша: для диагностики выходов.
pub(crate) fn cached_nodes(store: &Store, subscription: &Subscription) -> Option<Vec<Node>> {
    cached_analysis(store, subscription).map(|analysis| analysis.nodes)
}

pub(crate) struct Cached {
    pub(crate) fetched_at: u64,
    pub(crate) nodes: Vec<Node>,
    pub(crate) info: ProviderInfo,
}

pub(crate) struct Fetched {
    pub(crate) response: Response,
    /// Адрес, с которого начался запрос, и адрес, который ответил после перенаправлений.
    pub(crate) requested: Url,
    pub(crate) served: Url,
}

fn redirect_target(response: &Response) -> Option<&str> {
    if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
        response.header("location")
    } else {
        None
    }
}

/// Хватает ли бюджета на следующий запрос.
fn ensure_budget(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        bail!("истёк общий срок обновления подписки");
    }
    Ok(())
}

/// Идёт по перенаправлениям (не больше пяти, с https на http не переходит).
/// Первый адрес может быть выбран пользователем; всё, что ведёт на другой хост,
/// выбрал провайдер, поэтому передаётся в `send` с `provider = true`.
pub(crate) fn follow(
    start: &Candidate,
    send: &mut dyn FnMut(&Url, bool) -> Result<Response>,
    deadline: Instant,
) -> Result<(Response, Url)> {
    let mut url = start.url.clone();
    let mut provider = start.provider;
    for _ in 0..=MAX_REDIRECTS {
        ensure_budget(deadline)?;
        let response = send(&url, provider)?;
        let Some(location) = redirect_target(&response) else {
            return Ok((response, url));
        };
        let next = url
            .join(location)
            .context("некорректный адрес в перенаправлении")?;
        if url.scheme == Scheme::Https && next.scheme == Scheme::Http {
            bail!("перенаправление с https на http отклонено");
        }
        provider = provider || !same_origin(&url, &next);
        url = next;
    }
    bail!("больше {MAX_REDIRECTS} перенаправлений подряд")
}

/// Пробует адреса по порядку до первого ответа 2xx; если такого нет, возвращает
/// последний исход. Отказ первого адреса — предупреждение, пока он не сменился
/// (`first_failed`); отказы остальных — только debug.
pub(crate) fn fetch_candidates(
    candidates: &[Candidate],
    send: &mut dyn FnMut(&Url, bool) -> Result<Response>,
    first_failed: &mut Latch,
    deadline: Instant,
) -> Result<Fetched> {
    let mut last = None;
    for (index, requested) in candidates.iter().enumerate() {
        ensure_budget(deadline)?;
        let attempt = follow(requested, send, deadline).map(|(response, served)| Fetched {
            response,
            requested: requested.url.clone(),
            served,
        });
        if matches!(&attempt, Ok(fetched) if (200..300).contains(&fetched.response.status)) {
            if index == 0 {
                first_failed.clear();
            }
            return attempt;
        }
        let urls: Vec<String> = candidates
            .iter()
            .map(|candidate| candidate.url.to_string())
            .collect();
        let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
        let reason = match &attempt {
            Ok(fetched) => format!("HTTP {}", fetched.response.status),
            Err(error) => scrub(&format!("{error:#}"), &urls),
        };
        if index + 1 < candidates.len() {
            let text = scrub(
                &format!(
                    "адрес {} не подошёл ({reason}), пробую следующий",
                    redact(&requested.url)
                ),
                &urls,
            );
            let level = if index == 0 {
                first_failed.level(&text)
            } else {
                Level::Debug
            };
            log::write(level, format_args!("{text}"));
        }
        last = Some(attempt);
    }
    last.unwrap_or_else(|| Err(anyhow!("нет ни одного адреса подписки")))
}

/// Новый адрес подписки, если провайдер переехал. Переезд принимается только из
/// ответа по https и только на https: иначе перехватчик увёл бы подписку с токеном.
pub(crate) fn moved_to(info: &ProviderInfo, requested: &Url, served: &Url) -> Option<Url> {
    if served.scheme != Scheme::Https {
        return None;
    }
    let target = if let Some(full) = &info.new_url {
        Url::parse(full).ok()?
    } else if let Some(domain) = &info.new_domain {
        with_host(requested, domain)?
    } else {
        return None;
    };
    (target.scheme == Scheme::Https && target != *requested).then_some(target)
}

fn with_host(url: &Url, domain: &str) -> Option<Url> {
    let domain = domain.trim();
    // `new-domain` — только имя хоста: порт, путь, логин и скобки IPv6 не пропускаем.
    let unfit = |c: char| {
        matches!(c, '/' | '?' | '#' | '@' | ':' | '[' | ']') || c.is_whitespace() || c.is_control()
    };
    if domain.is_empty() || domain.contains(unfit) {
        return None;
    }
    let mut target = Url::parse(&format!("https://{domain}{}", url.target)).ok()?;
    if url.scheme == Scheme::Https {
        target.port = url.port;
    }
    Some(target)
}

pub(crate) enum Outcome {
    /// Рабочий ответ: узлы можно применять.
    Applied(Box<Analysis>),
    /// Провайдер ответил по существу, но применять ответ нельзя (заглушка, отказ
    /// устройству, 4xx); кэш прежний. Повтор по обычному интервалу подписки.
    Rejected(String),
    /// Ответа нет: сбой связи или ошибка панели (5xx). Повтор с нарастающей паузой.
    Failed(String),
}

pub(crate) struct Refresh {
    pub(crate) outcome: Outcome,
    /// Через сколько обновлять снова.
    pub(crate) next_in: Duration,
    /// Сведения из ответа-заглушки; только при [`Outcome::Rejected`].
    pub(crate) stub: Option<Stub>,
}

impl Refresh {
    /// Срок до следующего обновления по новому `update_interval`, если он сменился,
    /// пока запрос был в полёте. Для сбоя связи сохраняется пауза повтора.
    pub(crate) fn next_in_for(&self, update_interval: Option<Duration>) -> Duration {
        match &self.outcome {
            Outcome::Applied(analysis) => interval(update_interval, analysis.info.update_interval),
            Outcome::Rejected(_) => {
                let provider = self
                    .stub
                    .as_ref()
                    .and_then(|stub| stub.info.update_interval);
                let regular = interval(update_interval, provider);
                rejected_delay(regular, None)
            }
            Outcome::Failed(_) => self.next_in,
        }
    }
}

/// Ответ провайдера, который нельзя применить, но в котором есть сведения: срок, название,
/// трафик, объявление. Узлов из него не берём.
pub(crate) struct Stub {
    pub(crate) info: ProviderInfo,
    /// Панель отказала по лимиту устройств.
    pub(crate) device_limit: bool,
}

/// Одно обновление подписки вместе с записью в кэш. Блокирует поток: вызывать из
/// `spawn_blocking`. `failures` — сколько сбоев ([`Outcome::Failed`]) подряд было до этого.
pub(crate) fn refresh(source: &Source, store: &Store, failures: u32, now: u64) -> Refresh {
    refresh_until(
        source,
        store,
        failures,
        now,
        Instant::now() + REFRESH_BUDGET,
    )
}

/// [`refresh`] с явным сроком: тесты проверяют, что бюджет один на все запросы.
fn refresh_until(
    source: &Source,
    store: &Store,
    failures: u32,
    now: u64,
    deadline: Instant,
) -> Refresh {
    let (mut state, cached) = source.load(store);
    let candidates = source.candidates(&state, now);
    let urls = source.urls();
    let mut send = |url: &Url, provider: bool| source.send_hop(url, provider, deadline);
    let fetched = {
        let mut latch = source
            .address_problem
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        fetch_candidates(&candidates, &mut send, &mut latch, deadline)
    };
    let (outcome, next_in, stub) = match fetched {
        Err(error) => {
            let message = scrub(&format!("{error:#}"), &urls);
            let (outcome, next_in) = reject(
                &mut state,
                Outcome::Failed,
                message,
                retry_delay(failures.saturating_add(1), cached.is_some()),
            );
            (outcome, next_in, None)
        }
        Ok(fetched) => process(
            source,
            store,
            &mut state,
            cached.as_deref(),
            &fetched,
            now,
            failures,
        ),
    };
    state.failures = if matches!(&outcome, Outcome::Failed(_)) {
        failures.saturating_add(1)
    } else {
        0
    };
    state.next_update = now.saturating_add(next_in.as_secs());
    if let Err(error) = store.save_state(source.name(), &state) {
        warn!(
            "подписка «{}»: не удалось сохранить состояние: {error:#}",
            source.name()
        );
    }
    Refresh {
        outcome,
        next_in,
        stub,
    }
}

fn reject(
    state: &mut SubState,
    kind: fn(String) -> Outcome,
    message: String,
    delay: Duration,
) -> (Outcome, Duration) {
    state.last_error = Some(message.clone());
    (kind(message), delay)
}

/// `profile-update-interval` последнего рабочего ответа из кэша подписки.
fn last_known_interval(state: &SubState, cached: Option<&[u8]>) -> Option<Duration> {
    analyze(state.status, &state.headers, cached?)
        .info
        .update_interval
}

fn process(
    source: &Source,
    store: &Store,
    state: &mut SubState,
    cached: Option<&[u8]>,
    fetched: &Fetched,
    now: u64,
    failures: u32,
) -> (Outcome, Duration, Option<Stub>) {
    let response = &fetched.response;
    let urls = source.urls();
    let mut analysis = analyze(response.status, &response.headers, &response.body);
    if let Some(problem) = &analysis.problem {
        let message = scrub(problem.message(), &urls);
        let retry_after = response.header("retry-after");
        if matches!(problem, Problem::Http(_)) && is_outage(response.status) {
            let backoff = retry_delay(failures.saturating_add(1), cached.is_some());
            let delay = after_retry_header(backoff, retry_after);
            let (outcome, delay) = reject(state, Outcome::Failed, message, delay);
            return (outcome, delay, None);
        }
        let provider = analysis
            .info
            .update_interval
            .or_else(|| last_known_interval(state, cached));
        let regular = interval(source.config.update_interval, provider);
        // Шифрованный ответ не расшифровывается: его сведения не берём.
        let stub = (!matches!(problem, Problem::Encrypted(_))).then(|| Stub {
            info: analysis.info.clone(),
            device_limit: matches!(problem, Problem::Refused(_)),
        });
        let (outcome, delay) = reject(
            state,
            Outcome::Rejected,
            message,
            rejected_delay(regular, retry_after),
        );
        return (outcome, delay, stub);
    }
    let body = response.body.as_slice();
    let saved = cached == Some(body)
        || store
            .save_body(source.name(), body)
            .inspect_err(|error| {
                warn!(
                    "подписка «{}»: не удалось сохранить ответ: {error:#}",
                    source.name()
                );
            })
            .is_ok();
    if saved {
        state.status = response.status;
        state.headers.clone_from(&response.headers);
        state.fetched_at = now;
    }
    state.last_error = None;
    remember_addresses(source, state, &analysis.info, fetched, now);
    let next_in = interval(source.config.update_interval, analysis.info.update_interval);
    scrub_nodes(&mut analysis.nodes, &urls);
    (Outcome::Applied(Box::new(analysis)), next_in, None)
}

/// Запоминает адреса из ответа: переезд провайдера и запасной адрес. Когда снова
/// отвечает настроенный адрес, старый переезд забывается и больше не идёт первым.
fn remember_addresses(
    source: &Source,
    state: &mut SubState,
    info: &ProviderInfo,
    fetched: &Fetched,
    now: u64,
) {
    let name = source.name();
    if let Some(url) = moved_to(info, &fetched.requested, &fetched.served) {
        let text = url.to_string();
        if state.replaced_url.as_deref() != Some(text.as_str()) {
            hide(&text, &redact(&url));
            info!(
                "подписка «{name}»: провайдер переехал, новый адрес {}",
                redact(&url)
            );
            state.replaced_url = Some(text);
        }
        state.replaced_at = now;
    } else if parse_url(source.config.url.expose()).as_ref() == Some(&fetched.requested) {
        if state.replaced_url.take().is_some() {
            info!("подписка «{name}»: настроенный адрес снова отвечает, переезд забыт");
        }
        state.replaced_at = 0;
    }
    if let Some(fallback) = info.fallback_url.as_deref().and_then(parse_url) {
        let downgrade =
            fetched.requested.scheme == Scheme::Https && fallback.scheme == Scheme::Http;
        if !downgrade {
            let text = fallback.to_string();
            hide(&text, &redact(&fallback));
            state.fallback_url = Some(text);
        }
    }
}

/// Строка для лога: название, число узлов, трафик и срок.
pub(crate) fn summary(info: &ProviderInfo, nodes: usize, zone: &TimeZone, urls: &[&str]) -> String {
    let mut parts = Vec::new();
    if let Some(title) = &info.title {
        parts.push(scrub(title, urls));
    }
    parts.push(format!("узлов: {nodes}"));
    if let Some(usage) = &info.usage {
        let used = format_bytes(usage.used());
        parts.push(if usage.total == 0 {
            format!("трафик: {used} (без лимита)")
        } else {
            format!("трафик: {used} из {}", format_bytes(usage.total))
        });
        parts.push(if usage.expire == 0 {
            "срок не ограничен".to_owned()
        } else {
            format!("срок до {}", format_date(usage.expire, zone))
        });
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use raycat_config::Env;

    use super::*;
    use crate::testing::{FakePanel, TempDir, http_response};

    const MACHINE_ID: &str = "0d0af05ee8fd4dc29275718f2ce4dff1";
    const LINKS: &str = "ss://aes-128-gcm:secret@203.0.113.5:8388#One\nss://aes-128-gcm:secret@203.0.113.6:8388#Two\n";

    fn response(status: u16, headers: &[(&str, &str)], body: &str) -> Response {
        Response {
            status,
            reason: String::new(),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: body.as_bytes().to_vec(),
            peer: None,
        }
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    fn configured(text: &str) -> Candidate {
        Candidate::configured(url(text))
    }

    fn provider_candidate(text: &str) -> Candidate {
        Candidate {
            url: url(text),
            provider: true,
        }
    }

    fn config_for(link: &str, extra: &str) -> Config {
        let text = format!(
            "[[subscription]]\nname = \"тест\"\nurl = \"{link}\"\nallow_http = true\napp = \"happ\"\nplatform = \"windows\"\n{extra}"
        );
        Config::from_toml_str(&text, &Env::new()).unwrap()
    }

    fn source_for(link: &str) -> (Config, Source) {
        let config = config_for(link, "");
        let source = Source::new(&config, &config.subscriptions[0], MACHINE_ID).unwrap();
        (config, source)
    }

    fn store(temp: &TempDir) -> Store {
        Store::open(temp.path().to_path_buf()).unwrap()
    }

    #[test]
    fn incy_desktop_maps_to_the_desktop_profile() {
        assert_eq!(
            emulated_platform(ConfigPlatform::Desktop),
            Platform::Desktop
        );
        let text = "[[subscription]]\nname = \"тест\"\nurl = \"https://sub.example.com/x/abcd\"\napp = \"incy\"\nplatform = \"desktop\"\n";
        let config = Config::from_toml_str(text, &Env::new()).unwrap();
        let source = Source::new(&config, &config.subscriptions[0], MACHINE_ID).unwrap();
        assert_eq!(source.emulation.app(), "incy");
        assert!(
            source
                .emulation
                .user_agent(1_790_596_800)
                .ends_with("/linux Dalvik/21.0.12.1+1-LTS")
        );
    }

    #[test]
    fn relative_redirects_are_followed() {
        let mut visited = Vec::new();
        let mut send = |url: &Url, _provider: bool| -> Result<Response> {
            visited.push(url.to_string());
            Ok(if url.target == "/x/start" {
                response(302, &[("Location", "../final?x=1")], "")
            } else {
                response(200, &[], "ok")
            })
        };
        let (response, served) = follow(
            &configured("https://a.example.com/x/start"),
            &mut send,
            deadline(),
        )
        .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(served, url("https://a.example.com/final?x=1"));
        assert_eq!(
            visited,
            [
                "https://a.example.com/x/start",
                "https://a.example.com/final?x=1"
            ]
        );
    }

    #[test]
    fn absolute_and_protocol_relative_locations_work() {
        let mut send = |url: &Url, _provider: bool| -> Result<Response> {
            Ok(match url.host.as_str() {
                "a.example.com" => response(301, &[("Location", "//b.example.com/next")], ""),
                "b.example.com" => response(307, &[("Location", "https://c.example.com/end")], ""),
                _ => response(200, &[], "ok"),
            })
        };
        let (_, served) = follow(
            &configured("https://a.example.com/start"),
            &mut send,
            deadline(),
        )
        .unwrap();
        assert_eq!(served, url("https://c.example.com/end"));
    }

    #[test]
    fn https_to_http_redirect_is_refused() {
        let mut send = |_: &Url, _provider: bool| -> Result<Response> {
            Ok(response(302, &[("Location", "http://a.example.com/x")], ""))
        };
        let error = follow(
            &configured("https://a.example.com/start"),
            &mut send,
            deadline(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("с https на http"), "{error}");
    }

    #[test]
    fn http_to_https_redirect_is_allowed() {
        let mut send = |url: &Url, _provider: bool| -> Result<Response> {
            Ok(if url.scheme == Scheme::Http {
                response(302, &[("Location", "https://a.example.com/x")], "")
            } else {
                response(200, &[], "ok")
            })
        };
        let (response, served) = follow(
            &configured("http://a.example.com/start"),
            &mut send,
            deadline(),
        )
        .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(served.scheme, Scheme::Https);
    }

    #[test]
    fn at_most_five_redirects_are_followed() {
        let mut calls = 0;
        let mut send = |_: &Url, _provider: bool| -> Result<Response> {
            calls += 1;
            Ok(response(302, &[("Location", "/again")], ""))
        };
        let error = follow(
            &configured("https://a.example.com/start"),
            &mut send,
            deadline(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("перенаправлений"), "{error}");
        assert_eq!(calls, 6);
    }

    #[test]
    fn five_redirects_still_reach_the_answer() {
        let mut calls = 0;
        let mut send = |_: &Url, _provider: bool| -> Result<Response> {
            calls += 1;
            Ok(if calls <= 5 {
                response(302, &[("Location", "/again")], "")
            } else {
                response(200, &[], "ok")
            })
        };
        let (response, _) = follow(
            &configured("https://a.example.com/start"),
            &mut send,
            deadline(),
        )
        .unwrap();
        assert_eq!(response.status, 200);
    }

    #[test]
    fn a_redirect_without_location_is_the_answer() {
        let mut send =
            |_: &Url, _provider: bool| -> Result<Response> { Ok(response(302, &[], "")) };
        let (response, _) = follow(
            &configured("https://a.example.com/start"),
            &mut send,
            deadline(),
        )
        .unwrap();
        assert_eq!(response.status, 302);
    }

    #[test]
    fn a_bad_location_is_an_error() {
        let mut send = |_: &Url, _provider: bool| -> Result<Response> {
            Ok(response(302, &[("Location", "ftp://a.example.com/x")], ""))
        };
        assert!(
            follow(
                &configured("https://a.example.com/start"),
                &mut send,
                deadline()
            )
            .is_err()
        );
    }

    #[test]
    fn only_cross_origin_redirects_are_provider_chosen() {
        let mut seen = Vec::new();
        let mut send = |url: &Url, provider: bool| -> Result<Response> {
            seen.push((url.host.clone(), provider));
            Ok(match url.target.as_str() {
                "/start" => response(302, &[("Location", "/same")], ""),
                "/same" => response(302, &[("Location", "https://cdn.example.com/final")], ""),
                _ => response(200, &[], "ok"),
            })
        };
        follow(
            &configured("https://panel.example.com/start"),
            &mut send,
            deadline(),
        )
        .unwrap();
        assert_eq!(
            seen,
            [
                ("panel.example.com".to_owned(), false),
                ("panel.example.com".to_owned(), false),
                ("cdn.example.com".to_owned(), true),
            ]
        );
    }

    #[test]
    fn a_same_host_redirect_to_another_port_is_provider_chosen() {
        let mut seen = Vec::new();
        let mut send = |url: &Url, provider: bool| -> Result<Response> {
            seen.push((url.port, provider));
            Ok(match url.target.as_str() {
                "/start" => response(
                    302,
                    &[("Location", "https://panel.example.com:8443/final")],
                    "",
                ),
                _ => response(200, &[], "ok"),
            })
        };
        follow(
            &configured("https://panel.example.com/start"),
            &mut send,
            deadline(),
        )
        .unwrap();
        assert_eq!(seen, [(443, false), (8443, true)]);
    }

    #[test]
    fn provider_addresses_must_be_public() {
        for text in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "198.19.255.254",
            "198.51.100.1",
            "203.0.113.1",
            "192.88.99.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:1.1.1.1",
            "::1.1.1.1",
            "64:ff9b::7f00:1",
            "64:ff9b::101:101",
            "2002:7f00:1::1",
            "2001::1",
            "2001:db8::1",
            "100::1",
            "3fff::1",
        ] {
            let ip: IpAddr = text.parse().unwrap();
            assert!(!public_ip(ip), "{text}");
        }
        for text in ["1.1.1.1", "93.184.216.34", "2606:4700:4700::1111"] {
            let ip: IpAddr = text.parse().unwrap();
            assert!(public_ip(ip), "{text}");
        }
    }

    #[test]
    fn provider_transitions_to_internal_literal_addresses_are_refused() {
        let (_, source) = source_for("https://panel.example.com/sub/aaaa");
        for text in [
            "https://127.0.0.1/x",
            "http://10.0.0.1/x",
            "https://169.254.169.254/latest",
            "https://[::1]/x",
            "https://[fc00::1]/x",
        ] {
            let error = source.send_hop(&url(text), true, deadline()).unwrap_err();
            assert!(
                format!("{error:#}").contains("внутреннюю сеть"),
                "{text}: {error:#}"
            );
        }
    }

    #[test]
    fn a_configured_private_address_is_not_checked() {
        let (_, source) = source_for("http://127.0.0.1:8080/sub/aaaa");
        let list = source.candidates(&SubState::default(), 1_000);
        assert_eq!(list.len(), 1);
        assert!(!list[0].provider);
    }

    #[test]
    fn fallback_is_used_after_a_network_error() {
        let mut send = |url: &Url, _provider: bool| -> Result<Response> {
            if url.host == "main.example.com" {
                Err(anyhow!("нет связи"))
            } else {
                Ok(response(200, &[], "ok"))
            }
        };
        let candidates = [
            configured("https://main.example.com/sub/aaaa"),
            provider_candidate("https://reserve.example.com/sub/bbbb"),
        ];
        let fetched =
            fetch_candidates(&candidates, &mut send, &mut Latch::default(), deadline()).unwrap();
        assert_eq!(fetched.requested, candidates[1].url);
        assert_eq!(fetched.response.status, 200);
    }

    #[test]
    fn fallback_is_used_after_a_bad_status() {
        let mut send = |url: &Url, _provider: bool| -> Result<Response> {
            Ok(if url.host == "main.example.com" {
                response(404, &[], "")
            } else {
                response(200, &[], "ok")
            })
        };
        let candidates = [
            configured("https://main.example.com/sub/aaaa"),
            provider_candidate("https://reserve.example.com/sub/bbbb"),
        ];
        let fetched =
            fetch_candidates(&candidates, &mut send, &mut Latch::default(), deadline()).unwrap();
        assert_eq!(fetched.requested.host, "reserve.example.com");
    }

    #[test]
    fn a_good_first_address_ends_the_search() {
        let mut calls = Vec::new();
        let mut send = |url: &Url, _provider: bool| -> Result<Response> {
            calls.push(url.host.clone());
            Ok(response(200, &[], "ok"))
        };
        let candidates = [
            configured("https://main.example.com/sub/aaaa"),
            provider_candidate("https://reserve.example.com/sub/bbbb"),
        ];
        fetch_candidates(&candidates, &mut send, &mut Latch::default(), deadline()).unwrap();
        assert_eq!(calls, ["main.example.com"]);
    }

    #[test]
    fn when_every_address_fails_the_last_outcome_is_returned() {
        let mut send = |url: &Url, _provider: bool| -> Result<Response> {
            if url.host == "main.example.com" {
                Ok(response(500, &[], ""))
            } else {
                Err(anyhow!("нет связи"))
            }
        };
        let candidates = [
            configured("https://main.example.com/sub/aaaa"),
            provider_candidate("https://reserve.example.com/sub/bbbb"),
        ];
        let mut latch = Latch::default();
        let error = fetch_candidates(&candidates, &mut send, &mut latch, deadline())
            .err()
            .unwrap();
        assert!(error.to_string().contains("нет связи"));
        assert!(fetch_candidates(&[], &mut send, &mut latch, deadline()).is_err());
    }

    #[test]
    fn a_dead_first_address_is_remembered_until_it_answers_again() {
        let mut send = |url: &Url, _provider: bool| -> Result<Response> {
            if url.host == "main.example.com" {
                Err(anyhow!("нет связи"))
            } else {
                Ok(response(200, &[], "ok"))
            }
        };
        let candidates = [
            configured("https://main.example.com/sub/aaaa"),
            provider_candidate("https://reserve.example.com/sub/bbbb"),
        ];
        let mut latch = Latch::default();
        fetch_candidates(&candidates, &mut send, &mut latch, deadline()).unwrap();
        assert!(latch.clear());
        fetch_candidates(&candidates, &mut send, &mut latch, deadline()).unwrap();
        fetch_candidates(&candidates, &mut send, &mut latch, deadline()).unwrap();
        assert!(latch.clear());

        fetch_candidates(&candidates, &mut send, &mut latch, deadline()).unwrap();
        let mut working =
            |_: &Url, _provider: bool| -> Result<Response> { Ok(response(200, &[], "ok")) };
        fetch_candidates(&candidates, &mut working, &mut latch, deadline()).unwrap();
        assert!(!latch.clear());
    }

    #[test]
    fn candidates_go_replaced_configured_fallback() {
        let (_, source) = source_for("https://main.example.com/sub/aaaa");
        let state = SubState {
            replaced_url: Some("https://moved.example.com/sub/aaaa".to_owned()),
            fallback_url: Some("https://reserve.example.com/sub/bbbb".to_owned()),
            ..SubState::default()
        };
        let list = source.candidates(&state, 1_000);
        let hosts: Vec<&str> = list
            .iter()
            .map(|candidate| candidate.url.host.as_str())
            .collect();
        assert_eq!(
            hosts,
            [
                "moved.example.com",
                "main.example.com",
                "reserve.example.com"
            ]
        );
        let providers: Vec<bool> = list.iter().map(|candidate| candidate.provider).collect();
        assert_eq!(providers, [true, false, true]);
        let plain: Vec<String> = source
            .candidates(&SubState::default(), 1_000)
            .into_iter()
            .map(|candidate| candidate.url.host)
            .collect();
        assert_eq!(plain, ["main.example.com"]);
    }

    #[test]
    fn a_provider_address_equal_to_the_configured_one_stays_the_users() {
        let (_, source) = source_for("https://main.example.com/sub/aaaa");
        let state = SubState {
            fallback_url: Some("https://main.example.com/sub/aaaa".to_owned()),
            ..SubState::default()
        };
        let list = source.candidates(&state, 1_000);
        assert_eq!(list.len(), 1);
        assert!(!list[0].provider);

        let state = SubState {
            fallback_url: Some("https://main.example.com/reserve/bbbb".to_owned()),
            ..SubState::default()
        };
        let list = source.candidates(&state, 1_000);
        assert_eq!(list.len(), 2);
        assert!(!list[1].provider);

        // Тот же хост, но другой порт — уже провайдерский переход.
        let state = SubState {
            fallback_url: Some("https://main.example.com:8443/reserve/bbbb".to_owned()),
            ..SubState::default()
        };
        let list = source.candidates(&state, 1_000);
        assert_eq!(list.len(), 2);
        assert!(list[1].provider);

        // Смена схемы на том же хосте и порту — тоже смена origin.
        let (_, http_source) = source_for("http://main.example.com/sub/aaaa");
        let state = SubState {
            fallback_url: Some("https://main.example.com/sub/aaaa".to_owned()),
            ..SubState::default()
        };
        let list = http_source.candidates(&state, 1_000);
        assert_eq!(list.len(), 2);
        assert!(!list[0].provider);
        assert!(list[1].provider);
    }

    #[test]
    fn an_http_fallback_never_follows_https_addresses() {
        let (_, source) = source_for("https://main.example.com/sub/aaaa");
        let state = SubState {
            fallback_url: Some("http://reserve.example.com/sub/bbbb".to_owned()),
            ..SubState::default()
        };
        assert_eq!(source.candidates(&state, 1_000).len(), 1);
        let state = SubState {
            replaced_url: Some("http://moved.example.com/sub/bbbb".to_owned()),
            ..SubState::default()
        };
        assert_eq!(source.candidates(&state, 1_000).len(), 1);
    }

    #[test]
    fn a_working_configured_address_forgets_the_move() {
        let (_, source) = source_for("https://main.example.com/sub/aaaa");
        let requested = url("https://main.example.com/sub/aaaa");
        let fetched = Fetched {
            response: response(200, &[], "ok"),
            requested: requested.clone(),
            served: requested,
        };
        let mut state = SubState {
            replaced_url: Some("https://moved.example.com/sub/aaaa".to_owned()),
            replaced_at: 900,
            ..SubState::default()
        };
        remember_addresses(
            &source,
            &mut state,
            &ProviderInfo::default(),
            &fetched,
            1_000,
        );
        assert_eq!(state.replaced_url, None);
        assert_eq!(state.replaced_at, 0);
        let hosts: Vec<String> = source
            .candidates(&state, 1_000)
            .into_iter()
            .map(|candidate| candidate.url.host)
            .collect();
        assert_eq!(hosts, ["main.example.com"]);
    }

    #[test]
    fn an_expired_move_does_not_go_before_the_configured_address() {
        let (_, source) = source_for("https://main.example.com/sub/aaaa");
        let state = SubState {
            replaced_url: Some("https://moved.example.com/sub/aaaa".to_owned()),
            replaced_at: 1,
            ..SubState::default()
        };
        let now = 1 + REPLACED_TTL + 1;
        let hosts: Vec<String> = source
            .candidates(&state, now)
            .into_iter()
            .map(|candidate| candidate.url.host)
            .collect();
        assert_eq!(hosts, ["main.example.com", "moved.example.com"]);
    }

    #[test]
    fn a_restart_resumes_from_the_cached_schedule() {
        let panel = FakePanel::start(|_| http_response("200 OK", &[], LINKS));
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("resume");
        let store = store(&temp);
        refresh(&source, &store, 0, 1_000);
        let (mut state, _) = store.load("тест");
        state.failures = 3;
        state.last_error = Some("нет связи".to_owned());
        store.save_state("тест", &state).unwrap();

        let resume = source.resume(&store, 2_000).unwrap();
        assert_eq!(resume.failures, 3);
        assert_eq!(resume.last_error.as_deref(), Some("нет связи"));
        assert_eq!(resume.next_update, state.next_update);
        let wait = state.next_update - 2_000;
        assert!(resume.due_in >= Duration::from_secs(wait));
        assert!(resume.due_in < Duration::from_secs(wait + RESUME_JITTER + 1));
    }

    #[test]
    fn without_a_cached_answer_there_is_nothing_to_resume() {
        let (_, source) = source_for("https://main.example.com/sub/aaaa");
        let temp = TempDir::new("resume-empty");
        let store = store(&temp);
        assert!(source.resume(&store, 1_000).is_none());
    }

    #[test]
    fn a_future_schedule_without_a_usable_body_resumes_immediately() {
        let panel = FakePanel::start(|_| http_response("200 OK", &[], LINKS));
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("resume-broken-body");
        let store = store(&temp);
        refresh(&source, &store, 0, 1_000);
        let (mut state, _) = store.load("тест");
        assert!(state.next_update > 2_000);
        state.failures = 2;
        state.last_error = Some("сбой".to_owned());
        store.save_state("тест", &state).unwrap();

        let body_path = temp
            .path()
            .join("subscriptions")
            .join(crate::store::tests_key("тест"))
            .join("body");
        std::fs::remove_file(&body_path).unwrap();
        let missing = source.resume(&store, 2_000).unwrap();
        assert_eq!(missing.due_in, Duration::ZERO);
        assert_eq!(missing.next_update, 0);
        assert_eq!(missing.failures, 2);
        assert_eq!(missing.last_error.as_deref(), Some("сбой"));

        std::fs::write(&body_path, "не ссылка").unwrap();
        let broken = source.resume(&store, 2_000).unwrap();
        assert_eq!(broken.due_in, Duration::ZERO);
        assert_eq!(broken.next_update, 0);
        assert_eq!(broken.failures, 2);
        assert_eq!(broken.last_error.as_deref(), Some("сбой"));
    }

    #[test]
    fn a_failing_subscription_resumes_with_its_backoff_and_failure_count() {
        let panel = FakePanel::start(|_| http_response("200 OK", &[], LINKS));
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        drop(panel);
        let temp = TempDir::new("resume-failed");
        let store = store(&temp);
        let failed = refresh(&source, &store, 2, 1_000);
        assert!(matches!(failed.outcome, Outcome::Failed(_)));

        let resume = source.resume(&store, 1_100).unwrap();
        assert_eq!(resume.failures, 3);
        assert!(resume.last_error.is_some());
        let wait = failed.next_in.as_secs().saturating_sub(100);
        assert!(resume.due_in >= Duration::from_secs(wait));
        assert!(resume.due_in < Duration::from_secs(wait + RESUME_JITTER + 1));
    }

    #[test]
    fn an_http_fallback_is_not_stored_for_an_https_subscription() {
        let (_, source) = source_for("https://main.example.com/sub/aaaa");
        let fetched = Fetched {
            response: response(200, &[], ""),
            requested: url("https://main.example.com/sub/aaaa"),
            served: url("https://main.example.com/sub/aaaa"),
        };
        let downgrade = ProviderInfo {
            fallback_url: Some("http://reserve.example.com/sub/bbbb".to_owned()),
            ..ProviderInfo::default()
        };
        let mut state = SubState::default();
        remember_addresses(&source, &mut state, &downgrade, &fetched, 1_000);
        assert!(state.fallback_url.is_none());

        let upgrade = ProviderInfo {
            fallback_url: Some("https://reserve.example.com/sub/bbbb".to_owned()),
            ..ProviderInfo::default()
        };
        remember_addresses(&source, &mut state, &upgrade, &fetched, 1_000);
        assert_eq!(
            state.fallback_url.as_deref(),
            Some("https://reserve.example.com/sub/bbbb")
        );
    }

    fn moved(new_url: Option<&str>, new_domain: Option<&str>) -> ProviderInfo {
        ProviderInfo {
            new_url: new_url.map(str::to_owned),
            new_domain: new_domain.map(str::to_owned),
            ..ProviderInfo::default()
        }
    }

    #[test]
    fn new_domain_keeps_the_path_and_query() {
        let requested = url("https://old.example.com/sub/abcd?x=1");
        let target = moved_to(
            &moved(None, Some("new.example.com")),
            &requested,
            &requested,
        );
        assert_eq!(target, Some(url("https://new.example.com/sub/abcd?x=1")));

        let requested = url("https://old.example.com:8443/sub/abcd");
        let target = moved_to(
            &moved(None, Some("new.example.com")),
            &requested,
            &requested,
        );
        assert_eq!(target, Some(url("https://new.example.com:8443/sub/abcd")));
    }

    #[test]
    fn new_url_replaces_the_whole_address() {
        let requested = url("https://old.example.com/sub/abcd");
        let info = moved(Some("https://moved.example.com/other/efgh"), None);
        assert_eq!(
            moved_to(&info, &requested, &requested),
            Some(url("https://moved.example.com/other/efgh"))
        );
    }

    #[test]
    fn a_move_from_an_http_answer_is_ignored() {
        let requested = url("http://old.example.com/sub/abcd");
        let info = moved(None, Some("new.example.com"));
        assert_eq!(moved_to(&info, &requested, &requested), None);
    }

    #[test]
    fn a_move_to_http_is_ignored() {
        let requested = url("https://old.example.com/sub/abcd");
        let info = moved(Some("http://moved.example.com/sub/abcd"), None);
        assert_eq!(moved_to(&info, &requested, &requested), None);
    }

    #[test]
    fn a_move_to_the_same_address_or_nowhere_is_ignored() {
        let requested = url("https://old.example.com/sub/abcd");
        assert_eq!(
            moved_to(
                &moved(None, Some("old.example.com")),
                &requested,
                &requested
            ),
            None
        );
        assert_eq!(moved_to(&moved(None, None), &requested, &requested), None);
    }

    #[test]
    fn a_hostile_domain_cannot_smuggle_a_path_or_credentials() {
        let requested = url("https://old.example.com/sub/abcd");
        for domain in [
            "evil.example.com/x",
            "user@evil.example.com",
            "evil.example.com:8443",
            "[::1]",
            "a b",
            "a?b",
            "",
        ] {
            let info = moved(None, Some(domain));
            assert_eq!(moved_to(&info, &requested, &requested), None, "{domain:?}");
        }
    }

    #[test]
    fn summary_lists_title_nodes_traffic_and_expiry() {
        let mut info = ProviderInfo::default();
        assert_eq!(summary(&info, 3, &TimeZone::UTC, &[]), "узлов: 3");
        info.title = Some("Тест".to_owned());
        info.usage = Some(raycat_subscription::Usage {
            upload: 1,
            download: 2,
            total: 100,
            expire: 0,
        });
        assert_eq!(
            summary(&info, 2, &TimeZone::UTC, &[]),
            "Тест, узлов: 2, трафик: 3 Б из 100 Б, срок не ограничен"
        );
        if let Some(usage) = &mut info.usage {
            usage.total = 0;
            usage.expire = 1_790_596_800;
        }
        assert_eq!(
            summary(&info, 2, &TimeZone::UTC, &[]),
            "Тест, узлов: 2, трафик: 3 Б (без лимита), срок до 28.09.2026"
        );
        info.title = Some("Панель https://a.example.com/sub/token1234 и token1234".to_owned());
        let line = summary(
            &info,
            2,
            &TimeZone::UTC,
            &["https://a.example.com/sub/token1234"],
        );
        assert!(!line.contains("token1234"), "{line}");
        assert!(!line.contains("https://"), "{line}");
    }

    #[test]
    fn the_device_comes_from_the_most_specific_seed() {
        let text = |sub_extra: &str, device: &str| {
            format!(
                "{device}\n[[subscription]]\nname = \"a\"\nurl = \"https://a.example.com/x/abcd\"\napp = \"happ\"\nplatform = \"windows\"\n{sub_extra}"
            )
        };
        let load = |text: &str| Config::from_toml_str(text, &Env::new()).unwrap();

        let plain = load(&text("", ""));
        assert_eq!(
            machine_id_for(&plain, &plain.subscriptions[0], "stored").1,
            Origin::StateFile
        );
        let id = format!("{:032x}", 1);
        let device_id = load(&text("", &format!("[device]\nmachine_id = \"{id}\"")));
        assert_eq!(
            machine_id_for(&device_id, &device_id.subscriptions[0], "stored"),
            (id, Origin::MachineId)
        );
        let device_seed = load(&text("", "[device]\nseed = \"общий\""));
        let with_seed = load(&text("seed = \"свой\"", "[device]\nseed = \"общий\""));
        let (shared, origin) =
            machine_id_for(&device_seed, &device_seed.subscriptions[0], "stored");
        assert_eq!(origin, Origin::DeviceSeed);
        let (own, origin) = machine_id_for(&with_seed, &with_seed.subscriptions[0], "stored");
        assert_eq!(origin, Origin::SubscriptionSeed);
        assert_ne!(shared, own);
        assert_eq!(shared, machine_id_from_seed("общий"));
    }

    #[test]
    fn refresh_applies_and_caches_the_answer() {
        let panel = FakePanel::start(|_| {
            http_response(
                "200 OK",
                &[(
                    "Subscription-Userinfo",
                    "upload=1; download=2; total=100; expire=0",
                )],
                LINKS,
            )
        });
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("refresh");
        let store = store(&temp);

        let done = refresh(&source, &store, 0, 1_000);
        let Outcome::Applied(analysis) = done.outcome else {
            panic!("ответ не применён");
        };
        assert_eq!(analysis.nodes.len(), 2);
        assert_eq!(done.next_in, Duration::from_secs(12 * 3_600));

        let cached = source.cached(&store).unwrap();
        assert_eq!((cached.fetched_at, cached.nodes.len()), (1_000, 2));
        let (state, body) = store.load("тест");
        assert_eq!(state.next_update, 1_000 + 12 * 3_600);
        assert!(state.last_error.is_none());
        assert_eq!(body.unwrap(), LINKS.as_bytes());

        let requests = panel.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET /sub/token1234 HTTP/1.1\r\n"));
        assert!(requests[0].contains("\r\nUser-Agent: Happ/"));
        assert!(requests[0].contains("\r\nX-Hwid: "));
    }

    #[test]
    fn provider_node_names_are_scrubbed_on_ingestion_and_from_cache() {
        let links = "ss://aes-128-gcm:secret@203.0.113.5:8388#Node%20token1234\nss://aes-128-gcm:secret@203.0.113.6:8388#Node%20https%3A%2F%2Fa.example.com%2Fsub%2Ftoken1234\n";
        let panel = FakePanel::start(move |_| http_response("200 OK", &[], links));
        let link = panel.url("/sub/token1234");
        let (_, source) = source_for(&link);
        let temp = TempDir::new("node-name-ingest");
        let store = store(&temp);

        let done = refresh(&source, &store, 0, 1_000);
        let Outcome::Applied(analysis) = done.outcome else {
            panic!("ответ не применён");
        };
        assert_eq!(analysis.nodes[0].name, "Node …1234");
        assert_eq!(analysis.nodes[1].name, "Node <ссылка скрыта>");
        assert!(
            analysis
                .nodes
                .iter()
                .all(|node| !node.name.contains("token1234")),
            "{:?}",
            analysis.nodes
        );

        let cached = source.cached(&store).unwrap();
        assert_eq!(cached.nodes[0].name, "Node …1234");
        assert_eq!(cached.nodes[1].name, "Node <ссылка скрыта>");
    }

    #[test]
    fn node_name_scrubbing_is_not_applied_twice_to_a_short_token() {
        let links = "ss://aes-128-gcm:secret@203.0.113.5:8388#Node-abc\n";
        let panel = FakePanel::start(move |_| http_response("200 OK", &[], links));
        let link = panel.url("/sub/x?token=abc");
        let (_, source) = source_for(&link);
        let temp = TempDir::new("node-name-short-token");
        let store = store(&temp);
        let done = refresh(&source, &store, 0, 1_000);
        let Outcome::Applied(analysis) = done.outcome else {
            panic!("ответ не применён");
        };
        assert_eq!(analysis.nodes[0].name, "Node-…");
        assert_eq!(source.cached(&store).unwrap().nodes[0].name, "Node-…");
        assert!(!analysis.nodes[0].name.contains("abc"));
    }

    #[test]
    fn cached_routing_reads_the_profile_without_side_effects() {
        let encoded = {
            use base64::Engine as _;
            let profile = serde_json::json!({
                "name": "Кэш",
                "directSites": ["example.org"],
                "proxySites": ["blocked.example"],
            });
            base64::engine::general_purpose::STANDARD.encode(profile.to_string())
        };
        let routing_header = format!("happ://routing/add/{encoded}");
        let panel = FakePanel::start(move |_| {
            http_response("200 OK", &[("Routing", routing_header.as_str())], LINKS)
        });
        let (config, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("cached-routing");
        let store = store(&temp);
        assert!(matches!(
            refresh(&source, &store, 0, 1_000).outcome,
            Outcome::Applied(_)
        ));

        let read_only = Store::read_only(temp.path().to_path_buf());
        let routing = cached_routing(&read_only, &config.subscriptions[0]).unwrap();
        let Routing::Profile(profile) = routing else {
            panic!("ожидался профиль маршрутизации");
        };
        assert_eq!(profile.name, "Кэш");
        assert_eq!(profile.direct_sites, ["example.org"]);
        assert_eq!(profile.proxy_sites, ["blocked.example"]);

        let missing = temp.path().join("absent");
        assert!(
            cached_routing(&Store::read_only(missing.clone()), &config.subscriptions[0]).is_none()
        );
        assert!(
            !missing.exists(),
            "чтение кэша не должно создавать каталоги"
        );

        let other = config_for("https://other.example.com/sub/token1234", "");
        assert!(cached_routing(&read_only, &other.subscriptions[0]).is_none());
    }

    #[test]
    fn a_bad_answer_keeps_the_last_working_one() {
        let calls = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&calls);
        let panel = FakePanel::start(move |_| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                http_response("200 OK", &[], LINKS)
            } else {
                http_response("500 Internal Server Error", &[], "boom")
            }
        });
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("keep");
        let store = store(&temp);
        assert!(matches!(
            refresh(&source, &store, 0, 1_000).outcome,
            Outcome::Applied(_)
        ));

        let second = refresh(&source, &store, 0, 2_000);
        let Outcome::Failed(reason) = second.outcome else {
            panic!("ошибка панели должна быть сбоем");
        };
        assert!(reason.contains("500"), "{reason}");
        assert_eq!(second.next_in, retry_delay(1, true));

        let (state, body) = store.load("тест");
        assert_eq!(state.fetched_at, 1_000);
        assert_eq!(state.next_update, 2_000 + retry_delay(1, true).as_secs());
        assert!(state.last_error.unwrap().contains("500"));
        assert_eq!(body.unwrap(), LINKS.as_bytes());
        assert_eq!(source.cached(&store).unwrap().nodes.len(), 2);
    }

    /// Панель, которая первым запросом отдаёт рабочий ответ, а дальше — `later`.
    fn then_answers(later: String) -> FakePanel {
        let calls = Arc::new(AtomicU32::new(0));
        FakePanel::start(move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                http_response("200 OK", &[], LINKS)
            } else {
                later.clone()
            }
        })
    }

    fn after_a_good_answer(later: String, failures: u32) -> Refresh {
        let panel = then_answers(later);
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("after-good");
        let store = store(&temp);
        assert!(matches!(
            refresh(&source, &store, 0, 1_000).outcome,
            Outcome::Applied(_)
        ));
        refresh(&source, &store, failures, 2_000)
    }

    const STUB_LINK: &str =
        "vless://00000000-0000-0000-0000-000000000000@0.0.0.0:1?security=none#Expired%20stub\n";
    const HOURS: u64 = 3_600;

    #[test]
    fn server_errors_back_off_with_a_ceiling() {
        let later = http_response("503 Service Unavailable", &[], "");
        let first = after_a_good_answer(later.clone(), 0);
        assert!(matches!(first.outcome, Outcome::Failed(_)));
        assert_eq!(first.next_in, Duration::from_secs(30));
        let fifth = after_a_good_answer(later.clone(), 4);
        assert_eq!(fifth.next_in, Duration::from_secs(480));
        let endless = after_a_good_answer(later, 50);
        assert_eq!(endless.next_in, Duration::from_secs(30 * 60));
    }

    #[test]
    fn a_stub_is_rechecked_hourly_however_often_it_repeats() {
        let later = http_response("200 OK", &[("x-hwid-max-devices-reached", "true")], "");
        for failures in [0, 1, 7, 50] {
            let done = after_a_good_answer(later.clone(), failures);
            assert!(matches!(done.outcome, Outcome::Rejected(_)), "{failures}");
            assert_eq!(done.next_in, Duration::from_secs(HOURS), "{failures}");
        }
    }

    #[test]
    fn a_stub_node_list_is_rechecked_within_an_hour_whatever_the_provider_asks() {
        let later = http_response("200 OK", &[("profile-update-interval", "24")], STUB_LINK);
        let done = after_a_good_answer(later, 5);
        let Outcome::Rejected(reason) = done.outcome else {
            panic!("заглушка должна быть отклонена");
        };
        assert!(reason.contains("Expired stub"), "{reason}");
        assert_eq!(done.next_in, Duration::from_secs(HOURS));
    }

    #[test]
    fn client_errors_are_rechecked_hourly() {
        for status in ["403 Forbidden", "404 Not Found", "410 Gone"] {
            let done = after_a_good_answer(http_response(status, &[], ""), 3);
            assert!(matches!(done.outcome, Outcome::Rejected(_)), "{status}");
            assert_eq!(done.next_in, Duration::from_secs(HOURS), "{status}");
        }
    }

    #[test]
    fn too_many_requests_waits_at_least_as_long_as_the_panel_asks() {
        let plain = http_response("429 Too Many Requests", &[], "");
        let done = after_a_good_answer(plain, 0);
        assert!(matches!(done.outcome, Outcome::Rejected(_)));
        assert_eq!(done.next_in, Duration::from_secs(HOURS));

        let short = http_response("429 Too Many Requests", &[("Retry-After", "60")], "");
        assert_eq!(
            after_a_good_answer(short, 0).next_in,
            Duration::from_secs(HOURS)
        );
        let long = http_response("429 Too Many Requests", &[("Retry-After", "172800")], "");
        assert_eq!(
            after_a_good_answer(long, 0).next_in,
            Duration::from_secs(24 * HOURS)
        );
    }

    #[test]
    fn a_server_error_waits_for_retry_after_when_it_is_longer() {
        let later = http_response("503 Service Unavailable", &[("Retry-After", "3600")], "");
        let done = after_a_good_answer(later, 0);
        assert!(matches!(done.outcome, Outcome::Failed(_)));
        assert_eq!(done.next_in, Duration::from_secs(HOURS));
    }

    #[test]
    fn a_shorter_configured_interval_applies_to_stubs_a_longer_one_does_not() {
        for (configured, expected) in [("6h", HOURS), ("30m", 1_800), ("10m", 600)] {
            let panel = then_answers(http_response(
                "200 OK",
                &[("x-hwid-max-devices-reached", "true")],
                "",
            ));
            let extra = format!("update_interval = \"{configured}\"\n");
            let config = config_for(&panel.url("/sub/token1234"), &extra);
            let source = Source::new(&config, &config.subscriptions[0], MACHINE_ID).unwrap();
            let temp = TempDir::new("configured");
            let store = store(&temp);
            refresh(&source, &store, 0, 1_000);
            let done = refresh(&source, &store, 0, 2_000);
            assert!(matches!(done.outcome, Outcome::Rejected(_)), "{configured}");
            assert_eq!(done.next_in, Duration::from_secs(expected), "{configured}");
            assert_eq!(
                store.load("тест").0.next_update,
                2_000 + expected,
                "{configured}"
            );
        }
    }

    #[test]
    fn the_last_known_provider_interval_comes_from_the_cache() {
        let panel = FakePanel::start(|_| {
            http_response("200 OK", &[("profile-update-interval", "3")], LINKS)
        });
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("known-interval");
        let store = store(&temp);
        let (state, body) = store.load("тест");
        assert_eq!(last_known_interval(&state, body.as_deref()), None);

        refresh(&source, &store, 0, 1_000);
        let (state, body) = store.load("тест");
        assert_eq!(
            last_known_interval(&state, body.as_deref()),
            Some(Duration::from_secs(3 * HOURS))
        );
        assert_eq!(last_known_interval(&state, None), None);
    }

    #[test]
    fn an_unreachable_panel_backs_off_and_keeps_the_cache() {
        let panel = FakePanel::start(|_| http_response("200 OK", &[], LINKS));
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("unreachable");
        let store = store(&temp);
        assert!(matches!(
            refresh(&source, &store, 0, 1_000).outcome,
            Outcome::Applied(_)
        ));
        drop(panel);

        let failed = refresh(&source, &store, 2, 3_000);
        assert!(matches!(failed.outcome, Outcome::Failed(_)));
        assert_eq!(failed.next_in, retry_delay(3, true));
        assert!(store.load("тест").0.last_error.is_some());
        assert_eq!(store.load("тест").0.failures, 3);
        assert_eq!(source.cached(&store).unwrap().nodes.len(), 2);
    }

    #[test]
    fn without_a_cache_retries_are_capped_lower() {
        let panel = FakePanel::start(|_| http_response("200 OK", &[], LINKS));
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        drop(panel);
        let temp = TempDir::new("cold");
        let store = store(&temp);
        let failed = refresh(&source, &store, 50, 1_000);
        assert!(matches!(failed.outcome, Outcome::Failed(_)));
        assert_eq!(failed.next_in, Duration::from_secs(10 * 60));
    }

    #[test]
    fn a_private_fallback_on_another_port_is_refused_as_provider_chosen() {
        let reserve = FakePanel::start(|_| http_response("200 OK", &[], LINKS));
        let reserve_url = reserve.url("/reserve/tokenABCD");
        let main = FakePanel::start(move |_| {
            http_response("200 OK", &[("Fallback-Url", reserve_url.as_str())], LINKS)
        });
        let (_, source) = source_for(&main.url("/sub/token1234"));
        let temp = TempDir::new("fallback");
        let store = store(&temp);
        assert!(matches!(
            refresh(&source, &store, 0, 1_000).outcome,
            Outcome::Applied(_)
        ));
        assert_eq!(
            store.load("тест").0.fallback_url,
            Some(reserve.url("/reserve/tokenABCD"))
        );
        assert_eq!(reserve.requests(), Vec::<String>::new());
        drop(main);

        let second = refresh(&source, &store, 0, 2_000);
        let Outcome::Failed(reason) = second.outcome else {
            panic!("приватный fallback на другом порту должен быть отклонён");
        };
        assert!(reason.contains("внутреннюю сеть"), "{reason}");
        assert_eq!(reserve.requests(), Vec::<String>::new());
    }

    #[test]
    fn a_relative_redirect_over_a_real_socket_reaches_the_answer() {
        let panel = FakePanel::start(|head| {
            if head.starts_with("GET /sub/token1234 ") {
                http_response("302 Found", &[("Location", "../moved/tokenZZZZ")], "")
            } else {
                http_response("200 OK", &[], LINKS)
            }
        });
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("redirect");
        let store = store(&temp);
        assert!(matches!(
            refresh(&source, &store, 0, 1_000).outcome,
            Outcome::Applied(_)
        ));
        let requests = panel.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].starts_with("GET /moved/tokenZZZZ HTTP/1.1\r\n"));
    }

    #[test]
    fn one_budget_covers_redirects_and_a_slow_server() {
        let panel = FakePanel::start(|head| {
            if head.starts_with("GET /sub/token1234 ") {
                http_response("302 Found", &[("Location", "/slow")], "")
            } else {
                std::thread::sleep(Duration::from_millis(400));
                http_response("200 OK", &[], LINKS)
            }
        });
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("budget");
        let store = store(&temp);
        let started = Instant::now();
        let done = refresh_until(
            &source,
            &store,
            0,
            1_000,
            started + Duration::from_millis(250),
        );
        let Outcome::Failed(reason) = done.outcome else {
            panic!("медленный сервер должен упереться в бюджет");
        };
        assert!(reason.contains("срок"), "{reason}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_cache_for_another_link_is_not_used() {
        let panel = FakePanel::start(|_| http_response("200 OK", &[], LINKS));
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("foreign");
        let store = store(&temp);
        refresh(&source, &store, 0, 1_000);
        assert!(source.cached(&store).is_some());

        let (_, other) = source_for(&panel.url("/sub/another5678"));
        assert!(other.cached(&store).is_none());
    }

    #[test]
    fn a_stub_answer_does_not_replace_the_cache() {
        let calls = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&calls);
        let panel = FakePanel::start(move |_| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                http_response("200 OK", &[], LINKS)
            } else {
                http_response("200 OK", &[("x-hwid-max-devices-reached", "true")], "")
            }
        });
        let (_, source) = source_for(&panel.url("/sub/token1234"));
        let temp = TempDir::new("stub");
        let store = store(&temp);
        refresh(&source, &store, 0, 1_000);
        let second = refresh(&source, &store, 0, 2_000);
        assert!(matches!(second.outcome, Outcome::Rejected(_)));
        assert_eq!(store.load("тест").1.unwrap(), LINKS.as_bytes());
    }
}
