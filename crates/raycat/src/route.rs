//! `raycat route`: куда попадёт домен или IP по правилам настроек. Разбор полностью
//! офлайн: правила xray повторяются в том же порядке и с той же семантикой, что и при
//! сборке конфига, кэш подписок читается только на чтение, демон не обязателен.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::ArgMatches;
use raycat_config::{Action, Config, DomainMatch, Env, Mode, Rule, domain_name_problem};
use raycat_netfilter::Cidr;
use raycat_subscription::{Routing, RoutingProfile};
use raycat_xray::{Domain, DomainKind, PRIVATE_NETWORKS, Rule as XrayRule, Subnet};
use serde::Serialize;

use crate::cli;
use crate::client::Client;
use crate::paths;
use crate::plan;
use crate::store::Store;
use crate::updater;
use crate::util::{mask_links, sanitize};

fn subscription_urls(config: &Config) -> Vec<&str> {
    config
        .subscriptions
        .iter()
        .map(|subscription| subscription.url.expose())
        .collect()
}

/// Ссылки и части ссылок скрываются до замены управляющих символов: иначе
/// перевод строки внутри ссылки превратился бы в пробел и открыл её хвост.
fn scrub_text(text: &str, urls: &[&str]) -> String {
    let masked = mask_links(text);
    let redacted = raycat_subscription::redact_in(&masked, urls);
    sanitize(&redacted)
}

/// Порядок слоёв маршрутизации: он же порядок правил в собранном конфиге xray.
pub(crate) const ORDER: [&str; 6] = [
    "private",
    "custom",
    "ru_direct",
    "provider",
    "exit",
    "default",
];

const CLIENT_TIMEOUT: Duration = Duration::from_secs(1);

/// Цель маршрута: домен в нижнем регистре или IP-адрес.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Domain(String),
    Ip(IpAddr),
}

impl Target {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let raw = text.trim();
        if raw.is_empty() {
            return Err("укажите домен или IP-адрес".to_owned());
        }
        if raw.chars().any(char::is_control) || raw.chars().any(char::is_whitespace) {
            return Err("некорректная цель: пробелы и управляющие символы недопустимы".to_owned());
        }
        if let Ok(ip) = raw.parse::<IpAddr>() {
            return Ok(Self::Ip(ip));
        }
        let lower = raw.to_ascii_lowercase();
        // Четыре числовых сегмента — попытка записать IPv4; ошибку вроде 999.1.1.1
        // не стоит принимать за домен.
        if lower
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
            && lower.split('.').count() == 4
        {
            return Err("некорректный IP-адрес: ожидается IPv4 или IPv6".to_owned());
        }
        if let Some(problem) = domain_name_problem(&lower) {
            return Err(format!("некорректная цель: {}", scrub_text(&problem, &[])));
        }
        Ok(Self::Domain(lower))
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Domain(_) => "domain",
            Self::Ip(_) => "ip",
        }
    }

    pub(crate) fn text(&self) -> String {
        match self {
            Self::Domain(name) => name.clone(),
            Self::Ip(ip) => ip.to_string(),
        }
    }
}

pub(crate) fn parse_target(text: &str) -> Result<Target, String> {
    Target::parse(text)
}

pub(crate) fn parse_source(text: &str) -> Result<IpAddr, String> {
    text.trim()
        .parse::<IpAddr>()
        .map_err(|_| "некорректный IP-адрес источника: ожидается IPv4 или IPv6".to_owned())
}

/// Слой, который принял решение.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    Private,
    Custom,
    RuDirect,
    Provider,
    Exit,
    Default,
}

impl Layer {
    fn key(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Custom => "custom",
            Self::RuDirect => "ru_direct",
            Self::Provider => "provider",
            Self::Exit => "exit",
            Self::Default => "default",
        }
    }
}

fn action_key(action: Action) -> &'static str {
    match action {
        Action::Direct => "direct",
        Action::Proxy => "proxy",
        Action::Block => "block",
    }
}

fn action_ru(action: Action) -> &'static str {
    match action {
        Action::Direct => "напрямую",
        Action::Proxy => "через VPN",
        Action::Block => "заблокировать",
    }
}

fn action_ru_key(key: &str) -> &'static str {
    match key {
        "direct" => "напрямую",
        "proxy" => "через VPN",
        "block" => "заблокировать",
        _ => "неизвестно",
    }
}

fn via_key(action: Action) -> &'static str {
    match action {
        Action::Direct => "direct",
        Action::Proxy => "vpn",
        Action::Block => "block",
    }
}

/// Состояние правил провайдера для JSON и человеческого вывода.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ProviderStatus {
    pub(crate) enabled: bool,
    pub(crate) available: bool,
    pub(crate) profile: Option<String>,
    pub(crate) rules: usize,
    pub(crate) skipped: usize,
    pub(crate) note: Option<String>,
}

/// Переведённые правила провайдера и сведения о том, откуда они взялись.
#[derive(Debug, Clone)]
pub(crate) struct ProviderLayer {
    enabled: bool,
    profile: Option<String>,
    rules: Vec<XrayRule>,
    applied: usize,
    skipped: usize,
    note: Option<String>,
}

impl ProviderLayer {
    pub(crate) fn disabled() -> Self {
        Self {
            enabled: false,
            profile: None,
            rules: Vec::new(),
            applied: 0,
            skipped: 0,
            note: Some("маршрутизация провайдера выключена".to_owned()),
        }
    }

