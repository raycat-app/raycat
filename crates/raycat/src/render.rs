//! Человекочитаемый вывод команд: статус, таблица узлов, обновления, события.
//! Тексты от провайдера и xray очищаются от управляющих символов: иначе
//! подписка могла бы управлять терминалом пользователя.

use std::time::Duration;

use jiff::tz::TimeZone;
use raycat_proto::{
    CurrentNode, Event, Mode, Node, NodeStatus, Nodes, Reloaded, SpeedtestProgress,
    SpeedtestResult, Status, SubscriptionStatus, Tunnel, Updates, XrayState, XrayStatus,
};

use crate::names::{NameStyle, display_name, node_reason};
use crate::term::{Align, Cell, Column, Term, Tone, display_width, pad, table, truncate};
use crate::util::{format_bytes, format_date, format_duration, format_moment, scrub};

const LABEL_WIDTH: usize = 14;
const DAY: u64 = 86_400;
const WARN_BEFORE_EXPIRY: u64 = 3 * DAY;
/// Порог трафика, после которого процент жёлтый, и после которого — красный. Один
/// для полоски на «Обзоре», gauge и текста подписки.
pub(crate) const TRAFFIC_WARN_PERCENT: u128 = 80;
pub(crate) const TRAFFIC_CRITICAL_PERCENT: u128 = 95;
/// Задержка (мс) ниже `LATENCY_FAST_MS` зелёная, ниже `LATENCY_SLOW_MS` жёлтая, дальше красная.
pub(crate) const LATENCY_FAST_MS: u64 = 500;
pub(crate) const LATENCY_SLOW_MS: u64 = 1000;
const ERROR_WIDTH: usize = 40;
const COLUMN_GAP: usize = 2;
const COLUMNS_WITHOUT_ERROR: usize = 7;
const NODE_LEGEND: &str = "► выбран  * закреплён  ● жив  ○ не проверен  × не отвечает";

fn field(term: Term, indent: usize, label: &str, value: &str) -> String {
    format!(
        "{}{}{value}",
        " ".repeat(indent),
        term.paint(Tone::Dim, &pad(label, LABEL_WIDTH))
    )
}

pub(crate) fn span(secs: u64) -> String {
    format_duration(Duration::from_secs(secs))
}

pub(crate) fn ago(now: u64, then: u64) -> String {
    let secs = now.saturating_sub(then);
    if secs < 10 {
        "только что".to_owned()
    } else {
        format!("{} назад", span(secs))
    }
}

pub(crate) fn ahead(now: u64, then: u64) -> String {
    if then <= now {
        "скоро".to_owned()
    } else {
        format!("через {}", span(then - now))
    }
}

/// Тон процента трафика: до 80 — обычный, 80–94 — жёлтый, с 95 — красный.
pub(crate) fn traffic_tone(percent: u128) -> Tone {
    if percent >= TRAFFIC_CRITICAL_PERCENT {
        Tone::Red
    } else if percent >= TRAFFIC_WARN_PERCENT {
        Tone::Yellow
    } else {
        Tone::Plain
    }
}

pub(crate) fn traffic_text(used: u64, total: Option<u64>) -> (String, Tone) {
    let used_text = format_bytes(used);
    match total {
        None => (used_text, Tone::Plain),
        Some(0) => (format!("{used_text} (без ограничения)"), Tone::Plain),
        Some(total) => {
            let percent = u128::from(used) * 100 / u128::from(total);
            (
                format!("{used_text} из {} ({percent}%)", format_bytes(total)),
                traffic_tone(percent),
            )
        }
    }
}

fn traffic(term: Term, used: u64, total: Option<u64>) -> String {
    let (text, tone) = traffic_text(used, total);
    term.paint(tone, &text)
}

/// Скорость в битах в секунду с одной цифрой после точки. Единица — самая крупная,
/// в которой значение не меньше 0.1: 300 000 бит/с — `0.3 Мбит/с`.
pub(crate) fn speed_text(bits_per_sec: u64) -> String {
    if bits_per_sec == 0 {
        return "0".to_owned();
    }
    let (divisor, unit): (u128, &str) = if bits_per_sec >= 100_000_000 {
        (1_000_000_000, "Гбит/с")
    } else if bits_per_sec >= 100_000 {
        (1_000_000, "Мбит/с")
    } else if bits_per_sec >= 100 {
        (1_000, "Кбит/с")
    } else {
        (1, "бит/с")
    };
    let tenths = (u128::from(bits_per_sec) * 10 + divisor / 2) / divisor;
    format!("{}.{} {unit}", tenths / 10, tenths % 10)
}

pub(crate) fn expiry_text(expire: u64, now: u64, zone: &TimeZone) -> (String, Tone) {
    if expire == 0 {
        return ("бессрочно".to_owned(), Tone::Plain);
    }
    let date = format_date(expire, zone);
    if expire <= now {
        return (format!("истёк {date}"), Tone::Red);
    }
    let left = expire - now;
    let tone = if left < WARN_BEFORE_EXPIRY {
        Tone::Yellow
    } else {
        Tone::Plain
    };
    (format!("до {date}, осталось {}", span(left)), tone)
}

/// Срок для строки обзора в TUI: дата без года и самая крупная единица остатка, например
/// `до 05.11 · 23 дн`. Полный текст даёт `expiry_text`.
pub(crate) fn expiry_short(expire: u64, now: u64, zone: &TimeZone) -> (String, Tone) {
    if expire == 0 {
        return ("бессрочно".to_owned(), Tone::Plain);
    }
    let day_month: String = format_date(expire, zone).chars().take(5).collect();
    let left = expire.saturating_sub(now);
    let largest: String = span(left)
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    let tone = if left < WARN_BEFORE_EXPIRY {
        Tone::Yellow
    } else {
        Tone::Plain
    };
    (format!("до {day_month} · {largest}"), tone)
}

fn expiry(term: Term, expire: u64, now: u64, zone: &TimeZone) -> String {
    let (text, tone) = expiry_text(expire, now, zone);
    term.paint(tone, &text)
}

pub(crate) fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Proxy => "прокси",
        Mode::Gateway => "шлюз",
    }
}

