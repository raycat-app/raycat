use std::time::Instant;

use anyhow::{Result, bail};

use crate::exec::{Executor, OPERATION_TIMEOUT, Output, System, Until};
use crate::rules::{DEFAULT_BLACKHOLE_PRIORITY, Rules};
use crate::ruleset::{FAMILY, TABLE, removal, ruleset};

const MAX_RULE_COPIES: usize = 16;

#[derive(Debug, Clone, Copy)]
enum Family {
    V4,
    V6,
}

impl Family {
    fn flag(self) -> &'static str {
        match self {
            Self::V4 => "-4",
            Self::V6 => "-6",
        }
    }

    /// Адрес из TEST-NET: заведомо не принадлежит хосту, поэтому успешный
    /// `route get` может быть только локальным маршрутом таблицы перехвата.
    fn canary(self) -> &'static str {
        match self {
            Self::V4 => "203.0.113.1",
            Self::V6 => "2001:db8::1",
        }
    }
}

/// Ставит перехват: политику маршрутизации, затем таблицу nftables одной транзакцией.
///
/// Маршрутизация идёт первой: пока её нет, помеченный пакет ушёл бы через
/// маршрут по умолчанию мимо xray. Повторный вызов безопасен и не плодит правил.
/// Нужны `CAP_NET_ADMIN` и бинарники `ip` и `nft` в `PATH`.
pub fn install(rules: &Rules) -> Result<()> {
    install_until(rules, Instant::now() + OPERATION_TIMEOUT)
}

/// [`install`] с общим дедлайном операции: все команды делят один срок.
pub fn install_until(rules: &Rules, deadline: Instant) -> Result<()> {
    let exec = Until::new(&System, deadline);
    install_with(&exec, rules)
}

/// Снимает всё, что поставил [`install`] с теми же `rules`. Каждый шаг выполняется,
/// даже если предыдущий не удался; отсутствие правил ошибкой не считается.
pub fn remove(rules: &Rules) -> Result<()> {
    remove_until(rules, Instant::now() + OPERATION_TIMEOUT)
}

/// [`remove`] с общим дедлайном операции.
pub fn remove_until(rules: &Rules, deadline: Instant) -> Result<()> {
    let exec = Until::new(&System, deadline);
    remove_with(&exec, rules)
}

/// Всё ли, что поставил [`install`], на месте и работает: в таблице nftables есть
/// ключевые цепочки и правила, стоят оба правила `ip rule` (перехват и запасной
/// blackhole) и маршрут в таблице перехвата. Маршрут проверяется функционально:
/// `ip route get` с меткой должен привести в таблицу перехвата. Любая ошибка
/// команд означает «нет».
pub fn is_installed(rules: &Rules) -> bool {
    is_installed_until(rules, Instant::now() + OPERATION_TIMEOUT)
}

/// [`is_installed`] с общим дедлайном операции.
pub fn is_installed_until(rules: &Rules, deadline: Instant) -> bool {
    let exec = Until::new(&System, deadline);
    installed_with(&exec, rules)
}

/// Заменяет перехват `old` на `new` без окна, в котором трафик идёт мимо. Сначала
/// ставятся новые правила: таблица nftables меняется одной транзакцией. Потом снимаются
/// маршруты старых правил, которых в новых нет; общее запасное blackhole-правило
/// остаётся. Если новые правила не встали, старые остаются как были, и это ошибка.
/// Неудачное снятие старых маршрутов замену не отменяет: его текст возвращается в
/// списке предупреждений.
pub fn replace(old: &Rules, new: &Rules) -> Result<Vec<String>> {
    replace_until(old, new, Instant::now() + OPERATION_TIMEOUT)
}

/// [`replace`] с общим дедлайном операции.
pub fn replace_until(old: &Rules, new: &Rules, deadline: Instant) -> Result<Vec<String>> {
    let exec = Until::new(&System, deadline);
    replace_with(&exec, old, new)
}

fn replace_with(exec: &dyn Executor, old: &Rules, new: &Rules) -> Result<Vec<String>> {
    install_with(exec, new)?;
    let routing_changed = old.intercept_mark != new.intercept_mark
        || old.route_table != new.route_table
        || old.rule_priority != new.rule_priority;
    // Таблица маршрутов может быть общей с другим инструментом. Если номер не
    // менялся, новые правила уже используют её, и трогать чужие маршруты нельзя;
    // удаляем только свой локальный маршрут, и то при смене таблицы или семьи.
    let remove_route = old.route_table != new.route_table;
    let mut warnings = Vec::new();
    for family in [Family::V4, Family::V6] {
        let before = family_enabled(old, family);
        let after = family_enabled(new, family);
        if before && (routing_changed || !after) {
            // Blackhole-правило зависит от метки и следующего приоритета. Если
            // и метка, и приоритет не менялись, новое правило уже использует то же
            // самое, и снимать его нельзя.
            let remove_blackhole = !after
                || old.intercept_mark != new.intercept_mark
                || old.rule_priority != new.rule_priority;
            if let Err(error) =
                teardown_routing(exec, old, family, remove_blackhole, remove_route || !after)
            {
                warnings.push(format!("{error:#}"));
            }
        }
    }
    Ok(warnings)
}

fn family_enabled(rules: &Rules, family: Family) -> bool {
    match family {
        Family::V4 => true,
        Family::V6 => rules.intercept_ipv6,
    }
}

fn installed_with(exec: &dyn Executor, rules: &Rules) -> bool {
    let table = exec
        .run("nft", &["list", "table", FAMILY, TABLE], None)
        .is_ok_and(|output| output.success && table_matches(&output.stdout, rules));
    if !table {
        return false;
    }
    let families: &[Family] = if rules.intercept_ipv6 {
        &[Family::V4, Family::V6]
    } else {
        &[Family::V4]
    };
    families
        .iter()
        .all(|family| routing_present(exec, rules, *family))
}

fn routing_present(exec: &dyn Executor, rules: &Rules, family: Family) -> bool {
    let routing = Routing::new(rules, family);
    let listed = exec
        .run("ip", &[routing.flag, "rule", "show"], None)
        .is_ok_and(|output| {
            output.success
                && routing.count(&output.stdout) > 0
                && routing.blackhole_count(&output.stdout) > 0
        });
    if !listed {
        return false;
    }
    exec.run(
        "ip",
        &[
            routing.flag,
            "route",
            "get",
            family.canary(),
            "mark",
            &routing.mark,
        ],
        None,
    )
    .is_ok_and(|output| {
        output.success && output.stdout.contains("local") && output.stdout.contains(&routing.table)
    })
}

/// Таблица nftables, разобранная на цепочки и строки их правил. Разбор не зависит
/// от отступов: пробелы и табы между версиями nft расходятся, а каждое правило
/// `nft list table` печатает одной строкой.
struct TableContent {
    chains: Vec<(String, Vec<Vec<String>>)>,
}

impl TableContent {
    fn parse(text: &str) -> Self {
        let mut chains = Vec::new();
        let mut current: Option<(String, Vec<Vec<String>>)> = None;
        for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
            if line.starts_with('#') {
                continue;
            }
            if current.is_none() {
                let mut header = line.split_whitespace();
                if header.next() == Some("chain")
                    && let Some(name) = header.next()
                    && header.next() == Some("{")
                {
                    current = Some((name.to_owned(), Vec::new()));
                }
                continue;
            }
            if line == "}" {
                if let Some(chain) = current.take() {
                    chains.push(chain);
                }
                continue;
            }
            if let Some((_, body)) = current.as_mut() {
                body.push(tokens(line));
            }
        }
        Self { chains }
    }

    fn chain(&self, name: &str) -> Option<&[Vec<String>]> {
        self.chains
            .iter()
            .find(|(chain, _)| chain == name)
            .map(|(_, body)| body.as_slice())
    }
}

