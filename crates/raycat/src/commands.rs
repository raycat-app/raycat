//! Команды для человека: `check`, `config`, `fetch`, `identity`.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use clap::ArgMatches;
use raycat_config::{Config, Env, Routing, Subscription};
use raycat_http::{Response, Url};
use raycat_netfilter::{NetfilterLock, Rules};
use raycat_subscription::{ProviderInfo, RoutingProfile, analyze};
use raycat_xray::Node;
use serde_json::Value;

use crate::cli;
use crate::daemon::free_port;
use crate::paths;
use crate::plan;
use crate::speedtest;
use crate::store::Store;
use crate::tuning;
use crate::updater::{self, Source};
use crate::util::{
    config_urls, format_bytes, format_date, format_duration, local_zone, moment, now_unix, scrub,
};
use crate::xray;

const MAX_LISTED_NODES: usize = 50;
const CHECK_CONFIG: &str = "xray-check.json";

/// Строка в stdout; закрытый канал (`| head`) не повод падать.
macro_rules! say {
    ($($arg:tt)*) => {{
        let _ = writeln!(io::stdout().lock(), $($arg)*);
    }};
}

/// `raycat check`: настройки, кэш подписок, конфиг xray и `xray run -test`.
pub(crate) fn check(config: &Config, store: &Store, api_socket: &Path) -> Result<()> {
    let rules = plan::gateway_rules(config)?;
    let machine_id = store.machine_id()?;
    let urls = config_urls(config);
    for warning in &config.warnings {
        say!("Предупреждение: {}", scrub(warning, &urls));
    }
    say!(
        "Настройки в порядке: подписок {}, {}",
        config.subscriptions.len(),
        plan::describe_mode(config)
    );
    if let Some(lan) = rules.as_ref().and_then(|rules| rules.lan.as_ref()) {
        say!("{}", plan::describe_lan(lan));
    }
    let mut cached: Vec<Vec<Node>> = Vec::new();
    let mut answers: Vec<Option<raycat_subscription::Routing>> = Vec::new();
    for subscription in &config.subscriptions {
        let source = Source::new(config, subscription, &machine_id)?;
        let name = &subscription.name;
        if let Some(found) = source.cached(store) {
            say!(
                "Подписка «{name}»: кэш от {}, узлов: {}",
                moment(found.fetched_at),
                found.nodes.len()
            );
            let rejected = found
                .nodes
                .iter()
                .filter(|node| !subscription.allows(&node.name))
                .count();
            say!(
                "  масками allow/deny отсечено: {rejected} из {}",
                found.nodes.len()
            );
            cached.push(found.nodes);
            answers.push(found.info.routing);
        } else {
            say!("Подписка «{name}»: кэша нет");
            cached.push(Vec::new());
            answers.push(None);
        }
    }
    let profile = plan::provider_profile(config, answers.iter().map(Option::as_ref));
    let provider_text = provider_summary_text(config, profile);
    say!(
        "{}",
        routing_line(
            &config.routing,
            raycat_routing::ru_zones().len(),
            raycat_routing::ru_ipv4().count(),
            raycat_routing::data_date(),
            provider_text.as_deref(),
        )
    );
    if cached.iter().all(Vec::is_empty) {
        bail!(
            "кэша подписок ещё нет: подписки получает запущенный raycat. Запустите службу: sudo systemctl start raycat (в Docker: docker compose up -d raycat) или raycat daemon"
        );
    }
    let inputs: Vec<(
        &Subscription,
        &[Node],
        Option<&raycat_subscription::Routing>,
    )> = config
        .subscriptions
        .iter()
        .zip(&cached)
        .zip(&answers)
        .map(|((subscription, nodes), routing)| (subscription, nodes.as_slice(), routing.as_ref()))
        .collect();
    let congestion = tuning::congestion(&config.xray.tcp_congestion);
    let reserved = plan::reserved_ports(config);
    let plan = plan::compile_config(
        config,
        &inputs,
        api_socket,
        speedtest::new_inbound(free_port(&reserved)?)?,
        congestion.algorithm(),
    )?;
    say!(
        "Конфиг xray собран: узлов {}, пропущено (xray не поддерживает): {}",
        plan.nodes,
        plan.skipped
    );
    if let Some(line) = congestion.describe() {
        say!("{line}");
    }
    store.write_file(CHECK_CONFIG, &plan.json)?;
    let path = store.path(CHECK_CONFIG);
    let tested = xray::test_config(&config.xray.path, &path);
    let _ = fs::remove_file(&path);
    tested?;
    say!("xray run -test: конфиг принят");
    Ok(())
}