fn xray_text(term: Term, xray: &XrayStatus) -> String {
    if !xray.running {
        return term.paint(Tone::Red, "не запущен");
    }
    let pid = xray
        .pid
        .map_or_else(String::new, |pid| format!(" (pid {pid})"));
    let restarts = if xray.restarts > 0 {
        term.paint(Tone::Yellow, &format!(", перезапусков: {}", xray.restarts))
    } else {
        String::new()
    };
    let state = if xray.api_stuck {
        let secs = xray.api_silent_secs.unwrap_or_default();
        term.paint(Tone::Red, &format!("не отвечает ({secs} с)"))
    } else {
        term.paint(Tone::Green, "работает")
    };
    format!("{state}{pid}{restarts}")
}

/// Состояние туннеля: строка для шапки TUI и для `raycat status`, пояснение при отсутствии
/// живых узлов.
pub(crate) struct TunnelText {
    pub(crate) headline: &'static str,
    pub(crate) tone: Tone,
    pub(crate) hint: Option<&'static str>,
}

pub(crate) fn tunnel_text(tunnel: Tunnel, mode: Mode, kill_switch: Option<bool>) -> TunnelText {
    let (headline, tone) = match tunnel {
        Tunnel::Working => ("● VPN работает", Tone::Green),
        Tunnel::NoLiveNodes => ("● нет живых узлов", Tone::Red),
        Tunnel::Checking => ("● проверяю узлы", Tone::Yellow),
        Tunnel::XrayDown => ("● xray не запущен", Tone::Red),
        Tunnel::XrayStuck => ("● xray не отвечает", Tone::Red),
    };
    // Что на самом деле происходит с трафиком без живых узлов: перехват идёт через xray,
    // а kill switch закрывает то, что перехват не затрагивает (ICMP и прочее вне TCP/UDP).
    let hint = match (tunnel, mode, kill_switch) {
        (Tunnel::NoLiveNodes, Mode::Gateway, Some(true)) => Some(
            "трафик заблокирован, мимо VPN он не уйдёт; адреса «напрямую» и локальной сети идут как обычно",
        ),
        (Tunnel::NoLiveNodes, Mode::Gateway, _) => {
            Some("TCP и UDP через узлы не пройдут; ICMP и прочий трафик вне TCP/UDP идёт напрямую")
        }
        (Tunnel::NoLiveNodes, Mode::Proxy, _) => {
            Some("трафик через узлы не пройдёт; адреса «напрямую» идут как обычно")
        }
        _ => None,
    };
    TunnelText {
        headline,
        tone,
        hint,
    }
}

fn header_lines(term: Term, status: &Status) -> Vec<String> {
    let tunnel = tunnel_text(status.tunnel, status.mode, status.kill_switch);
    let mut lines = vec![term.paint(tunnel.tone, tunnel.headline)];
    if let Some(hint) = tunnel.hint {
        lines.push(format!("  {}", term.paint(Tone::Dim, hint)));
    }
    lines.push(term.paint(
        Tone::Header,
        &format!("raycat {}", scrub(&status.version, &[])),
    ));
    lines.push(field(term, 2, "режим:", mode_name(status.mode)));
    lines.push(field(term, 2, "время работы:", &span(status.uptime_secs)));
    lines.push(field(term, 2, "xray:", &xray_text(term, &status.xray)));
    match status.kill_switch {
        Some(true) => lines.push(field(
            term,
            2,
            "kill switch:",
            &format!(
                "{} {}",
                term.paint(Tone::Green, "включён"),
                term.paint(Tone::Dim, "(трафик не уйдёт мимо VPN)")
            ),
        )),
        Some(false) => lines.push(field(
            term,
            2,
            "kill switch:",
            &term.paint(Tone::Red, "выключен"),
        )),
        None => {}
    }
    lines
}

fn node_lines(term: Term, node: Option<&CurrentNode>) -> Vec<String> {
    let mut lines = vec![term.paint(Tone::Header, "Текущий узел")];
    let Some(node) = node else {
        lines.push(format!(
            "  {}",
            term.paint(Tone::Yellow, "не выбран: узлов пока нет")
        ));
        return lines;
    };
    lines.push(field(
        term,
        2,
        "имя:",
        &term.paint(
            Tone::Bold,
            &display_name(&scrub(&node.name, &[]), NameStyle::Country),
        ),
    ));
    lines.push(field(term, 2, "подписка:", &scrub(&node.subscription, &[])));
    let latency = node
        .latency_ms
        .map_or_else(|| "нет данных".to_owned(), |ms| format!("{ms} мс"));
    lines.push(field(term, 2, "задержка:", &latency));
    let choice = if node.pinned {
        term.paint(
            Tone::Yellow,
            "закреплён вручную (вернуть автоматику: raycat use auto)",
        )
    } else {
        "автоматический".to_owned()
    };
    lines.push(field(term, 2, "выбор:", &choice));
    if let Some(reason) = &node.reason {
        lines.push(field(
            term,
            2,
            "причина:",
            &display_name(&scrub(reason, &[]), NameStyle::Country),
        ));
    }
    lines
}

fn subscription_lines(
    term: Term,
    sub: &SubscriptionStatus,
    now: u64,
    zone: &TimeZone,
) -> Vec<String> {
    let provider = sub
        .title
        .as_deref()
        .filter(|text| !text.is_empty())
        .map_or_else(String::new, |text| format!("  «{}»", scrub(text, &[])));
    let title = format!(
        "  {}{provider}",
        term.paint(Tone::Bold, &scrub(&sub.name, &[]))
    );
    let mut lines = vec![title, field(term, 4, "узлов:", &sub.nodes.to_string())];
    if let Some(used) = sub.used_bytes {
        lines.push(field(
            term,
            4,
            "трафик:",
            &traffic(term, used, sub.total_bytes),
        ));
    }
    if let Some(expire) = sub.expire {
        lines.push(field(term, 4, "срок:", &expiry(term, expire, now, zone)));
    }
    let updated = match sub.updated_at {
        Some(then) => format!(
            "{}, следующее обновление {}",
            ago(now, then),
            sub.next_update
                .map_or_else(|| "не запланировано".to_owned(), |next| ahead(now, next))
        ),
        None => term.paint(Tone::Yellow, "ещё не получена"),
    };
    lines.push(field(term, 4, "обновлена:", &updated));
    if sub.updating {
        lines.push(field(
            term,
            4,
            "сейчас:",
            &term.paint(Tone::Green, "идёт обновление"),
        ));
    }
    if let Some(note) = &sub.note {
        lines.push(field(
            term,
            4,
            "узлов нет:",
            &term.paint(Tone::Red, &scrub(note, &[])),
        ));
    }
    if let Some(announce) = &sub.announce {
        lines.push(field(term, 4, "объявление:", &scrub(announce, &[])));
    }
    if let Some(error) = &sub.last_error {
        lines.push(field(
            term,
            4,
            "ошибка:",
            &term.paint(Tone::Red, &scrub(error, &[])),
        ));
    }
    lines
}