/// Разбивает правило на токены и приводит к каноническому виду, который
/// одинаков для текста из [`ruleset`] и вывода `nft list table`: nft опускает
/// избыточные `meta nfproto ipv4`/`meta l4proto tcp`, сворачивает одиночные
/// множества и печатает `/32` без префикса, а reject — с типом ICMP.
fn tokens(line: &str) -> Vec<String> {
    let raw: Vec<String> = line
        .split_whitespace()
        .map(|token| token.trim_end_matches([';', ',']).to_owned())
        .collect();
    canonical_rule(&raw)
}

fn canonical_rule(tokens: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        let rest = &tokens[index..];
        if rest[0] == "reject" {
            out.push("reject".to_owned());
            break;
        }
        if rest.len() >= 4
            && rest[0] == "meta"
            && rest[1] == "nfproto"
            && rest[2] == "ipv6"
            && rest[3] == "reject"
        {
            out.push("reject".to_owned());
            break;
        }
        if rest.len() >= 5
            && rest[0] == "meta"
            && rest[1] == "nfproto"
            && rest[2] == "ipv4"
            && rest[3] == "ip"
            && (rest[4] == "saddr" || rest[4] == "daddr")
        {
            index += 3;
            continue;
        }
        if rest.len() >= 4
            && rest[0] == "meta"
            && rest[1] == "l4proto"
            && (rest[2] == "tcp" || rest[2] == "udp")
        {
            let proto = rest[2].clone();
            if rest[3] == proto {
                index += 3;
                continue;
            }
            if rest.len() >= 5 && rest[3] == "th" && rest[4] == "dport" {
                out.push(proto);
                out.push("dport".to_owned());
                index += 5;
                continue;
            }
        }
        out.push(rest[0].clone());
        index += 1;
    }
    normalize_tokens(out)
}

fn normalize_tokens(tokens: Vec<String>) -> Vec<String> {
    let stripped: Vec<String> = tokens
        .into_iter()
        .map(|token| match token.rsplit_once('/') {
            Some((address, "32")) if address.parse::<std::net::Ipv4Addr>().is_ok() => {
                address.to_owned()
            }
            Some((address, "128")) if address.parse::<std::net::Ipv6Addr>().is_ok() => {
                address.to_owned()
            }
            _ => token,
        })
        .collect();
    let mut out = Vec::with_capacity(stripped.len());
    let mut index = 0;
    while index < stripped.len() {
        if stripped[index] == "{" && index + 2 < stripped.len() && stripped[index + 2] == "}" {
            out.push(stripped[index + 1].clone());
            index += 3;
        } else {
            out.push(stripped[index].clone());
            index += 1;
        }
    }
    out
}

/// Совпадает ли содержимое таблицы с тем, что ставит [`install`]. Сравниваются
/// цепочки целиком и в том же порядке правил: выпавшее или переставленное
/// ключевое правило (own mark, финальный mark tcp/udp, guard accept/drop/reject,
/// подсети и финальные tproxy/return локальной сети) считается пропажей правил.
fn table_matches(text: &str, rules: &Rules) -> bool {
    let Ok(expected_text) = ruleset(rules) else {
        return false;
    };
    let expected = TableContent::parse(&expected_text);
    let actual = TableContent::parse(text);
    if !owner_matches(&actual) || actual.chains.len() != expected.chains.len() {
        return false;
    }
    expected.chains.iter().all(|(name, want)| {
        let Some(got) = actual.chain(name) else {
            return false;
        };
        name == "owner" || rules_equal(got, want)
    })
}

/// Таблица помечена своей цепочкой: `cleanup` не должен удалять чужую таблицу,
/// если кто-то создал `inet raycat` без raycat.
fn owner_matches(table: &TableContent) -> bool {
    table
        .chain("owner")
        .is_some_and(|chain| chain_has(chain, &["comment", "\"raycat-owner\""]))
}

fn rules_equal(actual: &[Vec<String>], expected: &[Vec<String>]) -> bool {
    actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected)
            .all(|(got, want)| rule_equal(got, want))
}

fn rule_equal(actual: &[String], expected: &[String]) -> bool {
    actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected)
            .all(|(got, want)| token_equal(got, want))
}

/// nft печатает метки шестнадцатеричными с ведущими нулями; сравнение идёт по числу.
fn token_equal(actual: &str, expected: &str) -> bool {
    actual == expected
        || ((actual.starts_with("0x") || expected.starts_with("0x"))
            && parse_mark(actual).is_some()
            && parse_mark(actual) == parse_mark(expected))
}

/// Есть ли в цепочке строка с заданной последовательностью токенов.
fn chain_has(chain: &[Vec<String>], needle: &[&str]) -> bool {
    chain.iter().any(|tokens| contains_run(tokens, needle))
}

/// Идёт ли в токенах подряд заданная последовательность.
fn contains_run(tokens: &[String], needle: &[&str]) -> bool {
    if needle.is_empty() {
        return true;
    }
    tokens.windows(needle.len()).any(|window| {
        window
            .iter()
            .zip(needle)
            .all(|(token, want)| token.as_str() == *want)
    })
}

/// nft печатает метки шестнадцатеричными с ведущими нулями; сравнение идёт по числу.
fn parse_mark(token: &str) -> Option<u32> {
    let value = token.split('/').next()?;
    match value.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => value.parse().ok(),
    }
}

fn install_with(exec: &dyn Executor, rules: &Rules) -> Result<()> {
    let text = ruleset(rules)?;
    ensure_owned(exec)?;
    let mut undo_v4 = RoutingUndo::default();
    let mut undo_v6 = RoutingUndo::default();
    let result = (|| {
        setup_routing(exec, rules, Family::V4, &mut undo_v4)?;
        if rules.intercept_ipv6 {
            setup_routing(exec, rules, Family::V6, &mut undo_v6)?;
        }
        let output = exec.run("nft", &["-f", "-"], Some(&text))?;
        if !output.success {
            bail!("nft не принял правила: {}", output.stderr);
        }
        Ok(())
    })();
    if let Err(error) = result {
        rollback_routing(exec, rules, Family::V4, &undo_v4);
        rollback_routing(exec, rules, Family::V6, &undo_v6);
        return Err(error);
    }
    Ok(())
}

fn remove_with(exec: &dyn Executor, rules: &Rules) -> Result<()> {
    ensure_owned(exec)?;
    match exec.run("nft", &["-f", "-"], Some(&removal())) {
        Ok(output) if output.success => {}
        Ok(output) => bail!("не удалось снять правила перехвата: nft: {}", output.stderr),
        Err(error) => bail!("не удалось снять правила перехвата: {error:#}"),
    }
    // Пока таблица nftables не снята, маршрутизацию не трогаем: иначе
    // перехват или kill switch остались бы без защиты (fail-closed).
    let mut problems = Vec::new();
    for family in [Family::V4, Family::V6] {
        if let Err(error) = teardown_routing(exec, rules, family, true, true) {
            problems.push(format!("{error:#}"));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        bail!(
            "не удалось снять правила перехвата: {}",
            problems.join("; ")
        )
    }
}

struct Routing {
    flag: &'static str,
    mark: String,
    table: String,
    priority: String,
    blackhole: String,
}

impl Routing {
    fn new(rules: &Rules, family: Family) -> Self {
        Self {
            flag: family.flag(),
            mark: format!("{:#x}", rules.intercept_mark),
            table: rules.route_table.to_string(),
            priority: rules.rule_priority.to_string(),
            blackhole: rules.blackhole_priority().to_string(),
        }
    }

    fn rule_args<'a>(&'a self, action: &'a str) -> [&'a str; 9] {
        [
            self.flag,
            "rule",
            action,
            "fwmark",
            &self.mark,
            "lookup",
            &self.table,
            "priority",
            &self.priority,
        ]
    }

    fn blackhole_args<'a>(&'a self, action: &'a str) -> [&'a str; 8] {
        [
            self.flag,
            "rule",
            action,
            "fwmark",
            &self.mark,
            "blackhole",
            "priority",
            &self.blackhole,
        ]
    }

    /// Сколько правил `fwmark → таблица` уже есть с нашим приоритетом.
    fn count(&self, listing: &str) -> usize {
        listing.lines().filter(|line| self.is_ours(line)).count()
    }

    fn is_ours(&self, line: &str) -> bool {
        let mut tokens = line.split_whitespace();
        let Some(first) = tokens.next() else {
            return false;
        };
        if first.strip_suffix(':') != Some(self.priority.as_str()) {
            return false;
        }
        let (mut mark, mut table) = (false, false);
        while let Some(token) = tokens.next() {
            match token {
                "fwmark" => {
                    mark = tokens
                        .next()
                        .is_some_and(|value| value.split('/').next() == Some(self.mark.as_str()));
                }
                "lookup" | "table" => {
                    table = tokens.next() == Some(self.table.as_str());
                }
                _ => {}
            }
        }
        mark && table
    }

    /// Сколько запасных blackhole-правил для нашей метки уже есть.
    fn blackhole_count(&self, listing: &str) -> usize {
        listing
            .lines()
            .filter(|line| self.is_blackhole(line))
            .count()
    }

    fn is_blackhole(&self, line: &str) -> bool {
        let mut tokens = line.split_whitespace();
        let Some(first) = tokens.next() else {
            return false;
        };
        if first.strip_suffix(':') != Some(self.blackhole.as_str()) {
            return false;
        }
        let (mut mark, mut blackhole) = (false, false);
        while let Some(token) = tokens.next() {
            match token {
                "fwmark" => {
                    mark = tokens
                        .next()
                        .is_some_and(|value| value.split('/').next() == Some(self.mark.as_str()));
                }
                "blackhole" => blackhole = true,
                _ => {}
            }
        }
        mark && blackhole
    }
}