    pub(crate) fn unavailable(note: String) -> Self {
        Self {
            enabled: true,
            profile: None,
            rules: Vec::new(),
            applied: 0,
            skipped: 0,
            note: Some(note),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_profile(profile: &RoutingProfile) -> Self {
        Self::from_profile_with(profile, &[])
    }

    fn from_profile_with(profile: &RoutingProfile, urls: &[&str]) -> Self {
        let (report, rules) = plan::translate(profile);
        let profile = if report.name.trim().is_empty() {
            "без названия".to_owned()
        } else {
            scrub_text(&report.name, urls)
        };
        let note = profile_note(
            profile.as_str(),
            report.applied,
            report.skipped.len(),
            rules.len(),
        )
        .map(|note| scrub_text(&note, urls));
        Self {
            enabled: true,
            profile: Some(profile),
            rules,
            applied: report.applied,
            skipped: report.skipped.len(),
            note,
        }
    }

    pub(crate) fn status(&self) -> ProviderStatus {
        ProviderStatus {
            enabled: self.enabled,
            available: self.enabled && self.profile.is_some(),
            profile: self.profile.clone(),
            rules: self.applied,
            skipped: self.skipped,
            note: self.note.clone(),
        }
    }
}

fn profile_note(profile: &str, applied: usize, skipped: usize, rules: usize) -> Option<String> {
    if rules == 0 && applied == 0 && skipped == 0 {
        Some(format!(
            "профиль провайдера «{profile}» не содержит правил раздельной маршрутизации (глобальный прокси или пустые списки)"
        ))
    } else if skipped > 0 {
        Some(format!(
            "профиль провайдера «{profile}»: применено правил {applied}, пропущено {skipped}"
        ))
    } else {
        None
    }
}

/// Загружает профиль провайдера из кэша подписок, ничего не создавая на диске.
pub(crate) fn provider_layer(config: &Config, env: &Env, root: bool) -> ProviderLayer {
    if !config.routing.provider {
        return ProviderLayer::disabled();
    }
    let state = match paths::state_dir(env, root) {
        Ok(state) => state,
        Err(error) => {
            return ProviderLayer::unavailable(format!(
                "правила провайдера недоступны: не удалось определить каталог состояния ({error})"
            ));
        }
    };
    let store = Store::read_only(state);
    let routings: Vec<Option<Routing>> = config
        .subscriptions
        .iter()
        .map(|subscription| updater::cached_routing(&store, subscription))
        .collect();
    let Some(profile) = plan::provider_profile(config, routings.iter().map(Option::as_ref)) else {
        let hint = if root {
            ""
        } else {
            "; если служба запущена от root, повторите с sudo"
        };
        return ProviderLayer::unavailable(format!(
            "правила провайдера недоступны: в кэше подписок нет профиля маршрутизации{hint}"
        ));
    };
    ProviderLayer::from_profile_with(profile, &subscription_urls(config))
}

/// Дополнительные выходы (`[[exit]]`) для выбора по IP-адресу источника.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExitRoute {
    pub(crate) name: Option<String>,
    pub(crate) sources: Vec<Cidr>,
}

/// Выходы, которые действуют в текущем режиме: в proxy `sources` не применяются
/// (об этом предупреждает разбор настроек), в gateway они выбирают выход по источнику.
fn exit_routes(config: &Config) -> Vec<ExitRoute> {
    if !matches!(config.mode, Mode::Gateway { .. }) {
        return Vec::new();
    }
    config
        .exits
        .iter()
        .map(|exit| ExitRoute {
            name: Some(exit.name.clone()),
            sources: exit.sources.clone(),
        })
        .collect()
}

fn match_exit(source: Option<IpAddr>, exits: &[ExitRoute]) -> Option<(usize, &ExitRoute, &Cidr)> {
    let source = source?;
    exits.iter().enumerate().find_map(|(index, exit)| {
        exit.sources
            .iter()
            .find(|net| net.contains_ip(source))
            .map(|net| (index, exit, net))
    })
}

/// Выходы, разделённые по доступности в собранном конфиге.
struct ExitResolution {
    available: Vec<ExitRoute>,
    unavailable: Vec<ExitRoute>,
}

fn resolve_exits(config: &Config, env: &Env, root: bool) -> ExitResolution {
    let all = exit_routes(config);
    if all.is_empty() {
        return ExitResolution {
            available: Vec::new(),
            unavailable: Vec::new(),
        };
    }
    let Ok(state) = paths::state_dir(env, root) else {
        return ExitResolution {
            available: Vec::new(),
            unavailable: all,
        };
    };
    let store = Store::read_only(state);
    let available_flags = compiled_exits(config, &store);
    let mut resolution = ExitResolution {
        available: Vec::new(),
        unavailable: Vec::new(),
    };
    for (index, exit) in all.into_iter().enumerate() {
        if available_flags.get(index).copied().unwrap_or(false) {
            resolution.available.push(exit);
        } else {
            resolution.unavailable.push(exit);
        }
    }
    resolution
}

/// Проверяет выходы тем же компилятором xray, что и демон: выход без доступных
/// узлов не получает балансировщик и правила, поэтому его нужно пропустить.
fn compiled_exits(config: &Config, store: &Store) -> Vec<bool> {
    let count = config.exits.len();
    if count == 0 {
        return Vec::new();
    }
    let urls = subscription_urls(config);
    let subscriptions: Vec<raycat_xray::Subscription> = config
        .subscriptions
        .iter()
        .map(|subscription| {
            let nodes = updater::cached_nodes(store, subscription)
                .unwrap_or_default()
                .into_iter()
                .map(|mut node| {
                    node.name = scrub_text(&node.name, &urls);
                    node
                })
                .filter(|node| subscription.allows(&node.name))
                .collect();
            raycat_xray::Subscription {
                id: subscription.name.clone(),
                nodes,
            }
        })
        .collect();
    if subscriptions
        .iter()
        .all(|subscription| subscription.nodes.is_empty())
    {
        return vec![false; count];
    }
    let mode = match config.mode {
        Mode::Proxy { listen } => raycat_xray::Mode::Proxy { listen, auth: None },
        Mode::Gateway { .. } => raycat_xray::Mode::Gateway {
            tproxy_port: raycat_netfilter::DEFAULT_TPROXY_PORT,
            mark: plan::own_mark(config).unwrap_or(0),
        },
    };
    let mut settings = raycat_xray::Settings::new(mode, PathBuf::from("/run/raycat/xray-api.sock"));
    settings.dns.resolvers.clone_from(&config.dns.resolvers);
    settings.exits = config
        .exits
        .iter()
        .map(|exit| raycat_xray::Exit {
            listen: exit.listen,
            sources: if matches!(config.mode, Mode::Gateway { .. }) {
                exit.sources
                    .iter()
                    .map(|net| raycat_xray::Subnet {
                        addr: net.addr(),
                        prefix: net.prefix(),
                    })
                    .collect()
            } else {
                Vec::new()
            },
            target: match &exit.target {
                raycat_config::ExitTarget::Subscription(name) => {
                    raycat_xray::ExitTarget::Subscription(name.clone())
                }
                raycat_config::ExitTarget::Node { subscription, node } => {
                    raycat_xray::ExitTarget::Node {
                        subscription: subscription.clone(),
                        node: node.clone(),
                    }
                }
            },
        })
        .collect();
    let Ok(compiled) = raycat_xray::compile(&subscriptions, &settings) else {
        return vec![false; count];
    };
    let mut available = vec![false; count];
    if let Some(balancers) = compiled
        .config
        .get("routing")
        .and_then(|routing| routing.get("balancers"))
        .and_then(serde_json::Value::as_array)
    {
        for (index, slot) in available.iter_mut().enumerate() {
            let tag = format!("exit-{index}");
            *slot = balancers.iter().any(|balancer| {
                balancer.get("tag").and_then(serde_json::Value::as_str) == Some(tag.as_str())
            });
        }
    }
    available
}

fn note_unavailable_exit(
    config: &Config,
    decision: &mut Decision,
    source: Option<IpAddr>,
    unavailable: &[ExitRoute],
) {
    if decision.layer != "default" {
        return;
    }
    let Some((_index, exit, _net)) = match_exit(source, unavailable) else {
        return;
    };
    let urls = subscription_urls(config);
    let name = exit
        .name
        .as_deref()
        .map_or_else(|| "без имени".to_owned(), |name| scrub_text(name, &urls));
    let _ = write!(
        decision.reason,
        "; выход «{name}» не действует: в кэше подписок нет его узлов"
    );
}

/// Итог разбора маршрута.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Decision {
    pub(crate) target: String,
    pub(crate) kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<String>,
    pub(crate) action: &'static str,
    pub(crate) via: String,
    pub(crate) layer: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rule_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) matcher: Option<String>,
    pub(crate) reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) node: Option<String>,
    pub(crate) provider: ProviderStatus,
    pub(crate) order: [&'static str; 6],
}