/// Строка профиля провайдера для `check`: секреты ссылок подписок вычищаются до вывода.
fn provider_summary_text(config: &Config, profile: Option<&RoutingProfile>) -> Option<String> {
    if !config.routing.provider {
        return None;
    }
    let Some(profile) = profile else {
        return Some("провайдер: профиля нет".to_owned());
    };
    let urls: Vec<&str> = config
        .subscriptions
        .iter()
        .map(|subscription| subscription.url.expose())
        .collect();
    let (provider, _) = plan::translate_with_urls(profile, &urls);
    Some(plan::provider_summary(&provider))
}

/// Итог маршрутизации: пресет «Россия напрямую», свои правила и профиль провайдера.
fn routing_line(
    routing: &Routing,
    zones: usize,
    subnets: usize,
    date: Option<&str>,
    provider: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if routing.ru_direct {
        let stamp = date.map_or_else(String::new, |date| format!(", данные от {}", ru_date(date)));
        parts.push(format!(
            "Россия напрямую (зон {zones}, подсетей {subnets}{stamp})"
        ));
    }
    if !routing.rules.is_empty() {
        parts.push(format!("своих правил {}", routing.rules.len()));
    }
    if let Some(provider) = provider {
        parts.push(provider.to_owned());
    }
    if parts.is_empty() {
        "Маршрутизация: всё через VPN".to_owned()
    } else {
        format!("Маршрутизация: {}", parts.join("; "))
    }
}

/// `2026-10-07` → `07.10.2026`.
fn ru_date(iso: &str) -> String {
    match iso.split('-').collect::<Vec<_>>().as_slice() {
        [year, month, day] => format!("{day}.{month}.{year}"),
        _ => iso.to_owned(),
    }
}

/// `raycat fetch`: разовый запрос без применения и без записи в кэш.
pub(crate) fn fetch(config: &Config, store: &Store, name: &str) -> Result<()> {
    let subscription = config
        .subscriptions
        .iter()
        .find(|subscription| subscription.name == name)
        .with_context(|| unknown_subscription(config, name))?;
    let source = Source::new(config, subscription, &store.machine_id()?)?;
    let start = Url::parse(subscription.url.expose()).context("некорректная ссылка подписки")?;
    let hwid = source.emulation().device_info().hwid;
    let urls = config_urls(config);
    say!("Подписка «{name}»: {}", subscription.masked_url());
    let deadline = Instant::now() + updater::REFRESH_BUDGET;
    let mut send = |url: &Url, provider: bool| -> Result<Response> {
        let headers = source.headers(url);
        say!("Запрос GET {}", scrub(&url.to_string(), &urls));
        for (key, value) in shown_headers(&headers, &hwid) {
            say!("  {}: {}", scrub(&key, &urls), scrub(&value, &urls));
        }
        say!("  (идентификаторы устройства скрыты; полностью — raycat identity)");
        source.send_hop_with(url, &headers, provider, deadline)
    };
    let start = updater::Candidate::configured(start);
    let (response, served) = updater::follow(&start, &mut send, deadline)?;
    say!(
        "Ответ: HTTP {} от {}",
        response.status,
        scrub(&served.to_string(), &urls)
    );

    let analysis = analyze(response.status, &response.headers, &response.body);
    print_provider(&analysis.info, &urls);
    print_nodes(&analysis.nodes, &urls);
    if !analysis.warnings.is_empty() {
        say!("Предупреждения ({}):", analysis.warnings.len());
        for warning in &analysis.warnings {
            say!("  - {}", scrub(warning, &urls));
        }
    }
    if let Some(problem) = &analysis.problem {
        say!("Проблема: {}", scrub(problem.message(), &urls));
        return Err(anyhow!("ответ подписки нельзя применить"));
    }
    say!("Проблем нет: ответ можно применять");
    Ok(())
}