fn ip(exec: &dyn Executor, args: &[&str]) -> Result<Output> {
    let output = exec.run("ip", args, None)?;
    if !output.success {
        bail!(
            "команда `ip {}` не выполнена: {}",
            args.join(" "),
            output.stderr
        );
    }
    Ok(output)
}

/// Что именно добавил [`setup_routing`]: при ошибке загрузки правил откатываем
/// только это, не трогая прежнюю маршрутизацию и чужие маршруты в таблице.
#[derive(Default)]
struct RoutingUndo {
    route: bool,
    lookup: bool,
    blackhole: bool,
}

/// Есть ли в таблице наш маршрут `local default dev lo`. Чужой маршрут с тем же
/// номером таблицы не считается нашим и при откате не удаляется.
fn route_present(exec: &dyn Executor, routing: &Routing) -> Result<bool> {
    let listing = exec.run(
        "ip",
        &[routing.flag, "route", "show", "table", &routing.table],
        None,
    )?;
    // Отсутствующая таблица для `ip route show` — ошибка, но не повод падать:
    // маршрут создаст `route replace` ниже, а реальные ошибки всплывут там.
    if !listing.success {
        return Ok(false);
    }
    Ok(listing.stdout.lines().any(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        words
            .windows(4)
            .any(|window| window == ["local", "default", "dev", "lo"])
    }))
}

fn setup_routing(
    exec: &dyn Executor,
    rules: &Rules,
    family: Family,
    undo: &mut RoutingUndo,
) -> Result<()> {
    let routing = Routing::new(rules, family);
    let had_route = route_present(exec, &routing)?;
    ip(
        exec,
        &[
            routing.flag,
            "route",
            "replace",
            "local",
            "default",
            "dev",
            "lo",
            "table",
            &routing.table,
        ],
    )?;
    if !had_route {
        undo.route = true;
    }
    let listing = ip(exec, &[routing.flag, "rule", "show"])?;
    if ensure_rule(
        exec,
        routing.count(&listing.stdout),
        &routing.rule_args("add"),
        &routing.rule_args("del"),
    )? {
        undo.lookup = true;
    }
    if ensure_rule(
        exec,
        routing.blackhole_count(&listing.stdout),
        &routing.blackhole_args("add"),
        &routing.blackhole_args("del"),
    )? {
        undo.blackhole = true;
    }
    Ok(())
}

/// Оставляет одно правило: добавляет недостающее или убирает лишние копии.
/// Возвращает `true`, если правило было добавлено.
fn ensure_rule(exec: &dyn Executor, copies: usize, add: &[&str], delete: &[&str]) -> Result<bool> {
    match copies {
        0 => {
            ip(exec, add)?;
            Ok(true)
        }
        1 => Ok(false),
        copies => {
            for _ in 1..copies {
                ip(exec, delete)?;
            }
            Ok(false)
        }
    }
}

fn delete_own_route(exec: &dyn Executor, routing: &Routing) -> Result<()> {
    exec.run(
        "ip",
        &[
            routing.flag,
            "route",
            "del",
            "local",
            "default",
            "dev",
            "lo",
            "table",
            &routing.table,
        ],
        None,
    )?;
    Ok(())
}

/// Убирает добавленную [`setup_routing`] маршрутизацию, если загрузка nftables
/// не удалась. Ошибки отката не заслоняют исходную ошибку: они игнорируются.
fn rollback_routing(exec: &dyn Executor, rules: &Rules, family: Family, undo: &RoutingUndo) {
    let routing = Routing::new(rules, family);
    if undo.lookup {
        let _ = exec.run("ip", &routing.rule_args("del"), None);
    }
    if undo.blackhole {
        let _ = exec.run("ip", &routing.blackhole_args("del"), None);
    }
    if undo.route {
        let _ = delete_own_route(exec, &routing);
    }
}

/// Ошибки `ip` здесь игнорируются: команды падают, когда снимать уже нечего, а
/// для IPv6 — и когда его нет в ядре. Правило перехвата снимается первым: пока
/// blackhole на месте, помеченный пакет отбрасывается, а не уходит напрямую.
/// `remove_blackhole` выключается, когда запасное правило общее с новыми.
/// Маршрут удаляется только свой: таблица может быть общей с другим инструментом.
fn teardown_routing(
    exec: &dyn Executor,
    rules: &Rules,
    family: Family,
    remove_blackhole: bool,
    remove_route: bool,
) -> Result<()> {
    let routing = Routing::new(rules, family);
    delete_rule_copies(exec, &routing.rule_args("del"))?;
    if remove_blackhole {
        delete_rule_copies(exec, &routing.blackhole_args("del"))?;
    }
    if remove_route {
        delete_own_route(exec, &routing)?;
    }
    Ok(())
}

/// Не трогает таблицу `inet raycat`, если она не наша: чужая таблица с тем же
/// именем остаётся нетронутой, а ошибка объясняет, что делать.
fn ensure_owned(exec: &dyn Executor) -> Result<()> {
    let Ok(output) = exec.run("nft", &["list", "table", FAMILY, TABLE], None) else {
        return Ok(());
    };
    if output.success && !output.stdout.trim().is_empty() {
        let table = TableContent::parse(&output.stdout);
        if !owner_matches(&table) && !legacy_raycat(&table) {
            bail!(
                "таблица {FAMILY} {TABLE} создана не raycat: в ней нет маркера \
                 \"raycat-owner\" и есть чужие цепочки, не трогаю её"
            );
        }
    }
    Ok(())
}

/// Таблица до появления маркера или после ручной очистки: только цепочки raycat
/// с узнаваемыми base-цепочками output/prerouting и tproxy. Это позволяет cleanup
/// после аварии, но не считает чужую таблицу с одной `output` своей.
fn legacy_raycat(table: &TableContent) -> bool {
    const OWN: [&str; 6] = ["output", "prerouting", "input", "forward", "guard", "owner"];
    let (Some(output), Some(prerouting)) = (table.chain("output"), table.chain("prerouting"))
    else {
        return false;
    };
    !table.chains.is_empty()
        && table
            .chains
            .iter()
            .all(|(name, _)| OWN.contains(&name.as_str()))
        && chain_has(
            output,
            &["type", "route", "hook", "output", "priority", "mangle"],
        )
        && chain_has(
            prerouting,
            &["type", "filter", "hook", "prerouting", "priority", "mangle"],
        )
        && chain_has(prerouting, &["tproxy"])
}