struct Verdict {
    action: Action,
    layer: Layer,
    rule_index: Option<usize>,
    matcher: Option<String>,
    reason: String,
    via: Option<String>,
}

impl Verdict {
    fn new(action: Action, layer: Layer, matcher: Option<String>, reason: String) -> Self {
        Self {
            action,
            layer,
            rule_index: None,
            matcher,
            reason,
            via: None,
        }
    }

    fn with_rule(mut self, index: usize) -> Self {
        self.rule_index = Some(index);
        self
    }

    fn with_via(mut self, via: String) -> Self {
        self.via = Some(via);
        self
    }

    fn finish(self, target: &Target, source: Option<IpAddr>, provider: ProviderStatus) -> Decision {
        Decision {
            target: target.text(),
            kind: target.kind(),
            source: source.map(|ip| ip.to_string()),
            action: action_key(self.action),
            via: self.via.unwrap_or_else(|| via_key(self.action).to_owned()),
            layer: self.layer.key(),
            rule_index: self.rule_index,
            matcher: self.matcher,
            reason: self.reason,
            node: None,
            provider,
            order: ORDER,
        }
    }
}

/// Решает маршрут по настройкам и переведённым правилам провайдера.
pub(crate) fn decide(
    config: &Config,
    target: &Target,
    source: Option<IpAddr>,
    provider: &ProviderLayer,
    exits: &[ExitRoute],
) -> Decision {
    let urls = subscription_urls(config);
    let mut decision = decide_inner(config, target, source, provider, exits, &urls);
    scrub_decision(&mut decision, &urls);
    decision
}

fn decide_inner(
    config: &Config,
    target: &Target,
    source: Option<IpAddr>,
    provider: &ProviderLayer,
    exits: &[ExitRoute],
    urls: &[&str],
) -> Decision {
    let status = provider.status();

    if let Target::Ip(ip) = target
        && let Some(matcher) = private_network(*ip)
    {
        let reason = format!(
            "адрес {ip} входит в частную или служебную сеть {matcher}: xray всегда пускает такие адреса напрямую, мимо VPN и своих правил"
        );
        return Verdict::new(
            Action::Direct,
            Layer::Private,
            Some(matcher.to_owned()),
            reason,
        )
        .finish(target, source, status);
    }

    for (index, rule) in config.routing.rules.iter().enumerate() {
        if let Some(matcher) = custom_match(rule, target) {
            let action = rule.action;
            let reason = format!(
                "первое подходящее правило из настроек: routing.rule[{index}] ({matcher}) — {}",
                action_ru(action)
            );
            return Verdict::new(action, Layer::Custom, Some(matcher), reason)
                .with_rule(index)
                .finish(target, source, status);
        }
    }

    if config.routing.ru_direct
        && let Some((matcher, reason)) = ru_direct_match(target)
    {
        return Verdict::new(Action::Direct, Layer::RuDirect, Some(matcher), reason)
            .finish(target, source, status);
    }

    for rule in &provider.rules {
        if let Some(matcher) = provider_match(rule, target) {
            let action = xray_action(rule.action);
            let profile = provider
                .profile
                .as_deref()
                .unwrap_or("без названия")
                .to_owned();
            let reason = format!(
                "профиль провайдера «{profile}»: правило {} совпало по {matcher}",
                action_ru(action)
            );
            return Verdict::new(action, Layer::Provider, Some(matcher), reason)
                .finish(target, source, status);
        }
    }

    if let Some((_index, exit, net)) = match_exit(source, exits) {
        let name = exit
            .name
            .as_deref()
            .map(|name| scrub_text(name, urls))
            .filter(|name| !name.is_empty());
        let shown = name.clone().unwrap_or_else(|| "без имени".to_owned());
        let matcher = format_cidr(net);
        let source_text = source.map_or_else(String::new, |ip| ip.to_string());
        let reason = format!(
            "источник {source_text} подходит под выход «{shown}» (сеть {matcher}); трафик пойдёт через этот выход"
        );
        let via = name.map_or_else(|| "exit".to_owned(), |name| format!("exit:{name}"));
        return Verdict::new(Action::Proxy, Layer::Exit, Some(matcher), reason)
            .with_via(via)
            .finish(target, source, status);
    }

    let reason =
        "ни одно правило не подошло: трафик идёт через VPN через балансировщик auto".to_owned();
    Verdict::new(Action::Proxy, Layer::Default, None, reason).finish(target, source, status)
}

fn xray_action(action: raycat_xray::Action) -> Action {
    match action {
        raycat_xray::Action::Direct => Action::Direct,
        raycat_xray::Action::Proxy => Action::Proxy,
        raycat_xray::Action::Block => Action::Block,
    }
}

fn private_networks() -> &'static [(&'static str, Cidr)] {
    static NETS: OnceLock<Vec<(&'static str, Cidr)>> = OnceLock::new();
    NETS.get_or_init(|| {
        PRIVATE_NETWORKS
            .into_iter()
            .filter_map(|text| text.parse::<Cidr>().ok().map(|net| (text, net)))
            .collect()
    })
}

fn private_network(ip: IpAddr) -> Option<&'static str> {
    private_networks()
        .iter()
        .find_map(|(text, net)| net.contains_ip(ip).then_some(*text))
}

/// Совпадение домена с записью правила: граница метки обязательна, `*.example.ru`
/// покрывает сам `example.ru` и его поддомены, но не `notexample.ru`.
pub(crate) fn domain_matches(name: &str, subdomains: bool, domain: &str) -> bool {
    domain == name
        || (subdomains
            && domain
                .strip_suffix(name)
                .is_some_and(|head| head.ends_with('.')))
}

fn format_domain(domain: &DomainMatch) -> String {
    if domain.subdomains {
        format!("*.{}", domain.name)
    } else {
        domain.name.clone()
    }
}

fn format_xray_domain(domain: &Domain) -> String {
    match domain.kind {
        DomainKind::Full => domain.name.clone(),
        DomainKind::Subdomains => format!("*.{}", domain.name),
        DomainKind::Keyword => format!("keyword:{}", domain.name),
    }
}

fn format_cidr(net: &Cidr) -> String {
    let full = if net.is_ipv4() { 32 } else { 128 };
    if net.prefix() == full {
        net.addr().to_string()
    } else {
        net.to_string()
    }
}

fn format_subnet(subnet: Subnet) -> String {
    let full = if subnet.addr.is_ipv4() { 32 } else { 128 };
    if subnet.prefix == full {
        subnet.addr.to_string()
    } else {
        format!("{}/{}", subnet.addr, subnet.prefix)
    }
}

fn custom_match(rule: &Rule, target: &Target) -> Option<String> {
    match target {
        Target::Domain(domain) => rule.domains.iter().find_map(|entry| {
            domain_matches(&entry.name, entry.subdomains, domain).then(|| format_domain(entry))
        }),
        Target::Ip(ip) => rule
            .ips
            .iter()
            .find_map(|net| net.contains_ip(*ip).then(|| format_cidr(net))),
    }
}