/// Заголовки для вывода: `X-HWID`, значения с HWID и имя хоста в модели скрыты.
fn shown_headers(headers: &[(String, String)], hwid: &str) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            let shown = if name.eq_ignore_ascii_case("x-hwid") || has_hwid(value, hwid) {
                hide_value(value)
            } else if name.eq_ignore_ascii_case("x-device-model") {
                hide_model(value)
            } else {
                value.clone()
            };
            (name.clone(), shown)
        })
        .collect()
}

fn has_hwid(value: &str, hwid: &str) -> bool {
    !hwid.is_empty()
        && value
            .to_ascii_lowercase()
            .contains(&hwid.to_ascii_lowercase())
}

/// Модель Windows — имя хоста и процессор через `_`: скрывается только имя хоста.
fn hide_model(model: &str) -> String {
    for cpu in ["_x86_64", "_arm64"] {
        if let Some(host) = model.strip_suffix(cpu) {
            return format!("{}{cpu}", hide_value(host));
        }
    }
    model.to_owned()
}

/// Первые и последние четыре символа; короткое значение (до 10 символов) скрыто целиком.
fn hide_value(value: &str) -> String {
    let len = value.chars().count();
    if len <= 10 {
        return "…".to_owned();
    }
    let head: String = value.chars().take(4).collect();
    let tail: String = value.chars().skip(len - 4).collect();
    format!("{head}…{tail}")
}

fn unknown_subscription(config: &Config, name: &str) -> String {
    let names: Vec<&str> = config
        .subscriptions
        .iter()
        .map(|subscription| subscription.name.as_str())
        .collect();
    format!(
        "подписки «{name}» нет в настройках; есть: {}",
        names.join(", ")
    )
}

fn print_provider(info: &ProviderInfo, urls: &[&str]) {
    for line in provider_lines(info, urls) {
        say!("{line}");
    }
}

/// Строки профиля провайдера: все тексты и ссылки проходят общую очистку.
fn provider_lines(info: &ProviderInfo, urls: &[&str]) -> Vec<String> {
    let hide = |text: &str| scrub(text, urls);
    let mut lines = vec!["Провайдер:".to_owned()];
    if let Some(title) = &info.title {
        lines.push(format!("  название: {}", hide(title)));
    }
    if let Some(usage) = &info.usage {
        let total = if usage.total == 0 {
            "без лимита".to_owned()
        } else {
            format_bytes(usage.total)
        };
        lines.push(format!(
            "  трафик: использовано {} из {total}",
            format_bytes(usage.used())
        ));
        if usage.expire != 0 {
            lines.push(format!(
                "  срок подписки: до {}",
                format_date(usage.expire, local_zone())
            ));
        }
    }
    if let Some(interval) = info.update_interval {
        lines.push(format!(
            "  интервал обновления: {}",
            format_duration(interval)
        ));
    }
    if let Some(announce) = &info.announce {
        lines.push(format!("  объявление: {}", hide(announce)));
    }
    if let Some(url) = &info.support_url {
        lines.push(format!("  поддержка: {}", hide(url)));
    }
    if let Some(url) = &info.web_page_url {
        lines.push(format!("  страница: {}", hide(url)));
    }
    if let Some(url) = &info.fallback_url {
        lines.push(format!("  запасной адрес: {}", hide(url)));
    }
    if let Some(domain) = &info.new_domain {
        lines.push(format!("  провайдер переехал на домен: {}", hide(domain)));
    }
    if let Some(url) = &info.new_url {
        lines.push(format!("  провайдер переехал на адрес: {}", hide(url)));
    }
    if info.hwid.active {
        lines.push("  лимит устройств: панель его проверяет".to_owned());
    }
    if info.routing.is_some() {
        lines.push(
            "  маршрутизация провайдера: есть (применяется, только если включена в настройках)"
                .to_owned(),
        );
    }
    lines
}

fn print_nodes(nodes: &[Node], urls: &[&str]) {
    for line in node_lines(nodes, urls) {
        say!("{line}");
    }
}