/// `raycat status`.
pub(crate) fn status(term: Term, status: &Status, now: u64, zone: &TimeZone) -> String {
    let mut lines = header_lines(term, status);
    lines.push(String::new());
    lines.extend(node_lines(term, status.node.as_ref()));
    lines.push(String::new());
    lines.push(term.paint(Tone::Header, "Подписки"));
    if status.subscriptions.is_empty() {
        lines.push("  подписок нет".to_owned());
    }
    for (index, sub) in status.subscriptions.iter().enumerate() {
        if index > 0 {
            lines.push(String::new());
        }
        lines.extend(subscription_lines(term, sub, now, zone));
    }
    lines.join("\n")
}

fn node_columns() -> Vec<Column> {
    vec![
        Column {
            title: "",
            align: Align::Left,
            shrink: 0,
            min: 0,
        },
        Column {
            title: "Подписка",
            align: Align::Left,
            shrink: 1,
            min: 8,
        },
        Column {
            title: "Узел",
            align: Align::Left,
            shrink: 2,
            min: 10,
        },
        Column {
            title: "Статус",
            align: Align::Left,
            shrink: 0,
            min: 0,
        },
        Column {
            title: "Задержка",
            align: Align::Right,
            shrink: 0,
            min: 0,
        },
        Column {
            title: "Сбои",
            align: Align::Right,
            shrink: 0,
            min: 0,
        },
        Column {
            title: "Трафик",
            align: Align::Left,
            shrink: 0,
            min: 0,
        },
        Column {
            title: "Ошибка",
            align: Align::Left,
            shrink: 0,
            min: 0,
        },
    ]
}

/// Маркер строки узла: текущий — `►`, закреплённый — `*`, оба — `►*`.
pub(crate) fn node_marker(node: &Node) -> (&'static str, Tone) {
    match (node.selected, node.pinned) {
        (true, true) => ("►*", Tone::Green),
        (true, false) => ("►", Tone::Green),
        (false, true) => ("*", Tone::Yellow),
        (false, false) => ("", Tone::Plain),
    }
}

pub(crate) fn latency_text(latency_ms: Option<u64>) -> String {
    latency_ms.map_or_else(|| "—".to_owned(), |ms| format!("{ms} мс"))
}

pub(crate) fn node_traffic(node: &Node) -> String {
    match (node.uplink_bytes, node.downlink_bytes) {
        (Some(up), Some(down)) => format!("↑{} ↓{}", format_bytes(up), format_bytes(down)),
        _ => "—".to_owned(),
    }
}

/// Статус узла в таблице: символ и слово.
pub(crate) fn node_status_mark(status: NodeStatus) -> (&'static str, Tone) {
    match status {
        NodeStatus::Alive => ("● жив", Tone::Green),
        NodeStatus::Dead => ("× не отвечает", Tone::Red),
        NodeStatus::Unknown => ("○ не проверен", Tone::Dim),
    }
}

pub(crate) fn latency_tone(latency_ms: Option<u64>) -> Tone {
    match latency_ms {
        None => Tone::Plain,
        Some(ms) if ms < LATENCY_FAST_MS => Tone::Green,
        Some(ms) if ms < LATENCY_SLOW_MS => Tone::Yellow,
        Some(_) => Tone::Red,
    }
}

/// Причина сбоя человеческими словами; сырой текст остаётся в `--json`.
fn reason_text(error: Option<&str>) -> String {
    error
        .and_then(node_reason)
        .map_or_else(String::new, |reason| truncate(reason, ERROR_WIDTH))
}

fn node_row(node: &Node) -> Vec<Cell> {
    let (mark, mark_tone) = node_marker(node);
    let name_tone = if node.selected {
        Tone::Bold
    } else {
        Tone::Plain
    };
    let (status_text, status_tone) = if node.excluded {
        ("ø исключён", Tone::Dim)
    } else {
        node_status_mark(node.status)
    };
    let failures_tone = if node.failures > 0 {
        Tone::Yellow
    } else {
        Tone::Dim
    };
    vec![
        Cell::new(mark, mark_tone),
        Cell::new(scrub(&node.subscription, &[]), Tone::Plain),
        Cell::new(
            display_name(&scrub(&node.name, &[]), NameStyle::Country),
            name_tone,
        ),
        Cell::new(status_text, status_tone),
        Cell::new(latency_text(node.latency_ms), latency_tone(node.latency_ms)),
        Cell::new(node.failures.to_string(), failures_tone),
        Cell::new(node_traffic(node), Tone::Plain),
        Cell::new(reason_text(node.last_error.as_deref()), Tone::Red),
    ]
}

/// Ширина таблицы без сужения: самые широкие ячейки каждой колонки и промежутки.
fn natural_width(columns: &[Column], rows: &[Vec<Cell>]) -> usize {
    let cells: usize = columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            rows.iter()
                .filter_map(|row| row.get(index))
                .map(|cell| display_width(&cell.text))
                .fold(display_width(column.title), usize::max)
        })
        .sum();
    cells + COLUMN_GAP * columns.len().saturating_sub(1)
}

/// Подсказка, как закрепить узел; пример — первый живой узел из таблицы.
fn pin_hint(shown: &[&Node]) -> String {
    let base = "Закрепить узел: raycat use <подписка>/<узел>";
    match shown.iter().find(|node| node.status == NodeStatus::Alive) {
        Some(node) => {
            let id = scrub(&node.id, &[]);
            let example = if id.contains(' ') {
                format!("\"{id}\"")
            } else {
                id
            };
            format!("{base}, например: raycat use {example}")
        }
        None => base.to_owned(),
    }
}