fn xray_domain_matches(domain: &Domain, target: &str) -> bool {
    match domain.kind {
        DomainKind::Full => target == domain.name,
        DomainKind::Subdomains => domain_matches(&domain.name, true, target),
        DomainKind::Keyword => target.contains(&domain.name),
    }
}

fn subnet_matches(subnet: Subnet, ip: IpAddr) -> bool {
    Cidr::containing(subnet.addr, subnet.prefix).is_ok_and(|net| net.contains_ip(ip))
}

fn provider_match(rule: &XrayRule, target: &Target) -> Option<String> {
    match target {
        Target::Domain(domain) => rule.domains.iter().find_map(|entry| {
            xray_domain_matches(entry, domain).then(|| format_xray_domain(entry))
        }),
        Target::Ip(ip) => rule
            .subnets
            .iter()
            .find_map(|subnet| subnet_matches(*subnet, *ip).then(|| format_subnet(*subnet))),
    }
}

fn ru_date_note() -> String {
    raycat_routing::data_date()
        .map_or_else(String::new, |date| format!(", данные RIPE NCC от {date}"))
}

fn ru_direct_match(target: &Target) -> Option<(String, String)> {
    match target {
        Target::Domain(domain) => raycat_routing::ru_zones().iter().find_map(|zone| {
            domain_matches(zone, true, domain).then(|| {
                let matcher = format!("*.{zone}");
                let reason = format!(
                    "домен входит в зону РФ {zone} пресета «Россия напрямую»{0}",
                    ru_date_note()
                );
                (matcher, reason)
            })
        }),
        Target::Ip(ip) => {
            let IpAddr::V4(v4) = ip else {
                return None;
            };
            raycat_routing::ru_ipv4().find_map(|(net, prefix)| {
                let cidr = Cidr::containing(IpAddr::V4(net), prefix).ok()?;
                cidr.contains_ip(IpAddr::V4(*v4)).then(|| {
                    let matcher = format_cidr(&cidr);
                    let reason = format!(
                        "адрес входит в российскую подсеть {matcher} пресета «Россия напрямую»{0}",
                        ru_date_note()
                    );
                    (matcher, reason)
                })
            })
        }
    }
}

/// Необязательный текущий узел из API демона; недоступность демона не ошибка.
fn current_node(config: &Config, env: &Env) -> Option<String> {
    let socket = paths::client_socket(env, paths::is_root()).ok()?;
    let client = Client::with_timeout(socket, CLIENT_TIMEOUT);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let status = runtime
        .block_on(async { tokio::time::timeout(CLIENT_TIMEOUT, client.status()).await })
        .ok()?
        .ok()?;
    status.node.map(|node| display_node(config, &node.id))
}

fn display_node(config: &Config, id: &str) -> String {
    scrub_text(id, &subscription_urls(config))
}

fn scrub_decision(decision: &mut Decision, urls: &[&str]) {
    decision.target = scrub_text(&decision.target, urls);
    decision.source = decision
        .source
        .as_deref()
        .map(|text| scrub_text(text, urls));
    decision.via = scrub_text(&decision.via, urls);
    decision.matcher = decision
        .matcher
        .as_deref()
        .map(|text| scrub_text(text, urls));
    decision.reason = scrub_text(&decision.reason, urls);
    decision.node = decision.node.as_deref().map(|text| scrub_text(text, urls));
    decision.provider.profile = decision
        .provider
        .profile
        .as_deref()
        .map(|text| scrub_text(text, urls));
    decision.provider.note = decision
        .provider
        .note
        .as_deref()
        .map(|text| scrub_text(text, urls));
}

fn layer_title(decision: &Decision) -> String {
    match decision.layer {
        "private" => "встроенные приватные сети".to_owned(),
        "custom" => decision.rule_index.map_or_else(
            || "свои правила".to_owned(),
            |index| format!("свои правила, routing.rule[{index}]"),
        ),
        "ru_direct" => "пресет «Россия напрямую»".to_owned(),
        "provider" => "правила провайдера".to_owned(),
        "exit" => "выходы".to_owned(),
        _ => "по умолчанию (балансировщик auto)".to_owned(),
    }
}

fn render_human(decision: &Decision) -> String {
    let mut lines = vec![format!(
        "Цель: {} ({})",
        sanitize(&decision.target),
        if decision.kind == "ip" {
            "IP-адрес"
        } else {
            "домен"
        }
    )];
    if let Some(source) = &decision.source {
        lines.push(format!("Источник: {source}"));
    }
    lines.push(format!("Действие: {}", action_ru_key(decision.action)));
    lines.push(format!("Слой: {}", layer_title(decision)));
    if let Some(matcher) = &decision.matcher {
        lines.push(format!("Совпадение: {}", sanitize(matcher)));
    }
    lines.push(format!("Причина: {}", decision.reason));
    if let Some(node) = &decision.node {
        lines.push(format!("Текущий узел: {node}"));
    }
    if !decision.provider.enabled {
        lines.push("Провайдер: маршрутизация выключена".to_owned());
    } else if let Some(note) = &decision.provider.note {
        lines.push(format!("Провайдер: {note}"));
    } else if let Some(profile) = &decision.provider.profile {
        lines.push(format!(
            "Провайдер: профиль «{profile}», правил {}, пропущено {}",
            decision.provider.rules, decision.provider.skipped
        ));
    }
    lines.push(
        "Порядок: приватные сети → свои правила → «Россия напрямую» → провайдер → выходы → по умолчанию (балансировщик auto)"
            .to_owned(),
    );
    lines.join("\n")
}

