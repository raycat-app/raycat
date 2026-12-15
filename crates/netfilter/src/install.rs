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
    // менялся, новые правила уже используют её, и чистить её нельзя.
    let flush_table = old.route_table != new.route_table;
    let mut warnings = Vec::new();
    for family in [Family::V4, Family::V6] {
        let before = family_enabled(old, family);
        let after = family_enabled(new, family);
        if before && (routing_changed || !after) {
            // Blackhole-правило зависит только от метки. Если она не менялась,
            // новое правило уже использует то же самое, и снимать его нельзя.
            let remove_blackhole = !after || old.intercept_mark != new.intercept_mark;
            if let Err(error) = teardown_routing(exec, old, family, remove_blackhole, flush_table) {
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

fn tokens(line: &str) -> Vec<String> {
    line.split_whitespace()
        .map(|token| token.trim_end_matches(';').to_owned())
        .collect()
}

/// Совпадает ли содержимое таблицы с тем, что ставит [`install`]. Проверяются
/// ключевые цепочки и правила, без которых перехват, kill switch или запрет
/// пересылки не работают.
fn table_matches(text: &str, rules: &Rules) -> bool {
    let table = TableContent::parse(text);
    let Some(output) = table.chain("output") else {
        return false;
    };
    if !chain_has(
        output,
        &["type", "route", "hook", "output", "priority", "mangle"],
    ) || !has_mark(output, rules.intercept_mark)
        || !has_ct_mark_not(output, rules.intercept_mark)
    {
        return false;
    }
    let Some(prerouting) = table.chain("prerouting") else {
        return false;
    };
    let port = format!(":{}", rules.tproxy_port);
    if !chain_has(
        prerouting,
        &["type", "filter", "hook", "prerouting", "priority", "mangle"],
    ) || !chain_has(prerouting, &["tproxy", "ip", "to", port.as_str()])
        || (rules.intercept_ipv6 && !chain_has(prerouting, &["tproxy", "ip6", "to", port.as_str()]))
    {
        return false;
    }
    let guard = table.chain("guard");
    if guard.is_some() != (rules.kill_switch || !rules.intercept_ipv6) {
        return false;
    }
    if let Some(guard) = guard
        && !guard_matches(guard, rules)
    {
        return false;
    }
    input_matches(&table, rules)
        && forward_matches(&table, rules)
        && lan_matches(&table, rules)
        && owner_matches(&table)
}

/// Порт xray закрыт снаружи всегда, даже без локальной сети: пропускаются только
/// пакеты с меткой перехвата (их отдал TPROXY) и подключения с loopback.
fn input_matches(table: &TableContent, rules: &Rules) -> bool {
    let Some(chain) = table.chain("input") else {
        return false;
    };
    let port = rules.tproxy_port.to_string();
    chain_has(
        chain,
        &["type", "filter", "hook", "input", "priority", "filter"],
    ) && chain_has(chain, &["iifname", "!=", "\"lo\""])
        && has_mark_not(chain, rules.intercept_mark)
        && chain_has(chain, &["th", "dport", port.as_str(), "drop"])
}

/// Есть ли правило `meta mark != <mark>`: nft печатает метку с ведущими нулями,
/// поэтому сравнивается число, а не строка.
fn has_mark_not(chain: &[Vec<String>], mark: u32) -> bool {
    chain.iter().any(|tokens| {
        tokens.windows(4).any(|window| {
            window[0] == "meta"
                && window[1] == "mark"
                && window[2] == "!="
                && parse_mark(&window[3]) == Some(mark)
        })
    })
}

/// Есть ли правило `ct mark != <mark> drop`: именно оно закрывает соединения без
/// метки после сброса conntrack.
fn has_ct_mark_not(chain: &[Vec<String>], mark: u32) -> bool {
    chain.iter().any(|tokens| {
        tokens.windows(5).any(|window| {
            window[0] == "ct"
                && window[1] == "mark"
                && window[2] == "!="
                && parse_mark(&window[3]) == Some(mark)
                && window[4] == "drop"
        })
    })
}

/// Таблица помечена своей цепочкой: `cleanup` не должен удалять чужую таблицу,
/// если кто-то создал `inet raycat` без raycat.
fn owner_matches(table: &TableContent) -> bool {
    table
        .chain("owner")
        .is_some_and(|chain| chain_has(chain, &["comment", "\"raycat-owner\""]))
}

fn guard_matches(chain: &[Vec<String>], rules: &Rules) -> bool {
    let Some(last) = chain.last() else {
        return false;
    };
    chain_has(
        chain,
        &["type", "filter", "hook", "output", "priority", "filter"],
    ) && has_mark(chain, rules.intercept_mark)
        && (last.first().is_some_and(|token| token == "reject")
            || contains_run(last, &["meta", "nfproto", "ipv6", "reject"]))
        // Старые правила выпускали не-SYN без метки; такие надо заменить.
        && chain_has(
            chain,
            &[
                "tcp", "flags", "&", "(fin", "|", "syn", "|", "rst", "|", "ack)", "!=", "syn",
                "drop",
            ],
        )
}

/// Пересылка: при kill switch обязательна цепочка `forward` с ответами на
/// входящие соединения, приватными назначениями и завершающим `drop`. С
/// локальной сетью без kill switch она обязана завершаться отбрасыванием IPv6
/// устройств. Без того и другого `forward` быть не должно.
fn forward_matches(table: &TableContent, rules: &Rules) -> bool {
    let Some(chain) = table.chain("forward") else {
        return !rules.kill_switch && rules.lan.is_none();
    };
    if !chain_has(
        chain,
        &["type", "filter", "hook", "forward", "priority", "filter"],
    ) || !chain_has(chain, &["ct", "direction", "reply", "return"])
        || !returns_to(chain, "ip")
        || !returns_to(chain, "ip6")
    {
        return false;
    }
    if rules.kill_switch {
        return ends_with_drop(chain);
    }
    let Some(lan) = &rules.lan else {
        return false;
    };
    let interface = format!("\"{}\"", lan.interface);
    chain.last().is_some_and(|tokens| {
        contains_run(
            tokens,
            &[
                "iifname",
                interface.as_str(),
                "meta",
                "nfproto",
                "ipv6",
                "drop",
            ],
        )
    })
}

/// Есть ли правило вида `ip daddr … return` или `ip6 daddr … return`.
fn returns_to(chain: &[Vec<String>], family: &str) -> bool {
    chain.iter().any(|tokens| {
        tokens.first().is_some_and(|token| token.as_str() == family)
            && tokens.get(1).is_some_and(|token| token.as_str() == "daddr")
            && tokens
                .last()
                .is_some_and(|token| token.as_str() == "return")
    })
}

fn ends_with_drop(chain: &[Vec<String>]) -> bool {
    chain
        .last()
        .is_some_and(|tokens| tokens.len() == 1 && tokens[0].as_str() == "drop")
}

fn lan_matches(table: &TableContent, rules: &Rules) -> bool {
    let Some(lan) = &rules.lan else {
        return true;
    };
    let Some(prerouting) = table.chain("prerouting") else {
        return false;
    };
    let interface = format!("\"{}\"", lan.interface);
    let port = format!(":{}", rules.tproxy_port);
    // `nft list` убирает `meta nfproto ipv4` перед `ip saddr`, поэтому проверяем
    // интерфейс и источник отдельно, а не одной последовательностью.
    chain_has(prerouting, &["iifname", interface.as_str()])
        && chain_has(prerouting, &["ip", "saddr"])
        && chain_has(prerouting, &["tproxy", "ip", "to", port.as_str()])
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

/// Есть ли в цепочке правило `meta mark <mark>` или `meta mark set <mark>`.
fn has_mark(chain: &[Vec<String>], mark: u32) -> bool {
    chain.iter().any(|tokens| {
        tokens.iter().enumerate().any(|(index, token)| {
            token == "meta"
                && tokens.get(index + 1).is_some_and(|next| next == "mark")
                && match tokens.get(index + 2) {
                    Some(value) if value == "set" => tokens
                        .get(index + 3)
                        .is_some_and(|value| parse_mark(value) == Some(mark)),
                    Some(value) => parse_mark(value) == Some(mark),
                    None => false,
                }
        })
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
    setup_routing(exec, rules, Family::V4)?;
    if rules.intercept_ipv6 {
        setup_routing(exec, rules, Family::V6)?;
    }
    let output = exec.run("nft", &["-f", "-"], Some(&text))?;
    if !output.success {
        bail!("nft не принял правила: {}", output.stderr);
    }
    Ok(())
}

fn remove_with(exec: &dyn Executor, rules: &Rules) -> Result<()> {
    ensure_owned(exec)?;
    let mut problems = Vec::new();
    match exec.run("nft", &["-f", "-"], Some(&removal())) {
        Ok(output) if output.success => {}
        Ok(output) => problems.push(format!("nft: {}", output.stderr)),
        Err(error) => problems.push(format!("{error:#}")),
    }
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
            blackhole: DEFAULT_BLACKHOLE_PRIORITY.to_string(),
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

fn setup_routing(exec: &dyn Executor, rules: &Rules, family: Family) -> Result<()> {
    let routing = Routing::new(rules, family);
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
    let listing = ip(exec, &[routing.flag, "rule", "show"])?;
    ensure_rule(
        exec,
        routing.count(&listing.stdout),
        &routing.rule_args("add"),
        &routing.rule_args("del"),
    )?;
    ensure_rule(
        exec,
        routing.blackhole_count(&listing.stdout),
        &routing.blackhole_args("add"),
        &routing.blackhole_args("del"),
    )
}

/// Оставляет одно правило: добавляет недостающее или убирает лишние копии.
fn ensure_rule(exec: &dyn Executor, copies: usize, add: &[&str], delete: &[&str]) -> Result<()> {
    match copies {
        0 => {
            ip(exec, add)?;
        }
        1 => {}
        copies => {
            for _ in 1..copies {
                ip(exec, delete)?;
            }
        }
    }
    Ok(())
}

/// Ошибки `ip` здесь игнорируются: команды падают, когда снимать уже нечего, а
/// для IPv6 — и когда его нет в ядре. Правило перехвата снимается первым: пока
/// blackhole на месте, помеченный пакет отбрасывается, а не уходит напрямую.
/// `remove_blackhole` выключается, когда запасное правило общее с новыми.
fn teardown_routing(
    exec: &dyn Executor,
    rules: &Rules,
    family: Family,
    remove_blackhole: bool,
    flush_table: bool,
) -> Result<()> {
    let routing = Routing::new(rules, family);
    delete_rule_copies(exec, &routing.rule_args("del"))?;
    if remove_blackhole {
        delete_rule_copies(exec, &routing.blackhole_args("del"))?;
    }
    if flush_table {
        exec.run(
            "ip",
            &[routing.flag, "route", "flush", "table", &routing.table],
            None,
        )?;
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

/// Таблица до появления маркера или после ручной очистки: только цепочки raycat.
/// Это позволяет cleanup после аварии, но не даёт удалить чужую таблицу с тем же
/// именем, у которой есть свои цепочки.
fn legacy_raycat(table: &TableContent) -> bool {
    const OWN: [&str; 6] = ["output", "prerouting", "input", "forward", "guard", "owner"];
    !table.chains.is_empty()
        && table
            .chains
            .iter()
            .all(|(name, _)| OWN.contains(&name.as_str()))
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
    const OURS: &str = "7263:\tfrom all fwmark 0x52540000 lookup 7263\n";
    const BLACKHOLE: &str = "32765:\tfrom all fwmark 0x52540000 blackhole\n";

    fn listing(ours: usize) -> String {
        format!(
            "0:\tfrom all lookup local\n{}32766:\tfrom all lookup main\n",
            OURS.repeat(ours)
        )
    }

    fn installed_listing() -> String {
        format!("{}{BLACKHOLE}", listing(1))
    }

    /// Вывод `nft list table` для установленных правил: без IPv6 цепочка guard
    /// завершается запретом IPv6, с IPv6 её нет, а в prerouting есть tproxy ip6.
    fn table(ipv6: bool) -> String {
        let mut text = String::from(
            "table inet raycat {\n\
             \tchain output {\n\
             \t\ttype route hook output priority mangle; policy accept;\n\
             \t\tmeta l4proto tcp ct mark != 0x52540000 drop\n\
             \t\tmeta mark set 0x52540000\n\
             \t}\n\
             \tchain prerouting {\n\
             \t\ttype filter hook prerouting priority mangle; policy accept;\n\
             \t\tmeta nfproto ipv4 meta l4proto tcp meta mark 0x52540000 tproxy ip to :12345 accept\n",
        );
        if ipv6 {
            text.push_str(
                "\t\tmeta nfproto ipv6 meta l4proto tcp meta mark 0x52540000 \
                 tproxy ip6 to :12345 accept\n",
            );
        }
        text.push_str("\t}\n");
        text.push_str(
            "\tchain input {\n\
             \t\ttype filter hook input priority filter; policy accept;\n\
             \t\tiifname != \"lo\" meta mark != 0x52540000 meta l4proto { tcp, udp } th dport 12345 drop\n\
             \t}\n",
        );
        if !ipv6 {
            text.push_str(
                "\tchain guard {\n\
                 \t\ttype filter hook output priority filter; policy accept;\n\
                 \t\tmeta mark 0x52430000 accept\n\
                 \t\tmeta mark 0x52540000 accept\n\
                 \t\ttcp flags & (fin | syn | rst | ack) != syn drop\n\
                 \t\treject with icmpv6 port-unreachable\n\
                 \t}\n",
            );
        }
        text.push_str(
            "\tchain owner {\n\
             \t\tcounter comment \"raycat-owner\"\n\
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
                "ip -4 route replace local default dev lo table 7263",
                "ip -4 rule show",
                "ip -4 rule add fwmark 0x52540000 lookup 7263 priority 7263",
                "ip -4 rule add fwmark 0x52540000 blackhole priority 32765",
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
        let foreign = "7263:\tfrom all fwmark 0x1 lookup 7263\n\
                       100:\tfrom all fwmark 0x52540000 lookup 7263\n\
                       7263:\tfrom all fwmark 0x52540000 lookup 254\n\
                       7263:\tfrom all lookup 7263\n";
        assert_eq!(routing.count(foreign), 0);
        assert_eq!(
            routing.count("7263:\tfrom all fwmark 0x52540000/0xffffffff lookup 7263\n"),
            1
        );
        assert_eq!(routing.blackhole_count(BLACKHOLE), 1);
        assert_eq!(
            routing.blackhole_count("32765:\tfrom all fwmark 0x52540000 lookup 7263\n"),
            0
        );
        assert_eq!(
            routing.blackhole_count("32765:\tfrom all fwmark 0x1 blackhole\n"),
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
                .contains(&"ip -6 rule add fwmark 0x52540000 lookup 7263 priority 7263".to_owned())
        );
        assert!(
            calls.contains(&"ip -6 rule add fwmark 0x52540000 blackhole priority 32765".to_owned())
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
                .contains(&"ip -4 rule add fwmark 0x10000002 blackhole priority 32765".to_owned())
        );
    }

    #[test]
    fn failures_carry_the_command_output() {
        let fake = Fake::new(|line| {
            if line.starts_with("nft") {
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
            !fake.calls().iter().any(|call| call.starts_with("nft")),
            "правила без маршрутизации не ставятся"
        );
    }

    #[test]
    fn a_failed_replacement_keeps_the_old_routes() {
        let fake = Fake::new(|line| {
            if line.starts_with("nft") {
                failed("syntax error")
            } else {
                ok(DEFAULT_RULES)
            }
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
                .any(|call| call.contains(" del ") || call.contains("flush")),
            "{calls:?}"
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
                call == "ip -4 rule del fwmark 0x52540000 lookup 7263 priority 7263"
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
    fn a_replacement_with_the_same_table_does_not_flush_it() {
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
            !calls.iter().any(|call| call.contains("route flush")),
            "таблица маршрутов общая, чистить её при смене метки нельзя: {calls:?}"
        );
    }

    #[test]
    fn a_replacement_with_another_table_flushes_the_old_one() {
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
            calls.contains(&"ip -4 route flush table 7263".to_owned()),
            "таблица старого номера должна очищаться: {calls:?}"
        );
        assert!(
            !calls.contains(&"ip -4 route flush table 4711".to_owned()),
            "новую таблицу чистить нельзя: {calls:?}"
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
        assert!(calls.contains(&"ip -4 route flush table 7263".to_owned()));
        assert!(calls.contains(&"ip -6 route flush table 7263".to_owned()));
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
        \t\tip daddr { 10.0.0.0/8 } return\n\
        \t\tip6 daddr { fc00::/7 } return\n\
        \t\tdrop\n\
        \t}\n";

    /// Эталонная таблица с правилами локальной сети в `prerouting`.
    fn lan_table(ipv6: bool) -> String {
        let base = table(ipv6);
        let anchor = "\t\tmeta nfproto ipv4 meta l4proto tcp meta mark 0x52540000 \
                      tproxy ip to :12345 accept\n";
        // Так эту строку печатает `nft list`: `meta nfproto ipv4` перед `ip saddr`
        // опускается, и проверка установки должна это выдерживать.
        let lan = "\t\tiifname \"eth1\" ip saddr { 10.77.0.0/24 } \
                   fib daddr type { local, broadcast, multicast } return\n";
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
            FORWARD.replace("\t\tip daddr { 10.0.0.0/8 } return\n", ""),
            FORWARD.replace("\t\tip6 daddr { fc00::/7 } return\n", ""),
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
            "\tchain owner {\n\t\tcounter comment \"raycat-owner\"\n\t}\n",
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
            "\tchain owner {\n\t\tcounter comment \"raycat-owner\"\n\t}\n",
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
            "\tchain owner {\n\t\tcounter comment \"raycat-owner\"\n\t}\n",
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
        assert!(fake.calls().iter().any(|call| call.contains("route flush")));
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