/// `raycat nodes`: по умолчанию живые узлы и выбранный, с `all` — все.
pub(crate) fn nodes(term: Term, nodes: &Nodes, all: bool) -> String {
    if nodes.nodes.is_empty() {
        return "Узлов нет: подписки ещё не получены или в них нет узлов (см. raycat status)"
            .to_owned();
    }
    let shown: Vec<&Node> = nodes
        .nodes
        .iter()
        .filter(|node| all || node.status == NodeStatus::Alive || node.selected)
        .collect();
    if shown.is_empty() {
        return format!(
            "Живых узлов нет (всего: {}). Показать все: raycat nodes --all",
            nodes.nodes.len()
        );
    }
    let mut columns = node_columns();
    let mut rows: Vec<Vec<Cell>> = shown.iter().copied().map(node_row).collect();
    let fits = term
        .width()
        .is_none_or(|width| natural_width(&columns, &rows) <= width);
    if !fits {
        columns.truncate(COLUMNS_WITHOUT_ERROR);
        for row in &mut rows {
            row.truncate(COLUMNS_WITHOUT_ERROR);
        }
    }
    let mut text = table(term, &columns, &rows);
    text.push('\n');
    text.push_str(&term.paint(Tone::Dim, NODE_LEGEND));
    text.push('\n');
    text.push_str(&term.paint(Tone::Dim, &pin_hint(&shown)));
    let hidden = nodes.nodes.len() - shown.len();
    if hidden > 0 {
        text.push('\n');
        text.push_str(&term.paint(
            Tone::Dim,
            &format!("Скрыто узлов: {hidden} (все: raycat nodes --all)"),
        ));
    }
    text
}

/// Сколько подписок не обновилось.
pub(crate) fn failed(updates: &Updates) -> usize {
    updates.results.iter().filter(|result| !result.ok).count()
}