fn delete_rule_copies(exec: &dyn Executor, args: &[&str]) -> Result<()> {
    for _ in 0..MAX_RULE_COPIES {
        if !exec.run("ip", args, None)?.success {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::fmt::Write as _;

    use super::*;

    type Handler = Box<dyn Fn(&str) -> Output>;

    struct Fake {
        calls: RefCell<Vec<String>>,
        inputs: RefCell<Vec<String>>,
        handler: Handler,
    }

    impl Fake {
        fn new(handler: impl Fn(&str) -> Output + 'static) -> Self {
            Self {
                calls: RefCell::default(),
                inputs: RefCell::default(),
                handler: Box::new(handler),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl Executor for Fake {
        fn run(&self, program: &str, args: &[&str], stdin: Option<&str>) -> Result<Output> {
            let line = format!("{program} {}", args.join(" "));
            self.calls.borrow_mut().push(line.clone());
            if let Some(stdin) = stdin {
                self.inputs.borrow_mut().push(stdin.to_owned());
            }
            Ok((self.handler)(&line))
        }
    }

    fn ok(stdout: &str) -> Output {
        Output {
            success: true,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }
    }

    fn failed(stderr: &str) -> Output {
        Output {
            success: false,
            stdout: String::new(),
            stderr: stderr.to_owned(),
        }
    }

    const DEFAULT_RULES: &str = "0:\tfrom all lookup local\n32766:\tfrom all lookup main\n32767:\tfrom all lookup default\n";
    const OURS: &str = "5100:\tfrom all fwmark 0x52540000 lookup 7263\n";
    const BLACKHOLE: &str = "5101:\tfrom all fwmark 0x52540000 blackhole\n";

    fn listing(ours: usize) -> String {
        format!(
            "0:\tfrom all lookup local\n{}32766:\tfrom all lookup main\n",
            OURS.repeat(ours)
        )
    }

    fn installed_listing() -> String {
        format!("{}{BLACKHOLE}", listing(1))
    }

    const V4_SET: &str = "{ 10.0.0.0/8, 100.64.0.0/10, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16, 224.0.0.0/4, 255.255.255.255 }";
    const V6_SET: &str = "{ fc00::/7, fe80::/10, ff00::/8 }";

    /// Вывод `nft list table` для установленных правил: без IPv6 цепочка guard
    /// завершается запретом IPv6, с IPv6 её нет, а в prerouting есть tproxy ip6.
    fn table(ipv6: bool) -> String {
        let v4_only = if ipv6 { "" } else { "meta nfproto ipv4 " };
        let syn = if ipv6 {
            "tcp flags & (fin | syn | rst | ack) == syn".to_owned()
        } else {
            "meta nfproto ipv4 tcp flags & (fin | syn | rst | ack) == syn".to_owned()
        };
        let mut text = format!(
            "table inet raycat {{\n\
             \tchain output {{\n\
             \t\ttype route hook output priority mangle; policy accept;\n\
             \t\tmeta mark 0x52430000 return\n\
             \t\toifname \"lo\" return\n\
             \t\tct direction reply return\n\
             \t\t{v4_only}meta l4proto {{ tcp, udp }} th dport 53 meta mark set 0x52540000 return\n"
        );
        if !ipv6 {
            text.push_str("\t\tmeta nfproto ipv6 meta l4proto { tcp, udp } th dport 53 drop\n");
        }
        let _ = write!(
            text,
            "\t\tip daddr {V4_SET} return\n\
             \t\tip6 daddr {V6_SET} return\n\
             \t\t{syn} ct mark set 0x52540000\n\
             \t\t{v4_only}meta l4proto tcp ct mark != 0x52540000 drop\n\
             \t\t{v4_only}meta l4proto {{ tcp, udp }} meta mark set 0x52540000\n\
             \t}}\n\
             \tchain prerouting {{\n\
             \t\ttype filter hook prerouting priority mangle; policy accept;\n\
             \t\tmeta nfproto ipv4 meta l4proto tcp meta mark 0x52540000 tproxy ip to :12345 accept\n\
             \t\tmeta nfproto ipv4 meta l4proto udp meta mark 0x52540000 tproxy ip to :12345 accept\n"
        );
        if ipv6 {
            text.push_str(
                "\t\tmeta nfproto ipv6 meta l4proto tcp meta mark 0x52540000 \
                 tproxy ip6 to :12345 accept\n\
                 \t\tmeta nfproto ipv6 meta l4proto udp meta mark 0x52540000 \
                 tproxy ip6 to :12345 accept\n",
            );
        }
        text.push_str(
            "\t}\n\
             \tchain input {\n\
             \t\ttype filter hook input priority filter; policy accept;\n\
             \t\tiifname != \"lo\" meta mark != 0x52540000 meta l4proto { tcp, udp } th dport 12345 drop\n\
             \t}\n",
        );
        if !ipv6 {
            let _ = write!(
                text,
                "\tchain guard {{\n\
                 \t\ttype filter hook output priority filter; policy accept;\n\
                 \t\toifname \"lo\" accept\n\
                 \t\tmeta mark 0x52430000 accept\n\
                 \t\tmeta mark 0x52540000 accept\n\
                 \t\tct direction reply accept\n\
                 \t\tip daddr {V4_SET} accept\n\
                 \t\tip6 daddr {V6_SET} accept\n\
                 \t\ttcp flags & (fin | syn | rst | ack) != syn drop\n\
                 \t\treject with icmpv6 port-unreachable\n\
                 \t}}\n"
            );
        }
        text.push_str(
            "\tchain owner {\n\
             \t\tcounter packets 0 bytes 0 comment \"raycat-owner\"\n\
             \t}\n",
        );
        text.push_str("}\n");
        text
    }

    #[test]
    fn install_sets_routing_then_loads_the_ruleset() {
        let fake = Fake::new(|line| {
            if line == "ip -4 rule show" {
                ok(DEFAULT_RULES)
            } else {
                ok("")
            }
        });
        let rules = Rules::default();
        install_with(&fake, &rules).unwrap();
        assert_eq!(
            fake.calls(),
            [
                "nft list table inet raycat",
                "ip -4 route show table 7263",
                "ip -4 route replace local default dev lo table 7263",
                "ip -4 rule show",
                "ip -4 rule add fwmark 0x52540000 lookup 7263 priority 5100",
                "ip -4 rule add fwmark 0x52540000 blackhole priority 5101",
                "nft -f -",
            ]
        );
        assert_eq!(*fake.inputs.borrow(), [ruleset(&rules).unwrap()]);
    }

    #[test]
    fn install_is_idempotent_and_collapses_duplicates() {
        let once = Fake::new(|line| {
            if line == "ip -4 rule show" {
                ok(&installed_listing())
            } else {
                ok("")
            }
        });
        install_with(&once, &Rules::default()).unwrap();
        assert!(
            !once
                .calls()
                .iter()
                .any(|call| call.contains("rule add") || call.contains("rule del"))
        );

        let thrice = Fake::new(|line| {
            if line == "ip -4 rule show" {
                ok(&format!("{}{}", listing(3), BLACKHOLE.repeat(3)))
            } else {
                ok("")
            }
        });
        install_with(&thrice, &Rules::default()).unwrap();
        let dels = thrice.calls();
        assert_eq!(
            dels.iter()
                .filter(|call| call.contains("lookup 7263") && call.contains("rule del"))
                .count(),
            2
        );
        assert_eq!(
            dels.iter()
                .filter(|call| call.contains("blackhole") && call.contains("rule del"))
                .count(),
            2
        );
        assert!(!dels.iter().any(|call| call.contains("rule add")));
    }

    #[test]
    fn foreign_rules_are_not_counted() {
        let rules = Rules::default();
        let routing = Routing::new(&rules, Family::V4);
        let foreign = "5100:\tfrom all fwmark 0x1 lookup 7263\n\
                       100:\tfrom all fwmark 0x52540000 lookup 7263\n\
                       5100:\tfrom all fwmark 0x52540000 lookup 254\n\
                       5100:\tfrom all lookup 7263\n";
        assert_eq!(routing.count(foreign), 0);
        assert_eq!(
            routing.count("5100:\tfrom all fwmark 0x52540000/0xffffffff lookup 7263\n"),
            1
        );
        assert_eq!(routing.blackhole_count(BLACKHOLE), 1);
        assert_eq!(
            routing.blackhole_count("5101:\tfrom all fwmark 0x52540000 lookup 7263\n"),
            0
        );
        assert_eq!(
            routing.blackhole_count("5101:\tfrom all fwmark 0x1 blackhole\n"),
            0
        );
        assert_eq!(
            routing.blackhole_count("100:\tfrom all fwmark 0x52540000 blackhole\n"),
            0
        );
    }

    #[test]
    fn ipv6_routing_is_set_only_when_intercepted() {
        let fake = Fake::new(|_| ok(""));
        install_with(&fake, &Rules::default()).unwrap();
        assert!(!fake.calls().iter().any(|call| call.contains("-6")));

        let fake = Fake::new(|_| ok(""));
        let rules = Rules {
            intercept_ipv6: true,
            ..Rules::default()
        };
        install_with(&fake, &rules).unwrap();
        let calls = fake.calls();
        assert!(calls.contains(&"ip -6 route replace local default dev lo table 7263".to_owned()));
        assert!(
            calls
                .contains(&"ip -6 rule add fwmark 0x52540000 lookup 7263 priority 5100".to_owned())
        );
        assert!(
            calls.contains(&"ip -6 rule add fwmark 0x52540000 blackhole priority 5101".to_owned())
        );
        assert_eq!(calls.last().unwrap(), "nft -f -");
    }

    #[test]
    fn custom_values_reach_the_commands() {
        let fake = Fake::new(|_| ok(""));
        let rules = Rules {
            intercept_mark: 0x1000_0002,
            route_table: 4711,
            rule_priority: 99,
            ..Rules::default()
        };
        install_with(&fake, &rules).unwrap();
        assert!(
            fake.calls()
                .contains(&"ip -4 rule add fwmark 0x10000002 lookup 4711 priority 99".to_owned())
        );
        assert!(
            fake.calls()
                .contains(&"ip -4 rule add fwmark 0x10000002 blackhole priority 100".to_owned())
        );
    }

    #[test]
    fn failures_carry_the_command_output() {
        let fake = Fake::new(|line| {
            if line == "nft -f -" {
                failed("Error: unsupported chain type")
            } else {
                ok("")
            }
        });
        let error = install_with(&fake, &Rules::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("nft"), "{error}");
        assert!(error.contains("unsupported chain type"), "{error}");

        let fake = Fake::new(|line| {
            if line.contains("route replace") {
                failed("RTNETLINK answers: Operation not permitted")
            } else {
                ok("")
            }
        });
        let error = install_with(&fake, &Rules::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("ip -4 route replace"), "{error}");
        assert!(error.contains("Operation not permitted"), "{error}");
        assert!(
            !fake.calls().contains(&"nft -f -".to_owned()),
            "правила без маршрутизации не ставятся"
        );
    }

    #[test]
    fn a_failed_replacement_keeps_the_old_routes() {
        let fake = Fake::new(|line| match line {
            "nft -f -" => failed("syntax error"),
            "ip -4 route show table 7263" => ok("local default dev lo scope host \n"),
            "ip -4 rule show" => ok(&installed_listing()),
            _ => ok(""),
        });
        let old = Rules::default();
        let new = Rules {
            intercept_mark: 0x5254_0001,
            ..Rules::default()
        };
        assert!(replace_with(&fake, &old, &new).is_err());
        let calls = fake.calls();
        assert!(
            !calls
                .iter()
                .any(|call| call.contains("route del") || call.contains("flush")),
            "старый маршрут откат не трогает: {calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|call| call.contains("0x52540000") && call.contains("rule del")),
            "старые правила откат не трогает: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|call| call.contains("0x52540001") && call.contains("rule del")),
            "новые правила снимаются при откате: {calls:?}"
        );
    }

    #[test]
    fn a_failed_nft_load_rolls_back_new_routing() {
        let fake = Fake::new(|line| match line {
            "nft -f -" => failed("syntax error"),
            "ip -4 rule show" => ok(DEFAULT_RULES),
            _ => ok(""),
        });
        let error = install_with(&fake, &Rules::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("syntax error"), "{error}");
        let calls = fake.calls();
        let nft = calls.iter().position(|call| call == "nft -f -").unwrap();
        assert_eq!(
            &calls[nft + 1..],
            [
                "ip -4 rule del fwmark 0x52540000 lookup 7263 priority 5100",
                "ip -4 rule del fwmark 0x52540000 blackhole priority 5101",
                "ip -4 route del local default dev lo table 7263",
            ]
        );
    }

    #[test]
    fn a_failed_install_keeps_preexisting_routing() {
        let fake = Fake::new(|line| match line {
            "nft -f -" => failed("syntax error"),
            "ip -4 route show table 7263" => ok("local default dev lo scope host \n"),
            "ip -4 rule show" => ok(&installed_listing()),
            _ => ok(""),
        });
        assert!(install_with(&fake, &Rules::default()).is_err());
        let calls = fake.calls();
        assert_eq!(calls.last().map(String::as_str), Some("nft -f -"));
        assert!(
            !calls
                .iter()
                .any(|call| call.contains("rule del") || call.contains("route del")),
            "прежняя маршрутизация остаётся: {calls:?}"
        );
    }

    #[test]
    fn a_replacement_removes_the_old_routes_after_the_new_rules_are_loaded() {
        let fake = Fake::new(|line| {
            if line == "ip -4 rule show" {
                ok(DEFAULT_RULES)
            } else {
                ok("")
            }
        });
        let old = Rules::default();
        let new = Rules {
            intercept_mark: 0x5254_0001,
            ..Rules::default()
        };
        let warnings = replace_with(&fake, &old, &new).unwrap();
        assert_eq!(warnings, [] as [String; 0]);
        let calls = fake.calls();
        let loaded = calls.iter().position(|call| call == "nft -f -").unwrap();
        let removed = calls
            .iter()
            .position(|call| call.contains(" del "))
            .unwrap();
        assert!(loaded < removed, "{calls:?}");
        assert!(
            calls.iter().any(|call| call.contains("0x52540000")
                && call.contains("blackhole")
                && call.contains("rule del")),
            "blackhole старой метки должен сниматься: {calls:?}"
        );
    }

    #[test]
    fn a_replacement_keeps_the_shared_blackhole() {
        let fake = Fake::new(|line| {
            if line == "ip -4 rule show" {
                ok(DEFAULT_RULES)
            } else {
                ok("")
            }
        });
        let old = Rules::default();
        let new = Rules {
            route_table: 4711,
            ..Rules::default()
        };
        replace_with(&fake, &old, &new).unwrap();
        let calls = fake.calls();
        assert!(
            calls.iter().any(|call| {
                call == "ip -4 rule del fwmark 0x52540000 lookup 7263 priority 5100"
            }),
            "старое правило перехвата должно сниматься: {calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|call| call.contains("blackhole") && call.contains("rule del")),
            "blackhole с прежней меткой ещё нужен новым правилам: {calls:?}"
        );
    }

    #[test]
    fn a_replacement_with_the_same_table_does_not_touch_its_routes() {
        let fake = Fake::new(|line| {
            if line == "ip -4 rule show" {
                ok(DEFAULT_RULES)
            } else {
                ok("")
            }
        });
        let old = Rules::default();
        let new = Rules {
            intercept_mark: 0x5254_0001,
            rule_priority: 4711,
            ..Rules::default()
        };
        replace_with(&fake, &old, &new).unwrap();
        let calls = fake.calls();
        assert!(
            !calls
                .iter()
                .any(|call| call.contains("route flush") || call.contains("route del")),
            "таблица маршрутов общая, трогать её при смене метки нельзя: {calls:?}"
        );
    }

    #[test]
    fn a_replacement_with_another_table_removes_only_the_old_route() {
        let fake = Fake::new(|line| {
            if line == "ip -4 rule show" {
                ok(DEFAULT_RULES)
            } else {
                ok("")
            }
        });
        let old = Rules::default();
        let new = Rules {
            route_table: 4711,
            ..Rules::default()
        };
        replace_with(&fake, &old, &new).unwrap();
        let calls = fake.calls();
        assert!(
            calls.contains(&"ip -4 route del local default dev lo table 7263".to_owned()),
            "свой маршрут старой таблицы должен удаляться: {calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call.contains("route flush")
                || call == "ip -4 route del local default dev lo table 4711"),
            "чужую таблицу и новый маршрут трогать нельзя: {calls:?}"
        );
    }

    #[test]
    fn a_priority_change_moves_the_blackhole() {
        let fake = Fake::new(|line| {
            if line == "ip -4 rule show" {
                ok(DEFAULT_RULES)
            } else {
                ok("")
            }
        });
        let old = Rules::default();
        let new = Rules {
            rule_priority: 4711,
            ..Rules::default()
        };
        replace_with(&fake, &old, &new).unwrap();
        let calls = fake.calls();
        assert!(
            calls.iter().any(|call| {
                call == "ip -4 rule del fwmark 0x52540000 lookup 7263 priority 5100"
            }),
            "старое правило перехвата снимается: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|call| { call == "ip -4 rule del fwmark 0x52540000 blackhole priority 5101" }),
            "старое blackhole-правило переезжает вместе с приоритетом: {calls:?}"
        );
    }

    #[test]
    fn turning_ipv6_off_removes_its_blackhole() {
        let fake = Fake::new(|line| {
            if line == "ip -6 rule show" {
                ok(DEFAULT_RULES)
            } else {
                ok("")
            }
        });
        let old = Rules {
            intercept_ipv6: true,
            ..Rules::default()
        };
        replace_with(&fake, &old, &Rules::default()).unwrap();
        let calls = fake.calls();
        assert!(
            calls
                .iter()
                .any(|call| call.starts_with("ip -6 rule del") && call.contains("blackhole")),
            "при выключении IPv6 его blackhole должен сниматься: {calls:?}"
        );
        assert!(
            calls.contains(&"ip -6 route del local default dev lo table 7263".to_owned()),
            "при выключении IPv6 удаляется только свой маршрут: {calls:?}"
        );
    }

    #[test]
    fn invalid_rules_run_nothing() {
        let fake = Fake::new(|_| ok(""));
        let rules = Rules {
            tproxy_port: 0,
            ..Rules::default()
        };
        assert!(install_with(&fake, &rules).is_err());
        assert_eq!(fake.calls(), Vec::<String>::new());
    }

    #[test]
    fn remove_deletes_every_copy_and_tolerates_missing_things() {
        let left = Cell::new(2);
        let fake = Fake::new(move |line| {
            if line.starts_with("ip -4 rule del") && left.get() > 0 {
                left.set(left.get() - 1);
                ok("")
            } else if line.starts_with("ip") {
                failed("RTNETLINK answers: No such file or directory")
            } else {
                ok("")
            }
        });
        remove_with(&fake, &Rules::default()).unwrap();
        let calls = fake.calls();
        assert_eq!(calls[0], "nft list table inet raycat");
        assert_eq!(calls[1], "nft -f -");
        assert_eq!(*fake.inputs.borrow(), [removal()]);
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.starts_with("ip -4 rule del"))
                .count(),
            4
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.starts_with("ip -6 rule del"))
                .count(),
            2
        );
        let lookup = calls
            .iter()
            .position(|call| call.contains("lookup 7263") && call.contains("rule del"))
            .unwrap();
        let blackhole = calls
            .iter()
            .position(|call| call.contains("blackhole") && call.contains("rule del"))
            .unwrap();
        assert!(
            lookup < blackhole,
            "сначала снимается перехват, потом blackhole: {calls:?}"
        );
        assert!(calls.contains(&"ip -4 route del local default dev lo table 7263".to_owned()));
        assert!(calls.contains(&"ip -6 route del local default dev lo table 7263".to_owned()));
        assert!(!calls.iter().any(|call| call.contains("route flush")));
    }

    fn healthy_with(line: &str, ipv6: bool) -> Output {
        match line {
            "ip -4 rule show" | "ip -6 rule show" => ok(&installed_listing()),
            "ip -4 route get 203.0.113.1 mark 0x52540000" => {
                ok("local 203.0.113.1 dev lo table 7263 src 203.0.113.1 mark 0x52540000 uid 0\n")
            }
            "ip -6 route get 2001:db8::1 mark 0x52540000" => {
                ok("local 2001:db8::1 from :: dev lo table 7263 src ::1 metric 1024 pref medium\n")
            }
            "nft list table inet raycat" => ok(&table(ipv6)),
            _ => ok(""),
        }
    }

    fn healthy(line: &str) -> Output {
        healthy_with(line, false)
    }

    fn healthy_table(table: String) -> impl Fn(&str) -> Output {
        move |line| {
            if line == "nft list table inet raycat" {
                ok(&table)
            } else {
                healthy(line)
            }
        }
    }

    /// Дополняет эталонную таблицу цепочками перед закрывающей скобкой.
    fn table_with(ipv6: bool, extra: &str) -> String {
        append_chains(table(ipv6), extra)
    }

    fn table_with_lan(ipv6: bool, extra: &str) -> String {
        append_chains(lan_table(ipv6), extra)
    }

    fn append_chains(base: String, extra: &str) -> String {
        let Some(without_close) = base.strip_suffix("}\n") else {
            return base;
        };
        format!("{without_close}{extra}}}\n")
    }

    const FORWARD: &str = "\tchain forward {\n\
        \t\ttype filter hook forward priority filter; policy accept;\n\
        \t\tct direction reply return\n\
        \t\tip daddr { 10.0.0.0/8, 100.64.0.0/10, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16, 224.0.0.0/4, 255.255.255.255 } return\n\
        \t\tip6 daddr { fc00::/7, fe80::/10, ff00::/8 } return\n\
        \t\tdrop\n\
        \t}\n";

    /// Эталонная таблица с правилами локальной сети в `prerouting`.
    fn lan_table(ipv6: bool) -> String {
        let base = table(ipv6);
        let anchor = "\t\tmeta nfproto ipv4 meta l4proto tcp meta mark 0x52540000 \
                      tproxy ip to :12345 accept\n\
                      \t\tmeta nfproto ipv4 meta l4proto udp meta mark 0x52540000 \
                      tproxy ip to :12345 accept\n";
        // Так эти строки печатает `nft list`: `meta nfproto ipv4` перед `ip saddr`
        // опускается, одиночное множество без скобок, а `tcp dport` вместо
        // `meta l4proto tcp th dport`.
        let lan = "\t\tiifname \"eth1\" ip saddr 10.77.0.0/24 ct direction reply return\n\
                   \t\tiifname \"eth1\" ip saddr 10.77.0.0/24 tcp dport 53 meta mark set 0x52540000 tproxy ip to :12345 accept\n\
                   \t\tiifname \"eth1\" ip saddr 10.77.0.0/24 udp dport 53 meta mark set 0x52540000 tproxy ip to :12345 accept\n\
                   \t\tiifname \"eth1\" ip saddr 10.77.0.0/24 fib daddr type { local, broadcast, multicast } return\n\
                   \t\tiifname \"eth1\" ip saddr 10.77.0.0/24 ip daddr { 10.0.0.0/8, 100.64.0.0/10, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16, 224.0.0.0/4, 255.255.255.255 } return\n\
                   \t\tiifname \"eth1\" ip saddr 10.77.0.0/24 meta l4proto tcp meta mark set 0x52540000 tproxy ip to :12345 accept\n\
                   \t\tiifname \"eth1\" ip saddr 10.77.0.0/24 meta l4proto udp meta mark set 0x52540000 tproxy ip to :12345 accept\n";
        base.replacen(anchor, &format!("{anchor}{lan}"), 1)
    }

    fn lan_rules() -> Rules {
        Rules {
            lan: Some(crate::rules::Lan {
                interface: "eth1".to_owned(),
                subnets: vec!["10.77.0.0/24".parse().unwrap()],
            }),
            ..Rules::default()
        }
    }

    #[test]
    fn the_kill_switch_needs_a_forward_chain_with_a_terminal_drop() {
        let rules = Rules {
            kill_switch: true,
            ..Rules::default()
        };
        let text = table_with(false, FORWARD);
        assert!(installed_with(&Fake::new(healthy_table(text)), &rules));
        assert!(!installed_with(
            &Fake::new(healthy_table(table(false))),
            &rules
        ));
        for broken in [
            FORWARD.replace("\t\tdrop\n", ""),
            FORWARD.replace("\t\tct direction reply return\n", ""),
            FORWARD.replace(&format!("\t\tip daddr {V4_SET} return\n"), ""),
            FORWARD.replace(&format!("\t\tip6 daddr {V6_SET} return\n"), ""),
        ] {
            let text = table_with(false, &broken);
            assert!(
                !installed_with(&Fake::new(healthy_table(text.clone())), &rules),
                "{text}"
            );
        }
    }

    #[test]
    fn the_forward_chain_is_not_required_without_the_kill_switch_or_lan() {
        let fake = Fake::new(healthy_table(table(false)));
        assert!(installed_with(&fake, &Rules::default()));
        assert!(!table_matches(
            &table_with(false, FORWARD),
            &Rules::default()
        ));
    }

    #[test]
    fn lan_without_the_kill_switch_still_needs_the_ipv6_forward_drop() {
        let rules = lan_rules();
        let lan_drop = FORWARD.replace(
            "\t\tdrop\n",
            "\t\tiifname \"eth1\" meta nfproto ipv6 drop\n",
        );
        let text = table_with_lan(false, &lan_drop);
        assert!(installed_with(&Fake::new(healthy_table(text)), &rules));
        let wrong = table_with(false, FORWARD);
        assert!(!installed_with(&Fake::new(healthy_table(wrong)), &rules));
    }

    #[test]
    fn a_complete_installation_is_recognised() {
        let fake = Fake::new(healthy);
        assert!(installed_with(&fake, &Rules::default()));
        let calls = fake.calls();
        assert_eq!(calls[0], "nft list table inet raycat");
        assert!(
            calls.contains(&"ip -4 route get 203.0.113.1 mark 0x52540000".to_owned()),
            "маршрут проверяется функционально: {calls:?}"
        );
    }

    #[test]
    fn a_missing_table_rule_or_route_is_noticed() {
        let no_table = Fake::new(|line| {
            if line.starts_with("nft") {
                failed("Error: No such file or directory")
            } else {
                healthy(line)
            }
        });
        assert!(!installed_with(&no_table, &Rules::default()));

        let flushed = Fake::new(|line| {
            if line == "nft list table inet raycat" {
                ok("table inet raycat {\n}\n")
            } else {
                healthy(line)
            }
        });
        assert!(!installed_with(&flushed, &Rules::default()));

        let no_lookup = Fake::new(|line| {
            if line == "ip -4 rule show" {
                ok(&format!("{DEFAULT_RULES}{BLACKHOLE}"))
            } else {
                healthy(line)
            }
        });
        assert!(!installed_with(&no_lookup, &Rules::default()));

        let no_blackhole = Fake::new(|line| {
            if line == "ip -4 rule show" {
                ok(&listing(1))
            } else {
                healthy(line)
            }
        });
        assert!(!installed_with(&no_blackhole, &Rules::default()));

        let no_route = Fake::new(|line| {
            if line.contains("route get") {
                failed("RTNETLINK answers: Invalid argument")
            } else {
                healthy(line)
            }
        });
        assert!(!installed_with(&no_route, &Rules::default()));

        let foreign_route = Fake::new(|line| {
            if line == "ip -4 route get 203.0.113.1 mark 0x52540000" {
                ok("203.0.113.1 via 192.0.2.1 dev eth0 src 192.0.2.2\n")
            } else {
                healthy(line)
            }
        });
        assert!(!installed_with(&foreign_route, &Rules::default()));
    }

    #[test]
    fn a_flushed_chain_is_noticed_by_its_content() {
        let text = table(false);
        assert!(table_matches(&text, &Rules::default()));
        assert!(table_matches(
            &text.replace('\t', "    ").replace(" {", "  {"),
            &Rules::default()
        ));

        let guard_without_accept = text.replace("\t\tmeta mark 0x52540000 accept\n", "");
        assert!(!table_matches(&guard_without_accept, &Rules::default()));

        let without_tproxy = text.replace("tproxy ip to :12345", "accept");
        assert!(!table_matches(&without_tproxy, &Rules::default()));

        // `nft flush table` оставляет таблицу и base-цепочки, но без правил.
        let flushed = "table inet raycat {\n\
                       \tchain output {\n\
                       \t\ttype route hook output priority mangle; policy accept;\n\
                       \t}\n\
                       \tchain prerouting {\n\
                       \t\ttype filter hook prerouting priority mangle; policy accept;\n\
                       \t}\n\
                       \tchain guard {\n\
                       \t\ttype filter hook output priority filter; policy accept;\n\
                       \t}\n\
                       }\n";
        assert!(!table_matches(flushed, &Rules::default()));
    }

    #[test]
    fn table_check_uses_configured_marks_and_port() {
        let rules = Rules {
            tproxy_port: 7893,
            intercept_mark: 0x99,
            ..Rules::default()
        };
        let text = table(false)
            .replace("0x52540000", "0x00000099")
            .replace("12345", "7893");
        assert!(table_matches(&text, &rules));
        assert!(!table_matches(&table(false), &rules));
    }

    #[test]
    fn kill_switch_guard_must_end_with_reject() {
        let rules = Rules {
            kill_switch: true,
            ..Rules::default()
        };
        let text =
            table_with(false, FORWARD).replace("reject with icmpv6 port-unreachable", "reject");
        assert!(table_matches(&text, &rules));
        assert!(!table_matches(&text.replace("\t\treject\n", ""), &rules));
    }

    #[test]
    fn ipv6_routing_is_checked_only_when_intercepted() {
        let broken_v6 = |line: &str| {
            if line.starts_with("ip -6") {
                ok("")
            } else {
                healthy(line)
            }
        };
        assert!(installed_with(&Fake::new(broken_v6), &Rules::default()));
        let rules = Rules {
            intercept_ipv6: true,
            ..Rules::default()
        };
        assert!(!installed_with(&Fake::new(broken_v6), &rules));
        assert!(installed_with(
            &Fake::new(|line| healthy_with(line, true)),
            &rules
        ));
    }

    #[test]
    fn a_foreign_table_with_the_same_name_is_not_removed() {
        let foreign = table_with(false, "\tchain foreign {\n\t}\n").replace(
            "\tchain owner {\n\t\tcounter packets 0 bytes 0 comment \"raycat-owner\"\n\t}\n",
            "",
        );
        let fake = Fake::new(move |line| {
            if line == "nft list table inet raycat" {
                ok(&foreign)
            } else {
                ok("")
            }
        });
        let error = remove_with(&fake, &Rules::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("не raycat"), "{error}");
        assert!(error.contains("raycat-owner"), "{error}");
        assert_eq!(
            fake.calls(),
            ["nft list table inet raycat"],
            "чужую таблицу нельзя даже пытаться удалить"
        );
    }

    #[test]
    fn a_table_from_an_older_raycat_without_the_marker_can_be_removed() {
        let legacy = table(false).replace(
            "\tchain owner {\n\t\tcounter packets 0 bytes 0 comment \"raycat-owner\"\n\t}\n",
            "",
        );
        let fake = Fake::new(move |line| {
            if line == "nft list table inet raycat" {
                ok(&legacy)
            } else {
                ok("")
            }
        });
        remove_with(&fake, &Rules::default()).expect("старую таблицу raycat можно снять");
        assert!(fake.calls().iter().any(|call| call == "nft -f -"));
    }

    #[test]
    fn the_owner_marker_is_required_for_an_installed_table() {
        let text = table(false);
        assert!(table_matches(&text, &Rules::default()));
        let without_owner = text.replace(
            "\tchain owner {\n\t\tcounter packets 0 bytes 0 comment \"raycat-owner\"\n\t}\n",
            "",
        );
        assert!(!table_matches(&without_owner, &Rules::default()));
    }

    #[test]
    fn the_xray_port_is_closed_even_without_lan() {
        let text = table(false);
        assert!(table_matches(&text, &Rules::default()));
        let without_input = text.replace(
            "\tchain input {\n\
             \t\ttype filter hook input priority filter; policy accept;\n\
             \t\tiifname != \"lo\" meta mark != 0x52540000 meta l4proto { tcp, udp } th dport 12345 drop\n\
             \t}\n",
            "",
        );
        assert!(!table_matches(&without_input, &Rules::default()));
    }

    #[test]
    fn remove_finishes_the_job_when_nft_fails() {
        let fake = Fake::new(|line| {
            if line.starts_with("nft") {
                failed("Error: Operation not permitted")
            } else {
                ok("")
            }
        });
        let error = remove_with(&fake, &Rules::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("Operation not permitted"), "{error}");
        assert!(
            !fake.calls().iter().any(|call| call.starts_with("ip ")),
            "при не снятой таблице маршрутизацию не трогаем: {:?}",
            fake.calls()
        );
    }

    const FOREIGN_OUTPUT: &str = "table inet raycat {\n\
        \tchain output {\n\
        \t\ttype route hook output priority mangle; policy accept;\n\
        \t}\n\
        }\n";

    #[test]
    fn a_foreign_table_with_only_output_is_not_ours() {
        let fake = Fake::new(|line| {
            if line == "nft list table inet raycat" {
                ok(FOREIGN_OUTPUT)
            } else {
                ok("")
            }
        });
        let error = remove_with(&fake, &Rules::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("не raycat"), "{error}");
        assert_eq!(fake.calls(), ["nft list table inet raycat"]);
    }

    #[test]
    fn install_and_replace_refuse_a_foreign_table_before_overwriting_it() {
        let fake = Fake::new(|line| {
            if line == "nft list table inet raycat" {
                ok(FOREIGN_OUTPUT)
            } else {
                ok("")
            }
        });
        let error = install_with(&fake, &Rules::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("не raycat"), "{error}");
        assert_eq!(
            fake.calls(),
            ["nft list table inet raycat"],
            "чужую таблицу нельзя перезаписать или тронуть маршрутизацию"
        );

        let fake = Fake::new(|line| {
            if line == "nft list table inet raycat" {
                ok(FOREIGN_OUTPUT)
            } else {
                ok("")
            }
        });
        let new = Rules {
            intercept_mark: 0x5254_0001,
            ..Rules::default()
        };
        let error = replace_with(&fake, &Rules::default(), &new)
            .unwrap_err()
            .to_string();
        assert!(error.contains("не raycat"), "{error}");
        assert_eq!(fake.calls(), ["nft list table inet raycat"]);
    }

    #[test]
    fn every_key_rule_is_required_in_order() {
        let rules = Rules::default();
        let text = table(false);
        assert!(table_matches(&text, &rules));
        let key_lines = [
            "\t\tmeta mark 0x52430000 return\n",
            "\t\tct direction reply return\n",
            "\t\tmeta nfproto ipv4 meta l4proto { tcp, udp } th dport 53 meta mark set 0x52540000 return\n",
            "\t\tmeta nfproto ipv6 meta l4proto { tcp, udp } th dport 53 drop\n",
            &format!("\t\tip daddr {V4_SET} return\n"),
            "\t\tmeta nfproto ipv4 tcp flags & (fin | syn | rst | ack) == syn ct mark set 0x52540000\n",
            "\t\tmeta nfproto ipv4 meta l4proto tcp ct mark != 0x52540000 drop\n",
            "\t\tmeta nfproto ipv4 meta l4proto { tcp, udp } meta mark set 0x52540000\n",
            "\t\tmeta nfproto ipv4 meta l4proto tcp meta mark 0x52540000 tproxy ip to :12345 accept\n",
            "\t\tmeta nfproto ipv4 meta l4proto udp meta mark 0x52540000 tproxy ip to :12345 accept\n",
            "\t\tiifname != \"lo\" meta mark != 0x52540000 meta l4proto { tcp, udp } th dport 12345 drop\n",
            "\t\tmeta mark 0x52430000 accept\n",
            "\t\tmeta mark 0x52540000 accept\n",
            "\t\tct direction reply accept\n",
            &format!("\t\tip daddr {V4_SET} accept\n"),
            &format!("\t\tip6 daddr {V6_SET} accept\n"),
            "\t\ttcp flags & (fin | syn | rst | ack) != syn drop\n",
            "\t\treject with icmpv6 port-unreachable\n",
        ];
        for line in key_lines {
            let broken = text.replacen(line, "", 1);
            assert_ne!(broken, text, "строка не найдена: {line:?}");
            assert!(!table_matches(&broken, &rules), "пропущена строка {line:?}");
        }
        let swapped = text.replacen(
            "\t\tmeta mark 0x52430000 return\n\t\toifname \"lo\" return\n",
            "\t\toifname \"lo\" return\n\t\tmeta mark 0x52430000 return\n",
            1,
        );
        assert_ne!(swapped, text);
        assert!(!table_matches(&swapped, &rules), "порядок правил важен");
    }

    #[test]
    fn every_lan_key_rule_is_required() {
        let rules = lan_rules();
        let lan_drop = FORWARD.replace(
            "\t\tdrop\n",
            "\t\tiifname \"eth1\" meta nfproto ipv6 drop\n",
        );
        let text = table_with_lan(false, &lan_drop);
        assert!(table_matches(&text, &rules));
        let key_lines = [
            "\t\tiifname \"eth1\" ip saddr 10.77.0.0/24 ct direction reply return\n",
            "\t\tiifname \"eth1\" ip saddr 10.77.0.0/24 tcp dport 53 meta mark set 0x52540000 tproxy ip to :12345 accept\n",
            "\t\tiifname \"eth1\" ip saddr 10.77.0.0/24 udp dport 53 meta mark set 0x52540000 tproxy ip to :12345 accept\n",
            "\t\tiifname \"eth1\" ip saddr 10.77.0.0/24 fib daddr type { local, broadcast, multicast } return\n",
            "\t\tiifname \"eth1\" ip saddr 10.77.0.0/24 ip daddr { 10.0.0.0/8, 100.64.0.0/10, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16, 224.0.0.0/4, 255.255.255.255 } return\n",
            "\t\tiifname \"eth1\" ip saddr 10.77.0.0/24 meta l4proto tcp meta mark set 0x52540000 tproxy ip to :12345 accept\n",
            "\t\tiifname \"eth1\" ip saddr 10.77.0.0/24 meta l4proto udp meta mark set 0x52540000 tproxy ip to :12345 accept\n",
            "\t\tiifname \"eth1\" meta nfproto ipv6 drop\n",
        ];
        for line in key_lines {
            let broken = text.replacen(line, "", 1);
            assert_ne!(broken, text, "строка не найдена: {line:?}");
            assert!(!table_matches(&broken, &rules), "пропущена строка {line:?}");
        }
        let wrong_subnet = text.replace("10.77.0.0/24", "10.78.0.0/24");
        assert!(!table_matches(&wrong_subnet, &rules));
    }
    #[test]
    fn one_operation_deadline_covers_every_command() {
        struct Recording(std::cell::RefCell<Vec<Instant>>);

        impl Executor for Recording {
            fn run(&self, _: &str, _: &[&str], _: Option<&str>) -> Result<Output> {
                panic!("операция должна идти через общий дедлайн");
            }

            fn run_until(
                &self,
                _: &str,
                _: &[&str],
                _: Option<&str>,
                deadline: Instant,
            ) -> Result<Output> {
                self.0.borrow_mut().push(deadline);
                Ok(Output {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }

        let recording = Recording(std::cell::RefCell::new(Vec::new()));
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        install_with(&Until::new(&recording, deadline), &Rules::default()).unwrap();
        let seen = recording.0.borrow();
        assert!(
            seen.len() >= 3,
            "ожидалась последовательность команд: {seen:?}"
        );
        assert!(
            seen.iter().all(|at| *at == deadline),
            "у команд разный дедлайн: {seen:?}"
        );
    }
}