fn node_lines(nodes: &[Node], urls: &[&str]) -> Vec<String> {
    let mut lines = vec![format!("Узлы ({}):", nodes.len())];
    for (index, node) in nodes.iter().take(MAX_LISTED_NODES).enumerate() {
        let protocol = node
            .outbounds
            .first()
            .and_then(|outbound| outbound.get("protocol"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        lines.push(format!(
            "  {}. {} [{}]",
            index + 1,
            scrub(&node.name, urls),
            scrub(protocol, urls)
        ));
    }
    if nodes.len() > MAX_LISTED_NODES {
        lines.push(format!("  … и ещё {}", nodes.len() - MAX_LISTED_NODES));
    }
    lines
}

/// `raycat identity`: каким устройством raycat представляется каждой подписке.
pub(crate) fn identity(config: &Config, store: &Store) -> Result<()> {
    let machine_id = store.machine_id()?;
    for subscription in &config.subscriptions {
        let source = Source::new(config, subscription, &machine_id)?;
        let emulation = source.emulation();
        let device = emulation.device_info();
        say!("«{}» ({})", subscription.name, subscription.masked_url());
        say!(
            "  приложение: {} {} (сборка {}), платформа: {}",
            emulation.app(),
            emulation.app_version(),
            emulation.build(),
            subscription.platform.as_str()
        );
        say!("  User-Agent: {}", emulation.user_agent(now_unix()));
        say!("  HWID: {}", device.hwid);
        say!("  система: {} {}", device.os, device.os_version);
        say!("  модель: {}", device.model);
        if let Some(manufacturer) = &device.manufacturer {
            say!("  производитель: {manufacturer}");
        }
        say!("  устройство выведено из: {}", source.origin().describe());
    }
    Ok(())
}

/// `raycat config`: итоговые настройки; с `--path` только путь к файлу настроек.
pub(crate) fn show_config(sub: &ArgMatches, env: &Env) -> Result<()> {
    let explicit = cli::config_path(sub).map(PathBuf::as_path);
    if sub.get_flag("path") {
        let path = paths::config_file(explicit, env, Path::exists)
            .unwrap_or_else(|| PathBuf::from(paths::DEFAULT_CONFIG));
        say!("{}", path.display());
        return Ok(());
    }
    let text = raycat_config::effective(explicit, env, paths::is_root())?;
    let _ = io::stdout().lock().write_all(text.as_bytes());
    Ok(())
}

/// `raycat netfilter cleanup`: идемпотентно снимает правила перехвата без xray и
/// подписок. Метка перехвата, таблица маршрутизации и таблица nftables фиксированы;
/// файл настроек читается только для проверки, а битый или недоступный файл не мешает
/// аварийной очистке — выводится предупреждение и действуют значения по умолчанию.
pub(crate) fn netfilter_cleanup(sub: &ArgMatches, env: &Env) -> Result<()> {
    let file = paths::config_file(
        cli::config_path(sub).map(PathBuf::as_path),
        env,
        Path::exists,
    );
    cleanup_with_lock(
        file.as_deref(),
        env,
        || NetfilterLock::acquire().context("не удалось получить блокировку правил перехвата"),
        |rules| raycat_netfilter::remove(rules).context("не удалось снять правила перехвата"),
    )
}

/// Общая часть очистки с подменяемыми блокировкой и снятием: блокировка держится,
/// пока снимаются правила, а занятая блокировка не даёт тронуть чужие правила.
fn cleanup_with_lock<L, A, R>(file: Option<&Path>, env: &Env, acquire: A, remove: R) -> Result<()>
where
    A: FnOnce() -> Result<L>,
    R: FnOnce(&Rules) -> Result<()>,
{
    let _lock = acquire()?;
    let rules = match file {
        Some(path) => cleanup_rules(path, env),
        None => Rules::default(),
    };
    remove(&rules)?;
    say!("Правила перехвата сняты (или их не было).");
    Ok(())
}

fn cleanup_rules(path: &Path, env: &Env) -> Rules {
    cleanup_rules_with(path, env, plan::gateway_rules)
}

fn cleanup_rules_with<F>(path: &Path, env: &Env, gateway_rules: F) -> Rules
where
    F: FnOnce(&Config) -> Result<Option<Rules>>,
{
    let config = match Config::load(Some(path), env, paths::is_root()) {
        Ok(config) => config,
        Err(error) => {
            say!(
                "Предупреждение: настройки {} не прочитаны ({error}); использую значения по умолчанию",
                path.display()
            );
            return Rules::default();
        }
    };
    match gateway_rules(&config) {
        Ok(Some(rules)) => rules,
        Ok(None) => Rules::default(),
        Err(error) => {
            say!("Предупреждение: {error:#}; снимаю правила со значениями по умолчанию");
            Rules::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use raycat_config::{Action, Rule};

    use super::*;

    const HWID: &str = "a1b2c3d4e5f6a7b8";

    #[test]
    fn cleanup_falls_back_to_default_rules_without_a_readable_config() {
        let rules = cleanup_rules(Path::new("/nonexistent/raycat/config.toml"), &Env::new());
        assert_eq!(rules, Rules::default());
    }

    struct ReleaseOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn write_config(dir: &std::path::Path, text: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("config.toml");
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    fn config_text(mode: &str) -> String {
        format!(
            "[[subscription]]\nname = \"a\"\nurl = \"https://a.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\n\n[mode]\n{mode}\n"
        )
    }

    #[test]
    fn cleanup_uses_rules_of_a_valid_gateway_config_with_lan() {
        let temp = crate::testing::TempDir::new("cleanup-gateway");
        let path = write_config(
            temp.path(),
            &config_text(
                "type = \"gateway\"\nkill_switch = false\nlan = true\nlan_interface = \"lo\"\nlan_subnets = [\"10.77.0.0/24\"]",
            ),
        );
        let rules = cleanup_rules(&path, &Env::new());
        let expected_lan = raycat_netfilter::Lan {
            interface: "lo".to_owned(),
            subnets: vec!["10.77.0.0/24".parse().unwrap()],
        };
        assert_eq!(
            rules,
            Rules {
                kill_switch: false,
                lan: Some(expected_lan),
                ..Rules::default()
            }
        );
    }

    #[test]
    fn cleanup_returns_the_exact_custom_rules_from_the_resolver() {
        let temp = crate::testing::TempDir::new("cleanup-custom-rules");
        let path = write_config(
            temp.path(),
            &config_text("type = \"gateway\"\nkill_switch = true"),
        );
        let custom = Rules {
            tproxy_port: 7893,
            own_mark: 0x1000_0001,
            intercept_mark: 0x1000_0002,
            route_table: 4711,
            rule_priority: 99,
            kill_switch: true,
            intercept_ipv6: true,
            ..Rules::default()
        };
        let rules = cleanup_rules_with(&path, &Env::new(), |_| Ok(Some(custom.clone())));
        assert_eq!(rules, custom);
    }

    #[test]
    fn cleanup_falls_back_to_default_rules_for_proxy_and_broken_configs() {
        let temp = crate::testing::TempDir::new("cleanup-fallback");
        let proxy = write_config(
            temp.path(),
            &config_text("type = \"proxy\"\nlisten = \"127.0.0.1:7890\""),
        );
        assert_eq!(cleanup_rules(&proxy, &Env::new()), Rules::default());

        let broken = write_config(temp.path(), "[[subscription]\nurl = \"не ссылка\"\n");
        assert_eq!(cleanup_rules(&broken, &Env::new()), Rules::default());
    }

    #[test]
    fn cleanup_stops_when_the_netfilter_lock_is_busy_and_does_not_remove_rules() {
        let mut removed = false;
        let error = cleanup_with_lock::<(), _, _>(
            None,
            &Env::new(),
            || Err(anyhow::anyhow!("правилами уже управляет другой экземпляр")),
            |_| {
                removed = true;
                Ok(())
            },
        )
        .expect_err("занятый lock должен остановить очистку");
        assert!(error.to_string().contains("другой экземпляр"), "{error}");
        assert!(!removed, "без блокировки правила снимать нельзя");
    }

    #[test]
    fn cleanup_holds_the_lock_while_removing_the_rules_it_resolved() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let temp = crate::testing::TempDir::new("cleanup-lock");
        let path = write_config(
            temp.path(),
            &config_text(
                "type = \"gateway\"\nkill_switch = true\nlan = true\nlan_interface = \"lo\"\nlan_subnets = [\"10.77.0.0/24\"]",
            ),
        );
        let released = Arc::new(AtomicBool::new(false));
        let seen = std::cell::RefCell::new(None);
        cleanup_with_lock(
            Some(&path),
            &Env::new(),
            || Ok(ReleaseOnDrop(Arc::clone(&released))),
            |rules| {
                assert!(!released.load(Ordering::SeqCst), "блокировка уже снята");
                *seen.borrow_mut() = Some(rules.clone());
                Ok(())
            },
        )
        .expect("очистка");
        assert!(
            released.load(Ordering::SeqCst),
            "блокировка не освободилась"
        );
        let seen = seen.borrow().clone().expect("remove вызван");
        assert!(seen.kill_switch);
        assert_eq!(
            seen.lan.as_ref().map(|lan| lan.interface.as_str()),
            Some("lo")
        );
    }

    #[test]
    fn cleanup_reports_a_failed_removal() {
        let error = cleanup_with_lock(
            None,
            &Env::new(),
            || Ok(()),
            |_| Err(anyhow::anyhow!("nft: нет прав")),
        )
        .expect_err("ошибка снятия должна вернуться");
        assert!(error.to_string().contains("nft: нет прав"), "{error}");
    }

    #[test]
    fn hidden_values_keep_only_the_edges() {
        assert_eq!(hide_value(HWID), "a1b2…a7b8");
        assert_eq!(hide_value("0123456789"), "…");
        assert_eq!(hide_value("01234567890"), "0123…7890");
        assert_eq!(hide_value("ЖЖЖЖЖЖЖЖЖЖЖЖ"), "ЖЖЖЖ…ЖЖЖЖ");
        assert_eq!(hide_value(""), "…");
    }

    #[test]
    fn model_hides_only_the_computer_name() {
        assert_eq!(hide_model("EXAMPLE-HOST_x86_64"), "EXAM…HOST_x86_64");
        assert_eq!(hide_model("EXAMPLE-PC_arm64"), "…_arm64");
        assert_eq!(hide_model("SM-S921B"), "SM-S921B");
        assert_eq!(hide_model("Pixel 8"), "Pixel 8");
    }

    #[test]
    fn shown_headers_hide_device_identifiers() {
        let headers: Vec<(String, String)> = [
            ("User-Agent", "Happ/4.3.0/Windows/2609151455"),
            ("X-Device-Model", "EXAMPLE-HOST_x86_64"),
            ("X-Hwid", HWID),
            ("X-HWID", "zq7w-plain-value-0000"),
            ("X-Custom", "A1B2C3D4E5F6A7B8"),
            ("X-Ref", "id-a1b2c3d4e5f6a7b8-end"),
            ("Accept-Language", "ru-RU,en,*"),
            ("Host", "sub.example.com"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
        let pairs = shown_headers(&headers, HWID);
        let shown: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("User-Agent", "Happ/4.3.0/Windows/2609151455"),
                ("X-Device-Model", "EXAM…HOST_x86_64"),
                ("X-Hwid", "a1b2…a7b8"),
                ("X-HWID", "zq7w…0000"),
                ("X-Custom", "A1B2…A7B8"),
                ("X-Ref", "id-a…-end"),
                ("Accept-Language", "ru-RU,en,*"),
                ("Host", "sub.example.com"),
            ]
        );
    }

    #[test]
    fn empty_hwid_hides_no_value() {
        let headers = [("Accept".to_owned(), "text/html".to_owned())];
        assert_eq!(shown_headers(&headers, "")[0].1, "text/html");
    }

    #[test]
    fn fetch_provider_and_node_text_are_scrubbed() {
        let url = "https://sub.example.com/sub/SECRET1234";
        let info = ProviderInfo {
            title: Some(format!("VPN {url}\n\u{1b}[31m")),
            announce: Some("акция SECRET1234\u{7}".to_owned()),
            support_url: Some(url.to_owned()),
            fallback_url: Some(format!("{url}/fallback")),
            new_url: Some(format!("{url}/moved")),
            ..Default::default()
        };
        let lines = provider_lines(&info, &[url]);
        let text = lines.join("\n");
        assert!(!text.contains("SECRET1234"), "{text}");
        assert!(!text.contains("https://"), "{text}");
        assert!(
            !lines.iter().any(|line| line.chars().any(char::is_control)),
            "{lines:?}"
        );
        assert!(text.contains("<ссылка скрыта>"), "{text}");
        assert!(text.contains("…1234"), "{text}");

        let node = Node {
            name: format!("Узел {url} SECRET1234"),
            outbounds: vec![serde_json::json!({"protocol": format!("vless\u{1b}[31m {url}")})],
        };
        let lines = node_lines(&[node], &[url]);
        let text = lines.join("\n");
        assert!(!text.contains("SECRET1234"), "{text}");
        assert!(!text.contains("https://"), "{text}");
        assert!(
            !lines.iter().any(|line| line.chars().any(char::is_control)),
            "{lines:?}"
        );
    }

    fn rule() -> Rule {
        Rule {
            domains: Vec::new(),
            ips: Vec::new(),
            action: Action::Direct,
        }
    }

    #[test]
    fn routing_line_says_what_leaves_the_vpn() {
        let mut routing = Routing {
            provider: false,
            ru_direct: false,
            rules: Vec::new(),
        };
        let stamp = Some("2026-10-07");
        assert_eq!(
            routing_line(&routing, 8, 8655, stamp, None),
            "Маршрутизация: всё через VPN"
        );
        routing.rules = vec![rule(), rule(), rule()];
        assert_eq!(
            routing_line(&routing, 8, 8655, stamp, None),
            "Маршрутизация: своих правил 3"
        );
        routing.ru_direct = true;
        assert_eq!(
            routing_line(&routing, 8, 8655, stamp, None),
            "Маршрутизация: Россия напрямую (зон 8, подсетей 8655, данные от 07.10.2026); своих правил 3"
        );
        routing.rules.clear();
        assert_eq!(
            routing_line(&routing, 8, 8655, None, None),
            "Маршрутизация: Россия напрямую (зон 8, подсетей 8655)"
        );
    }

    #[test]
    fn check_provider_summary_hides_subscription_secrets() {
        let config = Config::from_toml_str(
            "[[subscription]]\nname = \"a\"\nurl = \"https://a.example.com/s/SECRET1234?token=TOKEN5678\"\napp = \"happ\"\nplatform = \"windows\"\n\n[mode]\ntype = \"proxy\"\nlisten = \"127.0.0.1:7891\"\n\n[routing]\nprovider = true\n",
            &Env::new(),
        )
        .unwrap();
        let profile = RoutingProfile {
            name: "Панель https://a.example.com/s/SECRET1234 T=TOKEN5678".to_owned(),
            block_sites: vec!["bad TOKEN5678".to_owned()],
            direct_sites: vec!["example.ru".to_owned()],
            ..RoutingProfile::default()
        };
        let summary = provider_summary_text(&config, Some(&profile)).unwrap();
        assert!(!summary.contains("SECRET1234"), "{summary}");
        assert!(!summary.contains("TOKEN5678"), "{summary}");
        assert!(!summary.contains("https://"), "{summary}");
        assert_eq!(
            provider_summary_text(&config, None).as_deref(),
            Some("провайдер: профиля нет")
        );

        let off = Config::from_toml_str(
            "[[subscription]]\nname = \"a\"\nurl = \"https://a.example.com/s/SECRET1234\"\napp = \"happ\"\nplatform = \"windows\"\n\n[mode]\ntype = \"proxy\"\nlisten = \"127.0.0.1:7891\"\n",
            &Env::new(),
        )
        .unwrap();
        assert_eq!(provider_summary_text(&off, Some(&profile)), None);
    }

    #[test]
    fn routing_line_names_the_provider_profile() {
        let routing = Routing {
            provider: true,
            ru_direct: false,
            rules: Vec::new(),
        };
        assert_eq!(
            routing_line(
                &routing,
                8,
                8655,
                None,
                Some("провайдер: «Тест», правил 3, пропущено 1")
            ),
            "Маршрутизация: провайдер: «Тест», правил 3, пропущено 1"
        );
        assert_eq!(
            routing_line(&routing, 8, 8655, None, Some("провайдер: профиля нет")),
            "Маршрутизация: провайдер: профиля нет"
        );
    }

    #[test]
    fn snapshot_date_is_written_day_first() {
        assert_eq!(ru_date("2026-10-07"), "07.10.2026");
        assert_eq!(ru_date("2026-10"), "2026-10");
    }
}