pub(crate) fn run(sub: &ArgMatches, env: &Env) -> Result<()> {
    let target = sub
        .get_one::<Target>("target")
        .context("не указана цель маршрута")?
        .clone();
    let source = sub.get_one::<IpAddr>("source").copied();
    let file = paths::config_file(
        cli::config_path(sub).map(PathBuf::as_path),
        env,
        std::path::Path::exists,
    );
    let root = paths::is_root();
    let config = Config::load(file.as_deref(), env, root)?;
    let provider = provider_layer(&config, env, root);
    let exits = resolve_exits(&config, env, root);
    let mut decision = decide(&config, &target, source, &provider, &exits.available);
    note_unavailable_exit(&config, &mut decision, source, &exits.unavailable);
    decision.node = current_node(&config, env);
    scrub_decision(&mut decision, &subscription_urls(&config));
    let output = if sub.get_flag("json") {
        serde_json::to_string_pretty(&decision).context("не удалось собрать JSON")?
    } else {
        render_human(&decision)
    };
    let _ = writeln!(io::stdout().lock(), "{output}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use raycat_config::Env;
    use raycat_subscription::RoutingProfile;

    use super::*;

    fn config_with(extra: &str) -> Config {
        let text = format!(
            "[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\n[mode]\ntype = \"proxy\"\nlisten = \"127.0.0.1:7890\"\n{extra}"
        );
        Config::from_toml_str(&text, &Env::new()).unwrap()
    }

    fn target(text: &str) -> Target {
        Target::parse(text).unwrap()
    }

    fn decide_default(config: &Config, target_text: &str) -> Decision {
        decide(
            config,
            &target(target_text),
            None,
            &ProviderLayer::disabled(),
            &[],
        )
    }

    fn decide_provider(config: &Config, profile: &RoutingProfile, target_text: &str) -> Decision {
        let layer = ProviderLayer::from_profile(profile);
        decide(config, &target(target_text), None, &layer, &[])
    }

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn targets_are_ips_or_validated_domains() {
        assert_eq!(
            target("203.0.113.7"),
            Target::Ip("203.0.113.7".parse().unwrap())
        );
        assert_eq!(
            target("2001:DB8::1"),
            Target::Ip("2001:db8::1".parse().unwrap())
        );
        assert_eq!(
            target(" EXAMPLE.Ru "),
            Target::Domain("example.ru".to_owned())
        );
        assert_eq!(target("xn--p1ai"), Target::Domain("xn--p1ai".to_owned()));

        for bad in [
            "https://panel.example.com/sub/SECRETTOKEN9999",
            "panel.example.com/sub/SECRETTOKEN9999",
            "token/SECRET part",
        ] {
            let error = Target::parse(bad).unwrap_err();
            assert!(!error.contains("SECRETTOKEN"), "{bad:?}: {error}");
            assert!(!error.contains("SECRET"), "{bad:?}: {error}");
        }
        for (bad, needle) in [
            ("", "укажите"),
            ("not a domain", "некорректная цель"),
            ("example.ru/path", "некорректная цель"),
            ("http://example.ru", "некорректная цель"),
            ("*.example.ru", "некорректная цель"),
            ("example..ru", "некорректная цель"),
            ("пример.рф", "punycode"),
            ("999.1.1.1", "некорректный IP"),
            ("-bad.example", "некорректная цель"),
            ("example.ru.", "некорректная цель"),
            ("\u{1b}[31mexample.ru", "некорректная цель"),
        ] {
            let error = Target::parse(bad).unwrap_err();
            assert!(error.contains(needle), "{bad:?}: {error}");
        }
    }

    #[test]
    fn source_must_be_an_ip() {
        assert_eq!(
            parse_source(" 192.168.0.10 ").unwrap(),
            "192.168.0.10".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            parse_source("2001:db8::1").unwrap(),
            "2001:db8::1".parse::<IpAddr>().unwrap()
        );
        let error = parse_source("example.ru").unwrap_err();
        assert!(error.contains("некорректный IP-адрес источника"), "{error}");
        let error = parse_source("https://panel.example.com/sub/SECRETTOKEN9999").unwrap_err();
        assert!(!error.contains("SECRETTOKEN"), "{error}");
    }

    #[test]
    fn private_networks_are_always_direct_and_come_before_custom_rules() {
        let config = config_with("[[routing.rule]]\nips = [\"10.0.0.0/8\"]\naction = \"block\"\n");
        for (ip, matcher) in [
            ("10.1.2.3", "10.0.0.0/8"),
            ("172.16.5.5", "172.16.0.0/12"),
            ("172.31.255.255", "172.16.0.0/12"),
            ("192.168.1.10", "192.168.0.0/16"),
            ("169.254.1.1", "169.254.0.0/16"),
            ("127.0.0.1", "127.0.0.0/8"),
            ("fd00::1", "fc00::/7"),
            ("fe80::1", "fe80::/10"),
        ] {
            let decision = decide_default(&config, ip);
            assert_eq!(decision.action, "direct", "{ip}");
            assert_eq!(decision.layer, "private", "{ip}");
            assert_eq!(decision.matcher.as_deref(), Some(matcher), "{ip}");
            assert_eq!(decision.rule_index, None, "{ip}");
        }
        // 172.32.0.1 уже вне 172.16/12; IPv6 ::1 в списке xray отсутствует.
        assert_eq!(decide_default(&config, "172.32.0.1").layer, "default");
        assert_eq!(decide_default(&config, "203.0.113.7").layer, "default");
        assert_eq!(decide_default(&config, "::1").layer, "default");
        // Для домена приватные сети не применяются.
        assert_eq!(decide_default(&config, "10.0.0.1.example").layer, "default");
    }

    #[test]
    fn domain_rules_honor_the_label_boundary() {
        assert!(domain_matches("example.ru", false, "example.ru"));
        assert!(!domain_matches("example.ru", false, "www.example.ru"));
        assert!(!domain_matches("example.ru", false, "notexample.ru"));
        assert!(domain_matches("example.ru", true, "example.ru"));
        assert!(domain_matches("example.ru", true, "www.example.ru"));
        assert!(domain_matches("example.ru", true, "a.b.example.ru"));
        assert!(!domain_matches("example.ru", true, "notexample.ru"));
        assert!(!domain_matches("example.ru", true, "example.ru.evil"));
        assert!(!domain_matches("ru", true, "notru"));
        assert!(domain_matches("ru", true, "example.ru"));

        let config = config_with(
            "[[routing.rule]]\ndomains = [\"example.ru\"]\naction = \"direct\"\n[[routing.rule]]\ndomains = [\"*.example.org\"]\naction = \"block\"\n",
        );
        let exact = decide_default(&config, "EXAMPLE.RU");
        assert_eq!(exact.action, "direct");
        assert_eq!(exact.layer, "custom");
        assert_eq!(exact.rule_index, Some(0));
        assert_eq!(exact.matcher.as_deref(), Some("example.ru"));
        assert_eq!(exact.via, "direct");
        assert_eq!(decide_default(&config, "www.example.ru").layer, "default");
        assert_eq!(decide_default(&config, "notexample.ru").layer, "default");

        let wildcard = decide_default(&config, "a.example.org");
        assert_eq!(wildcard.action, "block");
        assert_eq!(wildcard.rule_index, Some(1));
        assert_eq!(wildcard.matcher.as_deref(), Some("*.example.org"));
        assert_eq!(decide_default(&config, "example.org").action, "block");
        assert_eq!(decide_default(&config, "notexample.org").layer, "default");
        assert_eq!(decide_default(&config, "example.org.evil").layer, "default");
    }

    #[test]
    fn ip_rules_match_ipv4_and_ipv6_cidrs_and_single_addresses() {
        let config = config_with(
            "[[routing.rule]]\nips = [\"203.0.113.0/24\", \"198.51.100.7\", \"2001:db8::/32\"]\naction = \"proxy\"\n",
        );
        let v4 = decide_default(&config, "203.0.113.42");
        assert_eq!((v4.action, v4.via.as_str()), ("proxy", "vpn"));
        assert_eq!(v4.layer, "custom");
        assert_eq!(v4.matcher.as_deref(), Some("203.0.113.0/24"));
        assert_eq!(decide_default(&config, "203.0.114.1").layer, "default");
        let host = decide_default(&config, "198.51.100.7");
        assert_eq!(host.action, "proxy");
        assert_eq!(host.matcher.as_deref(), Some("198.51.100.7"));
        assert_eq!(decide_default(&config, "198.51.100.8").layer, "default");
        let v6 = decide_default(&config, "2001:db8:1::5");
        assert_eq!(v6.action, "proxy");
        assert_eq!(v6.matcher.as_deref(), Some("2001:db8::/32"));
        assert_eq!(decide_default(&config, "2001:db9::1").layer, "default");
    }

    #[test]
    fn the_first_matching_custom_rule_wins_and_beats_ru_direct() {
        let config = config_with(
            "[routing]\nru_direct = true\n[[routing.rule]]\ndomains = [\"*.ru\"]\naction = \"block\"\n[[routing.rule]]\ndomains = [\"bank.ru\"]\naction = \"direct\"\n",
        );
        let blocked = decide_default(&config, "bank.ru");
        assert_eq!(blocked.action, "block");
        assert_eq!(blocked.layer, "custom");
        assert_eq!(blocked.rule_index, Some(0));
        assert_eq!(blocked.matcher.as_deref(), Some("*.ru"));
        assert_eq!(decide_default(&config, "other.ru").rule_index, Some(0));
    }

    #[test]
    fn ru_direct_applies_after_custom_rules_and_uses_zones_and_ipv4_prefixes() {
        let config = config_with("[routing]\nru_direct = true\n");
        let zone = decide_default(&config, "www.example.ru");
        assert_eq!(zone.action, "direct");
        assert_eq!(zone.layer, "ru_direct");
        assert_eq!(zone.matcher.as_deref(), Some("*.ru"));
        assert!(zone.reason.contains("Россия напрямую"), "{}", zone.reason);
        assert_eq!(decide_default(&config, "notru").layer, "default");
        assert_eq!(decide_default(&config, "8.8.8.8").layer, "default");

        let (net, prefix) = raycat_routing::ru_ipv4().next().unwrap();
        let ru = decide_default(&config, &net.to_string());
        assert_eq!(ru.action, "direct");
        assert_eq!(ru.layer, "ru_direct");
        assert!(
            ru.matcher
                .as_deref()
                .is_some_and(|matcher| matcher.contains('/')),
            "{:?} ({net}/{prefix})",
            ru.matcher
        );
    }

    #[test]
    fn provider_rules_follow_block_direct_proxy_order_and_match_like_xray() {
        let config = config_with("[routing]\nprovider = true\n");
        let profile = RoutingProfile {
            name: "Тест".to_owned(),
            block_sites: list(&["ads.example", "full:exact.example", "keyword:tracker"]),
            direct_sites: list(&["geosite:ru", "*.shop.example"]),
            direct_ip: list(&["geoip:ru", "198.51.100.0/24", "bad host!"]),
            proxy_sites: list(&["proxy.example"]),
            proxy_ip: list(&["203.0.113.7"]),
            ..RoutingProfile::default()
        };

        let block = decide_provider(&config, &profile, "ads.example");
        assert_eq!((block.action, block.layer), ("block", "provider"));
        assert_eq!(block.matcher.as_deref(), Some("*.ads.example"));
        assert_eq!(
            decide_provider(&config, &profile, "ads.example.evil").layer,
            "default"
        );
        assert_eq!(
            decide_provider(&config, &profile, "notads.example").layer,
            "default"
        );
        assert_eq!(
            decide_provider(&config, &profile, "exact.example").action,
            "block"
        );
        assert_eq!(
            decide_provider(&config, &profile, "www.exact.example").layer,
            "default"
        );
        assert_eq!(
            decide_provider(&config, &profile, "my-tracker-cdn.example").action,
            "block"
        );

        // geosite:ru идёт в списке напрямую и покрывает зоны RU по границе метки.
        let ru = decide_provider(&config, &profile, "bank.ru");
        assert_eq!((ru.action, ru.layer), ("direct", "provider"));
        assert_eq!(ru.matcher.as_deref(), Some("*.ru"));
        assert_eq!(
            decide_provider(&config, &profile, "notru.example").layer,
            "default"
        );
        let shop = decide_provider(&config, &profile, "a.shop.example");
        assert_eq!((shop.action, shop.layer), ("direct", "provider"));

        let ip_ru = raycat_routing::ru_ipv4().next().unwrap();
        let ru_ip = decide_provider(&config, &profile, &ip_ru.0.to_string());
        assert_eq!(ru_ip.action, "direct");
        assert_eq!(ru_ip.layer, "provider");
        let direct_ip = decide_provider(&config, &profile, "198.51.100.9");
        assert_eq!((direct_ip.action, direct_ip.layer), ("direct", "provider"));
        let proxy = decide_provider(&config, &profile, "api.proxy.example");
        assert_eq!((proxy.action, proxy.layer), ("proxy", "provider"));
        let proxy_ip = decide_provider(&config, &profile, "203.0.113.7");
        assert_eq!((proxy_ip.action, proxy_ip.layer), ("proxy", "provider"));
        assert_eq!(proxy_ip.matcher.as_deref(), Some("203.0.113.7"));

        // Неподдерживаемая запись пропущена, но профиль доступен и остальные правила работают.
        let status = decide_provider(&config, &profile, "no.example").provider;
        assert!(status.enabled && status.available);
        assert_eq!(status.profile.as_deref(), Some("Тест"));
        assert_eq!(status.skipped, 1);
        assert!(
            status
                .note
                .as_deref()
                .is_some_and(|note| note.contains("пропущено 1")),
            "{:?}",
            status.note
        );
    }

    #[test]
    fn a_global_proxy_provider_profile_adds_no_rules() {
        let config = config_with("[routing]\nprovider = true\n");
        let profile = RoutingProfile {
            name: "Глобальный".to_owned(),
            global_proxy: true,
            block_sites: list(&["example.com"]),
            ..RoutingProfile::default()
        };
        let decision = decide_provider(&config, &profile, "example.com");
        assert_eq!(decision.action, "proxy");
        assert_eq!(decision.layer, "default");
        assert!(decision.provider.available);
        assert!(
            decision
                .provider
                .note
                .as_deref()
                .is_some_and(|note| note.contains("глобальный прокси")),
            "{:?}",
            decision.provider.note
        );
    }

    #[test]
    fn provider_order_is_after_ru_direct_and_custom_rules() {
        let config = config_with(
            "[routing]\nprovider = true\nru_direct = true\n[[routing.rule]]\ndomains = [\"bank.ru\"]\naction = \"proxy\"\n",
        );
        let profile = RoutingProfile {
            name: "Тест".to_owned(),
            direct_sites: list(&["other.ru"]),
            block_sites: list(&["*.ru"]),
            ..RoutingProfile::default()
        };
        assert_eq!(
            decide_provider(&config, &profile, "bank.ru").rule_index,
            Some(0)
        );
        assert_eq!(
            decide_provider(&config, &profile, "other.ru").layer,
            "ru_direct"
        );
        // Домен RU, не попавший в свой/ru_direct, доходит до правил провайдера;
        // но ru_direct покрывает все зоны, поэтому проверяем не-RU домен провайдера.
        let profile_any = RoutingProfile {
            name: "Тест".to_owned(),
            direct_sites: list(&["example.net"]),
            ..RoutingProfile::default()
        };
        assert_eq!(
            decide_provider(&config, &profile_any, "example.net").layer,
            "provider"
        );
    }

    #[test]
    fn provider_rules_are_unavailable_without_a_cached_profile() {
        let config = config_with("[routing]\nprovider = true\n");
        let temp = crate::testing::TempDir::new("route-provider-cache");
        let env: Env = [
            (
                "RAYCAT_STATE_DIR".to_owned(),
                temp.path().display().to_string(),
            ),
            (
                "RAYCAT_SOCKET".to_owned(),
                temp.path().join("missing.sock").display().to_string(),
            ),
        ]
        .into_iter()
        .collect();
        let layer = provider_layer(&config, &env, false);
        let status = layer.status();
        assert!(status.enabled);
        assert!(!status.available);
        assert!(status.profile.is_none());
        assert!(
            status
                .note
                .as_deref()
                .is_some_and(|note| note.contains("недоступны")),
            "{:?}",
            status.note
        );
        let decision = decide(&config, &target("example.org"), None, &layer, &[]);
        assert_eq!(decision.layer, "default");
        assert!(!decision.provider.available);
        // Каталог состояния не создаётся чтением кэша.
        assert!(!temp.path().join("state").exists());
        assert!(std::fs::read_dir(temp.path()).unwrap().next().is_none());

        let disabled = provider_layer(&config_with("[routing]\nprovider = false\n"), &env, false);
        let status = disabled.status();
        assert!(!status.enabled && !status.available);
        assert!(
            status
                .note
                .as_deref()
                .is_some_and(|note| note.contains("выключена"))
        );
    }

    #[test]
    fn exits_are_matched_by_source_after_provider_rules() {
        let config = config_with("[routing]\nprovider = true\n");
        let exit = ExitRoute {
            name: Some("Дом".to_owned()),
            sources: vec!["192.168.0.0/24".parse().unwrap()],
        };
        let exits = [exit];
        let source: IpAddr = "192.168.0.10".parse().unwrap();
        let decision = decide(
            &config,
            &target("example.org"),
            Some(source),
            &ProviderLayer::disabled(),
            &exits,
        );
        assert_eq!(decision.layer, "exit");
        assert_eq!(decision.action, "proxy");
        assert_eq!(decision.via, "exit:Дом");
        assert_eq!(decision.source.as_deref(), Some("192.168.0.10"));
        assert_eq!(decision.matcher.as_deref(), Some("192.168.0.0/24"));
        assert!(
            decision.reason.contains("выход «Дом»"),
            "{}",
            decision.reason
        );

        // Другой источник не попадает в сеть выхода.
        let other: IpAddr = "192.168.1.10".parse().unwrap();
        let fallback = decide(
            &config,
            &target("example.org"),
            Some(other),
            &ProviderLayer::disabled(),
            &exits,
        );
        assert_eq!(fallback.layer, "default");

        // Без источника выход не выбрать.
        let none = decide(
            &config,
            &target("example.org"),
            None,
            &ProviderLayer::disabled(),
            &exits,
        );
        assert_eq!(none.layer, "default");

        // Своё правило имеет приоритет над выходами.
        let blocked_config =
            config_with("[[routing.rule]]\ndomains = [\"example.org\"]\naction = \"block\"\n");
        let blocked = decide(
            &blocked_config,
            &target("example.org"),
            Some(source),
            &ProviderLayer::disabled(),
            &exits,
        );
        assert_eq!(blocked.layer, "custom");
        assert_eq!(blocked.action, "block");
    }

    #[test]
    fn exits_from_config_match_sources_only_in_gateway_mode() {
        let exits = "[[exit]]\nname = \"Дом\"\nlisten = \"127.0.0.1:7891\"\nsources = [\"192.168.1.50/32\"]\nsubscription = \"main\"\n";
        let proxy = config_with(exits);
        assert_eq!(exit_routes(&proxy), Vec::new());
        let gateway = Config::from_toml_str(
            &format!(
                "[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\n[mode]\ntype = \"gateway\"\n{exits}"
            ),
            &Env::new(),
        )
        .unwrap();
        let routes = exit_routes(&gateway);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].name.as_deref(), Some("Дом"));
        let source: IpAddr = "192.168.1.50".parse().unwrap();
        let decision = decide(
            &gateway,
            &target("example.org"),
            Some(source),
            &ProviderLayer::disabled(),
            &routes,
        );
        assert_eq!(decision.layer, "exit");
        assert_eq!(decision.via, "exit:Дом");
        let other: IpAddr = "192.168.1.51".parse().unwrap();
        let fallback = decide(
            &gateway,
            &target("example.org"),
            Some(other),
            &ProviderLayer::disabled(),
            &routes,
        );
        assert_eq!(fallback.layer, "default");
    }

    #[test]
    fn order_and_rendering_are_stable() {
        let config = config_with("");
        let decision = decide(
            &config,
            &target("example.org"),
            Some("192.168.0.10".parse().unwrap()),
            &ProviderLayer::disabled(),
            &[],
        );
        assert_eq!(
            decision.order,
            [
                "private",
                "custom",
                "ru_direct",
                "provider",
                "exit",
                "default"
            ]
        );
        assert_eq!(decision.kind, "domain");
        assert_eq!(decision.action, "proxy");
        assert_eq!(decision.via, "vpn");
        assert_eq!(decision.layer, "default");
        assert_eq!(decision.source.as_deref(), Some("192.168.0.10"));
        let text = render_human(&decision);
        for needle in [
            "Цель: example.org (домен)",
            "Источник: 192.168.0.10",
            "Действие: через VPN",
            "Слой: по умолчанию (балансировщик auto)",
            "балансировщик auto",
            "Порядок: приватные сети → свои правила",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        let json = serde_json::to_value(&decision).unwrap();
        assert_eq!(json["target"], "example.org");
        assert_eq!(json["kind"], "domain");
        assert_eq!(json["source"], "192.168.0.10");
        assert_eq!(json["action"], "proxy");
        assert_eq!(json["via"], "vpn");
        assert_eq!(json["layer"], "default");
        assert!(json.get("rule_index").is_none());
        assert!(json.get("matcher").is_none());
        assert_eq!(json["provider"]["enabled"], false);
    }

    #[test]
    fn node_ids_and_links_are_scrubbed_from_route_output() {
        let config = config_with("");
        let node = display_node(
            &config,
            "main/https://panel.example.com/sub/secretToken1234?token=topsecret",
        );
        assert!(!node.contains("secretToken1234"), "{node}");
        assert!(!node.contains("topsecret"), "{node}");
        let node = display_node(&config, "main/HTTPS://a.example.com/sub/token1234\nLEAK");
        assert!(!node.contains("token1234"), "{node}");
        assert!(!node.contains("LEAK"), "{node}");
    }

    #[test]
    fn provider_and_decision_fields_hide_subscription_secrets() {
        let config = config_with("[routing]\nprovider = true\n");
        let secret = config.subscriptions[0].url.expose().to_owned();
        let profile = RoutingProfile {
            name: format!("провайдер {secret}\nLEAK и token1234"),
            direct_sites: list(&["example.org"]),
            ..RoutingProfile::default()
        };
        let layer = ProviderLayer::from_profile_with(&profile, &subscription_urls(&config));
        let decision = decide(&config, &target("example.org"), None, &layer, &[]);
        assert_eq!(decision.layer, "provider");
        let human = render_human(&decision);
        let json = serde_json::to_string_pretty(&decision).unwrap();
        for text in [&human, &json] {
            assert!(!text.contains("token1234"), "{text}");
            assert!(!text.contains("LEAK"), "{text}");
            assert!(!text.contains(&secret), "{text}");
        }
        let status = layer.status();
        let profile_text = status.profile.unwrap_or_default();
        assert!(!profile_text.contains("token1234"), "{profile_text}");
        assert!(!profile_text.contains("LEAK"), "{profile_text}");
    }

    fn write_cached_subscription(config: &Config, state_dir: &std::path::Path) {
        write_cached_subscription_body(
            config,
            state_dir,
            b"ss://aes-128-gcm:secret@203.0.113.5:8388#One\n",
        );
    }

    fn write_cached_subscription_body(config: &Config, state_dir: &std::path::Path, body: &[u8]) {
        let store = crate::store::Store::open(state_dir.to_path_buf()).unwrap();
        let subscription = &config.subscriptions[0];
        let source = format!(
            "{:016x}",
            crate::util::fnv1a(
                format!(
                    "{}\0{}\0{}",
                    subscription.url.expose(),
                    subscription.app.as_str(),
                    subscription.platform.as_str()
                )
                .as_bytes()
            )
        );
        let state = crate::store::SubState {
            source,
            status: 200,
            headers: Vec::new(),
            fetched_at: 1_000,
            ..crate::store::SubState::default()
        };
        store.save_body(&subscription.name, body).unwrap();
        store.save_state(&subscription.name, &state).unwrap();
    }

    #[test]
    fn exit_without_compiled_nodes_is_skipped_and_reported() {
        let config = Config::from_toml_str(
            "[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\n[mode]\ntype = \"gateway\"\nkill_switch = false\n[[exit]]\nname = \"ok\"\nlisten = \"127.0.0.1:7891\"\nsources = [\"192.168.1.50/32\"]\nsubscription = \"main\"\n[[exit]]\nname = \"gone\"\nlisten = \"127.0.0.1:7892\"\nsources = [\"192.168.2.50/32\"]\nnode = \"main/Nope\"\n",
            &Env::new(),
        )
        .unwrap();
        let temp = crate::testing::TempDir::new("route-exits");
        write_cached_subscription(&config, temp.path());
        let env: Env = [(
            "RAYCAT_STATE_DIR".to_owned(),
            temp.path().display().to_string(),
        )]
        .into_iter()
        .collect();
        let exits = resolve_exits(&config, &env, false);
        assert_eq!(exits.available.len(), 1);
        assert_eq!(exits.available[0].name.as_deref(), Some("ok"));
        assert_eq!(exits.unavailable.len(), 1);
        assert_eq!(exits.unavailable[0].name.as_deref(), Some("gone"));

        let ok_source: IpAddr = "192.168.1.50".parse().unwrap();
        let ok = decide(
            &config,
            &target("example.org"),
            Some(ok_source),
            &ProviderLayer::disabled(),
            &exits.available,
        );
        assert_eq!(ok.layer, "exit");
        assert_eq!(ok.via, "exit:ok");

        let gone_source: IpAddr = "192.168.2.50".parse().unwrap();
        let mut gone = decide(
            &config,
            &target("example.org"),
            Some(gone_source),
            &ProviderLayer::disabled(),
            &exits.available,
        );
        assert_eq!(gone.layer, "default");
        note_unavailable_exit(&config, &mut gone, Some(gone_source), &exits.unavailable);
        assert!(gone.reason.contains("gone"), "{}", gone.reason);
        assert!(gone.reason.contains("не действует"), "{}", gone.reason);
    }

    #[test]
    fn exit_resolution_matches_scrubbed_node_names_and_deny_masks() {
        let config = Config::from_toml_str(
            "[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\n[mode]\ntype = \"gateway\"\nkill_switch = false\n[[exit]]\nname = \"secret\"\nlisten = \"127.0.0.1:7891\"\nsources = [\"192.168.1.50/32\"]\nnode = \"main/Node-…1234\"\n",
            &Env::new(),
        )
        .unwrap();
        let temp = crate::testing::TempDir::new("route-exits-scrubbed");
        write_cached_subscription_body(
            &config,
            temp.path(),
            b"ss://aes-128-gcm:secret@203.0.113.5:8388#Node-token1234\n",
        );
        let env: Env = [(
            "RAYCAT_STATE_DIR".to_owned(),
            temp.path().display().to_string(),
        )]
        .into_iter()
        .collect();
        let exits = resolve_exits(&config, &env, false);
        assert_eq!(exits.available.len(), 1);
        assert_eq!(exits.available[0].name.as_deref(), Some("secret"));

        let denied = Config::from_toml_str(
            "[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\ndeny = [\"Node-…1234\"]\n[mode]\ntype = \"gateway\"\nkill_switch = false\n[[exit]]\nname = \"secret\"\nlisten = \"127.0.0.1:7891\"\nsources = [\"192.168.1.50/32\"]\nnode = \"main/Node-…1234\"\n",
            &Env::new(),
        )
        .unwrap();
        let denied_temp = crate::testing::TempDir::new("route-exits-denied");
        write_cached_subscription_body(
            &denied,
            denied_temp.path(),
            b"ss://aes-128-gcm:secret@203.0.113.5:8388#Node-token1234\n",
        );
        let denied_env: Env = [(
            "RAYCAT_STATE_DIR".to_owned(),
            denied_temp.path().display().to_string(),
        )]
        .into_iter()
        .collect();
        let denied_exits = resolve_exits(&denied, &denied_env, false);
        assert_eq!(denied_exits.available.len(), 0);
        assert_eq!(denied_exits.unavailable.len(), 1);
    }

    #[test]
    fn human_layer_titles_cover_every_layer() {
        for (layer, title) in [
            ("private", "встроенные приватные сети"),
            ("custom", "свои правила"),
            ("ru_direct", "пресет «Россия напрямую»"),
            ("provider", "правила провайдера"),
            ("exit", "выходы"),
            ("default", "по умолчанию"),
        ] {
            let config = config_with("");
            let mut decision = decide(
                &config,
                &target("example.org"),
                None,
                &ProviderLayer::disabled(),
                &[],
            );
            decision.layer = layer;
            assert!(layer_title(&decision).contains(title), "{layer}");
        }
        let config =
            config_with("[[routing.rule]]\ndomains = [\"example.org\"]\naction = \"direct\"\n");
        let decision = decide(
            &config,
            &target("example.org"),
            None,
            &ProviderLayer::disabled(),
            &[],
        );
        assert!(layer_title(&decision).contains("routing.rule[0]"));
        let text = render_human(&decision);
        for needle in [
            "Действие: напрямую",
            "Слой: свои правила, routing.rule[0]",
            "Совпадение: example.org",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
    }
}