/// Итог `raycat update`: по строке на подписку.
pub(crate) fn updates(term: Term, updates: &Updates) -> String {
    if updates.results.is_empty() {
        return "Подписок для обновления нет".to_owned();
    }
    updates
        .results
        .iter()
        .map(|result| {
            let (mark, tone) = if result.ok {
                ("√", Tone::Green)
            } else {
                ("×", Tone::Red)
            };
            format!(
                "{} {}: {}",
                term.paint(tone, mark),
                scrub(&result.subscription, &[]),
                scrub(&result.message, &[])
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Итог теста: строка узла, адрес, таблица замеров и подсказка.
pub(crate) fn speedtest(term: Term, result: &SpeedtestResult) -> String {
    let columns = [
        Column {
            title: "Поток(и)",
            align: Align::Left,
            shrink: 0,
            min: 0,
        },
        Column {
            title: "Скорость",
            align: Align::Right,
            shrink: 0,
            min: 0,
        },
        Column {
            title: "До первого байта",
            align: Align::Right,
            shrink: 0,
            min: 0,
        },
        Column {
            title: "Объём",
            align: Align::Right,
            shrink: 0,
            min: 0,
        },
    ];
    let rows: Vec<Vec<Cell>> = result
        .runs
        .iter()
        .map(|run| {
            vec![
                Cell::new(run.streams.to_string(), Tone::Plain),
                Cell::new(format!("{:.1} Мбит/с", run.mbps), Tone::Plain),
                Cell::new(format!("{} мс", run.ttfb_ms), Tone::Plain),
                Cell::new(format_bytes(run.bytes), Tone::Plain),
            ]
        })
        .collect();
    let mut lines = vec![
        format!("Тест скорости через «{}»", scrub(&result.node, &[])),
        format!("Сервер: {}", scrub(&result.url, &[])),
        String::new(),
        table(term, &columns, &rows),
    ];
    if let Some(hint) = &result.hint {
        lines.push(String::new());
        lines.push(term.paint(Tone::Yellow, hint));
    }
    lines.join("\n")
}

/// Ход теста для строки в терминале, пока идёт замер.
pub(crate) fn speedtest_progress(progress: &SpeedtestProgress) -> String {
    if progress.run == 0 {
        "Подготовка: xray применяет выбранный узел…".to_owned()
    } else {
        format!(
            "Замер {} из {}: {}% …",
            progress.run, progress.runs, progress.percent
        )
    }
}

fn node_or_dash(node: Option<&str>) -> String {
    node.map_or_else(
        || "—".to_owned(),
        |name| display_name(&scrub(name, &[]), NameStyle::Country),
    )
}

/// Итог перечитывания: что применилось и что ждёт перезапуска raycat. «Изменений нет»
/// только когда ждать нечего: ключи, которые действуют лишь после перезапуска, тоже
/// изменения, хотя на лету они не применяются.
pub(crate) fn reloaded(reloaded: &Reloaded) -> String {
    let restart = !reloaded.restart_required.is_empty();
    let headline = match (reloaded.changed, restart) {
        (true, false) => "Настройки применены",
        (true, true) => "Часть настроек применена, остальное — после перезапуска raycat",
        (false, true) => "Изменения вступят в силу после перезапуска raycat",
        (false, false) => "Изменений нет: настройки уже действуют",
    };
    let mut lines = vec![headline.to_owned()];
    if reloaded.xray_restart {
        lines.push("конфиг xray изменился: xray перезапустится".to_owned());
    }
    for key in &reloaded.restart_required {
        lines.push(format!("  ждёт перезапуска: {}", scrub(key, &[])));
    }
    if restart {
        lines.push(RESTART_HINT.to_owned());
    }
    lines.join("\n")
}

pub(crate) const RESTART_HINT: &str = "Перезапуск: sudo systemctl restart raycat, \
    в Docker — docker compose restart в каталоге с compose.yml";

/// Текст события без времени и его тон. Весь текст, включая имена узлов, проходит ту же
/// нормализацию, что и имена: флаги становятся кодами стран, эмодзи убираются.
pub(crate) fn event_text(event: &Event, style: NameStyle) -> (Tone, String) {
    let (tone, text) = event_body(event, true);
    (tone, display_name(&text, style))
}

/// Текст для журнала TUI: уровень предупреждения уже стоит в колонке, поэтому без префикса.
pub(crate) fn journal_text(event: &Event, style: NameStyle) -> (Tone, String) {
    let (tone, text) = event_body(event, false);
    (tone, display_name(&text, style))
}

/// `with_level` — писать ли уровень перед текстом предупреждения (`WARN: …`).
fn event_body(event: &Event, with_level: bool) -> (Tone, String) {
    match event {
        Event::Hello { version } => (
            Tone::Dim,
            format!("подключено к демону, версия {}", scrub(version, &[])),
        ),
        Event::NodeChanged { from, to, reason } => (
            Tone::Plain,
            format!(
                "узел: {} → {}: {}",
                node_or_dash(from.as_deref()),
                node_or_dash(to.as_deref()),
                scrub(reason, &[])
            ),
        ),
        Event::Pin { node: Some(node) } => (
            Tone::Yellow,
            format!(
                "закреплён узел {}",
                display_name(&scrub(node, &[]), NameStyle::Country)
            ),
        ),
        Event::Pin { node: None } => (Tone::Plain, "закрепление снято".to_owned()),
        Event::SubscriptionUpdated {
            subscription,
            nodes,
        } => (
            Tone::Green,
            format!(
                "подписка «{}» обновлена, узлов: {nodes}",
                scrub(subscription, &[])
            ),
        ),
        Event::SubscriptionFailed {
            subscription,
            error,
        } => (
            Tone::Red,
            format!(
                "подписка «{}»: {}",
                scrub(subscription, &[]),
                scrub(error, &[])
            ),
        ),
        Event::Xray { state, message } => {
            let (tone, name) = match state {
                XrayState::Started => (Tone::Green, "xray запущен"),
                XrayState::Exited => (Tone::Red, "xray завершился"),
            };
            (tone, format!("{name}: {}", scrub(message, &[])))
        }
        Event::Warning { level, message } => {
            let tone = if level.eq_ignore_ascii_case("error") {
                Tone::Red
            } else {
                Tone::Yellow
            };
            let text = if with_level {
                format!(
                    "{}: {}",
                    scrub(&level.to_uppercase(), &[]),
                    scrub(message, &[])
                )
            } else {
                scrub(message, &[])
            };
            (tone, text)
        }
    }
}

/// Строка `raycat events`: время получения и описание.
pub(crate) fn event_line(
    term: Term,
    time: u64,
    now: u64,
    zone: &TimeZone,
    event: &Event,
) -> String {
    let (tone, text) = event_text(event, NameStyle::Country);
    format!(
        "{}  {}",
        term.paint(Tone::Dim, &format_moment(time, now, zone)),
        term.paint(tone, &text)
    )
}

#[cfg(test)]
mod tests {
    use raycat_proto::UpdateResult;

    use super::*;

    fn reload(changed: bool, keys: &[&str]) -> String {
        reloaded(&Reloaded {
            changed,
            xray_restart: false,
            restart_required: keys.iter().map(|key| (*key).to_owned()).collect(),
        })
    }

    #[test]
    fn a_reload_that_needs_a_restart_does_not_say_nothing_changed() {
        let text = reload(false, &["subscription (состав)"]);
        assert!(!text.contains("Изменений нет"), "{text}");
        assert!(
            text.starts_with("Изменения вступят в силу после перезапуска raycat"),
            "{text}"
        );
        let key = "ждёт перезапуска: subscription (состав)";
        assert!(text.contains(key), "{text}");
        assert!(text.contains("docker compose restart"), "{text}");
    }

    #[test]
    fn a_reload_reports_what_was_applied_and_what_waits() {
        assert_eq!(reload(false, &[]), "Изменений нет: настройки уже действуют");
        assert_eq!(reload(true, &[]), "Настройки применены");
        let partly = reload(true, &["mode.type"]);
        assert!(partly.starts_with("Часть настроек применена"), "{partly}");
        assert!(!partly.contains("Изменений нет"), "{partly}");
    }

    const NOW: u64 = 1_790_596_800;

    fn plain() -> Term {
        Term::new(false, None)
    }

    fn subscription() -> SubscriptionStatus {
        SubscriptionStatus {
            name: "main".to_owned(),
            url: "https://sub.example.com/…1234".to_owned(),
            title: Some("Мой VPN".to_owned()),
            used_bytes: Some(3 * 1024 * 1024),
            total_bytes: Some(100 * 1024 * 1024 * 1024),
            expire: Some(NOW + 40 * DAY),
            nodes: 12,
            updated_at: Some(NOW - 2 * 3_600),
            next_update: Some(NOW + 3 * 3_600),
            last_error: None,
            updating: false,
            app: "happ".to_owned(),
            platform: "windows".to_owned(),
            update_interval_secs: None,
            cut: 0,
            note: None,
            announce: None,
        }
    }

    fn sample_status() -> Status {
        Status {
            version: "0.1.0".to_owned(),
            mode: Mode::Gateway,
            uptime_secs: 312,
            kill_switch: Some(true),
            xray: XrayStatus {
                running: true,
                pid: Some(4127),
                restarts: 0,
                api_silent_secs: Some(0),
                api_stuck: false,
            },
            tunnel: Tunnel::Working,
            node: Some(CurrentNode {
                id: "main/NL-1".to_owned(),
                subscription: "main".to_owned(),
                name: "NL-1".to_owned(),
                latency_ms: Some(31),
                pinned: false,
                reason: Some("выбран лучший живой узел «NL-1»".to_owned()),
            }),
            subscriptions: vec![subscription()],
        }
    }

    fn node(name: &str, status: NodeStatus, selected: bool) -> Node {
        Node {
            id: format!("main/{name}"),
            subscription: "main".to_owned(),
            name: name.to_owned(),
            tag: "node-001-main".to_owned(),
            status,
            latency_ms: (status == NodeStatus::Alive).then_some(31),
            speed_bps: None,
            speed_at: None,
            failures: u32::from(status == NodeStatus::Dead) * 3,
            alive_for_secs: None,
            last_error: None,
            selected,
            pinned: false,
            protocol: None,
            transport: None,
            security: None,
            checks: Vec::new(),
            uplink_bytes: Some(10 * 1024),
            downlink_bytes: Some(200 * 1024),
            excluded: false,
        }
    }

    fn sample_nodes() -> Nodes {
        Nodes {
            selected: Some("main/NL-1".to_owned()),
            nodes: vec![
                node("NL-1", NodeStatus::Alive, true),
                node("DE-2", NodeStatus::Alive, false),
                node("US-3", NodeStatus::Dead, false),
                node("FI-4", NodeStatus::Unknown, false),
            ],
        }
    }

    #[test]
    fn status_tells_the_whole_story() {
        let text = status(plain(), &sample_status(), NOW, &TimeZone::UTC);
        let expected = [
            "● VPN работает",
            "raycat 0.1.0",
            "  режим:        шлюз",
            "  время работы: 5 мин 12 с",
            "  xray:         работает (pid 4127)",
            "  kill switch:  включён (трафик не уйдёт мимо VPN)",
            "",
            "Текущий узел",
            "  имя:          NL-1",
            "  подписка:     main",
            "  задержка:     31 мс",
            "  выбор:        автоматический",
            "  причина:      выбран лучший живой узел «NL-1»",
            "",
            "Подписки",
            "  main  «Мой VPN»",
            "    узлов:        12",
            "    трафик:       3.0 МиБ из 100.0 ГиБ (0%)",
            "    срок:         до 07.11.2026, осталось 40 дн",
            "    обновлена:    2 ч назад, следующее обновление через 3 ч",
        ]
        .join("\n");
        assert_eq!(text, expected);
    }

    #[test]
    fn the_reason_shows_flags_as_country_codes_like_the_events() {
        let mut data = sample_status();
        if let Some(node) = &mut data.node {
            node.reason = Some("переключился с «🇪🇺 Тест» на «🇩🇪 Тест»".to_owned());
        }
        let text = status(plain(), &data, NOW, &TimeZone::UTC);
        assert!(
            text.contains("причина:      переключился с «EU Тест» на «DE Тест»"),
            "{text}"
        );
        assert!(!text.contains('🇪'), "{text}");
    }

    #[test]
    fn status_without_a_node_or_kill_switch() {
        let mut data = sample_status();
        data.mode = Mode::Proxy;
        data.kill_switch = None;
        data.node = None;
        data.subscriptions.clear();
        data.xray = XrayStatus {
            running: false,
            pid: None,
            restarts: 2,
            api_silent_secs: None,
            api_stuck: false,
        };
        let text = status(plain(), &data, NOW, &TimeZone::UTC);
        assert!(text.contains("режим:        прокси"));
        assert!(!text.contains("kill switch"));
        assert!(text.contains("xray:         не запущен"));
        assert!(text.contains("не выбран: узлов пока нет"));
        assert!(text.contains("подписок нет"));
    }

    #[test]
    fn status_shows_pin_restarts_and_subscription_trouble() {
        let mut data = sample_status();
        data.xray.restarts = 2;
        if let Some(node) = &mut data.node {
            node.pinned = true;
        }
        let mut sub = subscription();
        sub.last_error = Some("панель ответила 403".to_owned());
        sub.updating = true;
        sub.title = None;
        sub.expire = Some(0);
        sub.total_bytes = Some(0);
        sub.updated_at = None;
        data.subscriptions = vec![sub];
        let text = status(plain(), &data, NOW, &TimeZone::UTC);
        assert!(text.contains("работает (pid 4127), перезапусков: 2"));
        assert!(text.contains("закреплён вручную (вернуть автоматику: raycat use auto)"));
        assert!(text.contains("ошибка:       панель ответила 403"));
        assert!(text.contains("идёт обновление"));
        assert!(text.contains("срок:         бессрочно"));
        assert!(text.contains("3.0 МиБ (без ограничения)"));
        assert!(text.contains("обновлена:    ещё не получена"));
    }

    #[test]
    fn a_stuck_xray_is_shown_instead_of_working() {
        let mut data = sample_status();
        data.xray.api_stuck = true;
        data.xray.api_silent_secs = Some(120);
        data.tunnel = Tunnel::XrayStuck;
        let text = status(plain(), &data, NOW, &TimeZone::UTC);
        assert!(text.contains("не отвечает (120 с) (pid 4127)"));
        assert!(!text.contains("работает"));
    }

    #[test]
    fn expiry_and_traffic_warn_before_they_hurt() {
        let on = Term::new(true, None);
        let utc = &TimeZone::UTC;
        assert!(expiry(on, NOW + 2 * 3_600, NOW, utc).contains("\x1b[93m"));
        assert!(expiry(on, NOW + 2 * 3_600, NOW, utc).contains("осталось 2 ч"));
        assert!(expiry(on, NOW + 30 * DAY, NOW, utc).starts_with("до "));
        assert!(expiry(on, NOW - DAY, NOW, utc).contains("\x1b[91mистёк"));
        assert_eq!(expiry(plain(), 0, NOW, utc), "бессрочно");
        assert!(traffic(on, 94, Some(100)).contains("\x1b[93m"));
        assert!(traffic(on, 95, Some(100)).contains("\x1b[91m"));
        assert!(!traffic(on, 10, Some(100)).contains('\x1b'));
        assert_eq!(traffic(plain(), 0, None), "0 Б");
    }

    #[test]
    fn the_traffic_thresholds_are_the_same_everywhere() {
        assert_eq!(traffic_tone(0), Tone::Plain);
        assert_eq!(traffic_tone(79), Tone::Plain);
        assert_eq!(traffic_tone(80), Tone::Yellow);
        assert_eq!(traffic_tone(94), Tone::Yellow);
        assert_eq!(traffic_tone(95), Tone::Red);
        assert_eq!(traffic_tone(100), Tone::Red);
        assert_eq!(traffic_tone(250), Tone::Red);
    }

    #[test]
    fn the_short_expiry_keeps_the_day_month_and_the_largest_unit() {
        let utc = &TimeZone::UTC;
        let date: String = format_date(NOW + 40 * DAY, utc).chars().take(5).collect();
        assert_eq!(
            expiry_short(NOW + 40 * DAY, NOW, utc),
            (format!("до {date} · 40 дн"), Tone::Plain)
        );
        let soon: String = format_date(NOW + 5 * 3_600 + 180, utc)
            .chars()
            .take(5)
            .collect();
        assert_eq!(
            expiry_short(NOW + 5 * 3_600 + 180, NOW, utc),
            (format!("до {soon} · 5 ч"), Tone::Yellow)
        );
        assert_eq!(expiry_short(0, NOW, utc).0, "бессрочно");
    }

    #[test]
    fn relative_times_read_naturally() {
        assert_eq!(ago(NOW, NOW - 3), "только что");
        assert_eq!(ago(NOW, NOW - 330), "5 мин 30 с назад");
        assert_eq!(ago(NOW, NOW - 5 * DAY), "5 дн назад");
        assert_eq!(ago(NOW, NOW - 5 * DAY - 3 * 3_600), "5 дн 3 ч назад");
        assert_eq!(ahead(NOW, NOW + 7_200), "через 2 ч");
        assert_eq!(ahead(NOW, NOW - 1), "скоро");
    }

    #[test]
    fn speed_is_written_in_the_largest_unit_from_a_tenth() {
        assert_eq!(speed_text(0), "0");
        assert_eq!(speed_text(1), "1.0 бит/с");
        assert_eq!(speed_text(99), "99.0 бит/с");
        assert_eq!(speed_text(100), "0.1 Кбит/с");
        assert_eq!(speed_text(99_900), "99.9 Кбит/с");
        assert_eq!(speed_text(300_000), "0.3 Мбит/с");
        assert_eq!(speed_text(5_200_000), "5.2 Мбит/с");
        assert_eq!(speed_text(5_250_000), "5.3 Мбит/с");
        assert_eq!(speed_text(1_500_000_000), "1.5 Гбит/с");
    }

    #[test]
    fn status_has_no_escape_codes_without_color() {
        let utc = &TimeZone::UTC;
        assert!(!status(plain(), &sample_status(), NOW, utc).contains('\x1b'));
        assert!(status(Term::new(true, None), &sample_status(), NOW, utc).contains('\x1b'));
    }

    #[test]
    fn provider_text_cannot_steer_the_terminal() {
        let mut data = sample_status();
        data.subscriptions[0].title =
            Some("\x1b]0;взлом\x07Мой https://sub.example.com/SECRET1234".to_owned());
        data.subscriptions[0].last_error =
            Some("a\x1b[2Jb https://sub.example.com/SECRET5678".to_owned());
        data.subscriptions[0].announce =
            Some("акция https://sub.example.com/SECRET9999\x1b[31m".to_owned());
        if let Some(node) = &mut data.node {
            node.name = "NL\x1b[31m".to_owned();
        }
        let text = status(plain(), &data, NOW, &TimeZone::UTC);
        assert!(!text.contains('\x1b'));
        assert!(!text.contains('\x07'));
        assert!(!text.contains("SECRET1234"), "{text}");
        assert!(!text.contains("SECRET5678"), "{text}");
        assert!(!text.contains("SECRET9999"), "{text}");
        assert!(text.contains("<ссылка скрыта>"), "{text}");
    }

    #[test]
    fn nodes_list_the_alive_ones_and_the_selected_by_default() {
        let mut data = sample_nodes();
        data.nodes[0].pinned = true;
        let text = nodes(plain(), &data, false);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "    Подписка  Узел  Статус  Задержка  Сбои  Трафик                Ошибка"
        );
        assert_eq!(
            lines[1],
            "►*  main      NL-1  ● жив      31 мс     0  ↑10.0 КиБ ↓200.0 КиБ"
        );
        assert_eq!(
            lines[2],
            "    main      DE-2  ● жив      31 мс     0  ↑10.0 КиБ ↓200.0 КиБ"
        );
        assert_eq!(
            lines[3],
            "► выбран  * закреплён  ● жив  ○ не проверен  × не отвечает"
        );
        assert_eq!(
            lines[4],
            "Закрепить узел: raycat use <подписка>/<узел>, например: raycat use main/NL-1"
        );
        assert_eq!(lines[5], "Скрыто узлов: 2 (все: raycat nodes --all)");
        assert!(!text.contains("US-3"));
    }

    #[test]
    fn all_shows_dead_and_unchecked_nodes_too() {
        let text = nodes(plain(), &sample_nodes(), true);
        assert!(text.contains("US-3  × не отвечает"), "{text}");
        assert!(text.contains("FI-4  ○ не проверен"));
        assert!(!text.contains("Скрыто"));
        let selected = text.lines().nth(1).unwrap();
        assert!(selected.starts_with("►  main"), "{selected:?}");
    }

    #[test]
    fn the_error_column_shows_the_last_error_when_it_fits() {
        let mut data = sample_nodes();
        data.nodes[2].last_error = Some("тайм-аут".to_owned());
        let text = nodes(Term::new(false, Some(200)), &data, true);
        assert!(text.lines().next().unwrap().ends_with("Ошибка"), "{text}");
        assert!(text.contains("US-3  × не отвечает"));
        assert!(text.contains("тайм-аут"));
        assert!(nodes(plain(), &data, true).contains("тайм-аут"));
    }

    #[test]
    fn the_error_column_goes_first_when_the_width_runs_out() {
        let mut data = sample_nodes();
        data.nodes[2].last_error = Some("тайм-аут".to_owned());
        // Без колонки «Ошибка» таблица занимает 70 ячеек, с ней — 94 (причина по-русски).
        let narrow = nodes(Term::new(false, Some(79)), &data, true);
        assert!(!narrow.contains("Ошибка"), "{narrow}");
        assert!(!narrow.contains("тайм-аут"), "{narrow}");
        assert!(!narrow.contains('…'), "{narrow}");
        let wide = nodes(Term::new(false, Some(94)), &data, true);
        assert!(wide.contains("Ошибка"), "{wide}");
        assert!(wide.contains("тайм-аут"), "{wide}");
    }

    #[test]
    fn the_table_shows_the_reason_not_the_raw_error() {
        let mut data = sample_nodes();
        data.nodes[2].last_error = Some(
            "the outbound node-007-main is dead: GET request failed: context deadline exceeded"
                .to_owned(),
        );
        let text = nodes(plain(), &data, true);
        assert!(text.contains("не отвечает (тайм-аут)"), "{text}");
        assert!(!text.contains("outbound"), "{text}");
    }

    #[test]
    fn latency_colors_follow_the_thresholds() {
        assert_eq!(latency_tone(None), Tone::Plain);
        assert_eq!(latency_tone(Some(LATENCY_FAST_MS - 1)), Tone::Green);
        assert_eq!(latency_tone(Some(LATENCY_FAST_MS)), Tone::Yellow);
        assert_eq!(latency_tone(Some(LATENCY_SLOW_MS - 1)), Tone::Yellow);
        assert_eq!(latency_tone(Some(LATENCY_SLOW_MS)), Tone::Red);
        let mut data = sample_nodes();
        data.nodes[0].latency_ms = Some(99);
        data.nodes[1].latency_ms = Some(1000);
        let text = nodes(Term::new(true, None), &data, false);
        assert!(text.contains("\x1b[92m99 мс\x1b[0m"), "{text}");
        assert!(text.contains("\x1b[91m1000 мс\x1b[0m"), "{text}");
        assert!(!nodes(plain(), &data, false).contains('\x1b'));
    }

    #[test]
    fn the_pin_hint_gives_an_example_only_with_a_live_node() {
        let mut data = sample_nodes();
        for node in &mut data.nodes {
            node.status = NodeStatus::Dead;
        }
        let text = nodes(plain(), &data, false);
        assert_eq!(
            text.lines().nth(3),
            Some("Закрепить узел: raycat use <подписка>/<узел>")
        );
    }

    #[test]
    fn a_pinnable_name_with_spaces_is_quoted_in_the_hint() {
        let mut data = sample_nodes();
        data.nodes[0].id = "main/Германия 1".to_owned();
        let text = nodes(plain(), &data, false);
        assert!(
            text.contains("например: raycat use \"main/Германия 1\""),
            "{text}"
        );
    }

    #[test]
    fn a_selected_dead_node_is_still_listed() {
        let mut data = sample_nodes();
        data.nodes[0].status = NodeStatus::Dead;
        data.nodes[1].status = NodeStatus::Dead;
        let text = nodes(plain(), &data, false);
        assert!(text.contains("NL-1"));
        assert!(!text.contains("DE-2"));
    }

    #[test]
    fn nodes_explain_an_empty_list() {
        let empty = Nodes {
            selected: None,
            nodes: Vec::new(),
        };
        assert!(nodes(plain(), &empty, false).contains("Узлов нет"));
        let mut dead = sample_nodes();
        for node in &mut dead.nodes {
            node.status = NodeStatus::Dead;
            node.selected = false;
        }
        let text = nodes(plain(), &dead, false);
        assert!(text.contains("Живых узлов нет (всего: 4)"));
        assert!(text.contains("--all"));
    }

    #[test]
    fn a_narrow_terminal_cuts_names_with_an_ellipsis() {
        let mut data = sample_nodes();
        data.nodes[0].name = "Германия, Франкфурт, очень длинное имя узла".to_owned();
        let text = nodes(Term::new(false, Some(80)), &data, false);
        for line in text.lines().take(3) {
            assert!(crate::term::display_width(line) <= 80, "{line:?}");
        }
        assert!(!text.contains("Ошибка"), "{text}");
        assert!(text.contains("Германия, Франкфурт,…"), "{text}");
    }

    #[test]
    fn updates_show_a_mark_per_subscription() {
        let data = Updates {
            results: vec![
                UpdateResult {
                    subscription: "main".to_owned(),
                    ok: true,
                    message: "узлов: 12".to_owned(),
                    nodes: Some(12),
                },
                UpdateResult {
                    subscription: "backup".to_owned(),
                    ok: false,
                    message: "панель ответила 403".to_owned(),
                    nodes: None,
                },
            ],
        };
        assert_eq!(
            updates(plain(), &data),
            "√ main: узлов: 12\n× backup: панель ответила 403"
        );
        assert_eq!(failed(&data), 1);
        assert_eq!(
            updates(
                plain(),
                &Updates {
                    results: Vec::new()
                }
            ),
            "Подписок для обновления нет"
        );
    }

    #[test]
    fn every_event_has_a_line_with_the_time() {
        let at = NOW;
        let line = |event: &Event| event_line(plain(), at, at, &TimeZone::UTC, event);
        assert_eq!(
            line(&Event::Hello {
                version: "0.1.0".to_owned()
            }),
            "12:00:00  подключено к демону, версия 0.1.0"
        );
        assert_eq!(
            line(&Event::NodeChanged {
                from: Some("main/NL-1".to_owned()),
                to: None,
                reason: "сбой".to_owned()
            }),
            "12:00:00  узел: main/NL-1 → —: сбой"
        );
        assert!(line(&Event::Pin { node: None }).ends_with("закрепление снято"));
        assert!(
            line(&Event::Pin {
                node: Some("main/NL-1".to_owned())
            })
            .ends_with("закреплён узел main/NL-1")
        );
        assert!(
            line(&Event::SubscriptionUpdated {
                subscription: "main".to_owned(),
                nodes: 3
            })
            .ends_with("подписка «main» обновлена, узлов: 3")
        );
        assert!(
            line(&Event::SubscriptionFailed {
                subscription: "main".to_owned(),
                error: "403".to_owned()
            })
            .ends_with("подписка «main»: 403")
        );
        assert!(
            line(&Event::Xray {
                state: XrayState::Exited,
                message: "код 1".to_owned()
            })
            .ends_with("xray завершился: код 1")
        );
        assert!(
            line(&Event::Warning {
                level: "warn".to_owned(),
                message: "медленно".to_owned()
            })
            .ends_with("WARN: медленно")
        );
    }

    #[test]
    fn event_colors_follow_severity() {
        let on = Term::new(true, None);
        let failed = event_line(
            on,
            NOW,
            NOW,
            &TimeZone::UTC,
            &Event::SubscriptionFailed {
                subscription: "a".to_owned(),
                error: "x".to_owned(),
            },
        );
        assert!(failed.contains("\x1b[91m"));
        let error = event_line(
            on,
            NOW,
            NOW,
            &TimeZone::UTC,
            &Event::Warning {
                level: "error".to_owned(),
                message: "x".to_owned(),
            },
        );
        assert!(error.contains("\x1b[91m"));
    }

    #[test]
    fn event_text_is_sanitized() {
        let line = event_line(
            plain(),
            NOW,
            NOW,
            &TimeZone::UTC,
            &Event::Warning {
                level: "warn".to_owned(),
                message: "a\x1b[2Jb".to_owned(),
            },
        );
        assert!(!line.contains('\x1b'));
    }

    #[test]
    fn event_text_normalizes_flags_in_the_whole_line() {
        let event = Event::NodeChanged {
            from: Some("main/DE Германия 1".to_owned()),
            to: Some("main/🇳🇱 Нидерланды 2".to_owned()),
            reason: "закреплён вручную: «🇳🇱 Нидерланды 2»".to_owned(),
        };
        let (_, text) = event_text(&event, NameStyle::Country);
        assert_eq!(
            text,
            "узел: main/DE Германия 1 → main/NL Нидерланды 2: закреплён вручную: «NL Нидерланды 2»"
        );
        let (_, kept) = event_text(&event, NameStyle::AsIs);
        assert!(kept.contains("🇳🇱 Нидерланды 2"));
    }

    #[test]
    fn the_marker_shows_the_current_and_the_pinned_node() {
        let mut current = node("NL-1", NodeStatus::Alive, true);
        assert_eq!(node_marker(&current).0, "►");
        current.pinned = true;
        assert_eq!(node_marker(&current).0, "►*");
        let mut pinned = node("DE-2", NodeStatus::Alive, false);
        pinned.pinned = true;
        assert_eq!(node_marker(&pinned).0, "*");
        assert_eq!(node_marker(&node("FI-5", NodeStatus::Alive, false)).0, "");
    }
}
