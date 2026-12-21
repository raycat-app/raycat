//! Каркас экрана: шапка с состоянием туннеля, строка вкладок, баннер связи, строка
//! состояния и строка клавиш, окна поверх экрана. Содержимое вкладок — в `pages`.

use jiff::tz::TimeZone;
use ratatui::Frame;
use ratatui::crossterm::event::KeyCode;
use ratatui::style::Style;
use raycat_proto::{SubscriptionStatus, XrayStatus};

use super::app::{
    ACTIONS, APPS, App, ExcludeDialog, Focus, Hit, InputMode, Link, ListKind, SettingsState, Tab,
    Target, action_label, app_label, platform_label, platform_options, rule_items,
};
use super::canvas::{Canvas, GAP, Palette, Seg, fit, wrap};
use super::pages;
use crate::render;
use crate::term::{Tone, display_width};
use crate::util::{format_bytes, format_date, local_zone};

/// Полная строка вкладок занимает ровно 56 ячеек; на меньшей ширине последняя
/// вкладка обрезалась бы, поэтому лучше честно сказать «Мало места».
const MIN_WIDTH: usize = 56;
const MIN_HEIGHT: usize = 12;
/// Сколько строк может занять сообщение в строке состояния.
const STATUS_LINES: usize = 3;
const BANNER_LINES: usize = 3;
const BANNER_HINT_LINES: usize = 2;
pub(super) const BAR_CELLS: usize = 10;
/// Скорость ниже этого значения бит/с показывается как «—».
const MIN_SPEED: u64 = 1_000;
/// Строки, которые всегда остаются телу вкладки.
pub(super) const BODY_MIN: usize = 3;
/// Шапка и строка вкладок вверху экрана.
const HEAD_ROWS: usize = 2;
/// Окно не шире этого числа ячеек, даже на широком экране.
const POPUP_MAX: usize = 96;
/// Ширина колонки клавиш в справке.
const KEY_COLUMN: usize = 12;
const SEPARATOR: &str = " · ";

const HELP: [(&str, &str); 21] = [
    ("1–5  Tab", "вкладки; Shift+Tab и ← → — перелистывание"),
    ("↑ ↓  j k", "выбор строки, прокрутка"),
    ("PgUp PgDn", "страница вверх и вниз"),
    ("Home End", "в начало и в конец (g G)"),
    (
        "Enter",
        "подробности узла или подписки; на «Узлах» Enter и Tab переключают фокус; на «Настройках» — изменить строку",
    ),
    (
        "p",
        "закрепить выбранный узел (на вкладке «Узлы» — и двойной клик)",
    ),
    ("a", "вернуть автоматический выбор узла"),
    (
        "u  m  [ ]",
        "обновить подписки (на «Подписках» — выбранную); m — маски, [ ] — порядок подписок",
    ),
    (
        "n  e  d",
        "на «Подписках»: добавить, изменить или удалить подписку; на «Узлах» d — скрыть мёртвые",
    ),
    (
        "s",
        "фильтр по подписке (вкладка «Узлы»); на «Обзоре» — тест скорости",
    ),
    ("o", "сортировка узлов: задержка, имя, подписка, статус"),
    (
        "h",
        "скрытые узлы: маски через запятую, * — любая часть имени",
    ),
    ("t", "тест скорости через выбранный узел (Esc — отменить)"),
    (
        "x",
        "исключить узел из автовыбора маской или снять исключение",
    ),
    ("e", "скрыть или показать исключённые узлы (вкладка «Узлы»)"),
    ("/", "поиск по узлам (Enter — применить, Esc — сбросить)"),
    ("w", "в журнале — только предупреждения и ошибки"),
    ("r", "на «Настройках» — повторить загрузку после ошибки"),
    (
        "Esc",
        "сбросить фильтры вкладки, закрыть подробности; на верхнем уровне — выход",
    ),
    ("?", "эта справка"),
    ("q  Ctrl+C", "выйти"),
];

pub(super) fn draw(frame: &mut Frame<'_>, app: &mut App, palette: Palette) {
    draw_at(frame, app, palette, local_zone());
}

pub(super) fn draw_at(frame: &mut Frame<'_>, app: &mut App, palette: Palette, zone: &TimeZone) {
    app.hits.clear();
    let mut canvas = Canvas::new(frame.buffer_mut(), palette);
    compose(&mut canvas, app, zone);
}

fn compose(canvas: &mut Canvas<'_>, app: &mut App, zone: &TimeZone) {
    if canvas.width < MIN_WIDTH || canvas.height < MIN_HEIGHT {
        app.too_small = true;
        let need = format!("{MIN_WIDTH}×{MIN_HEIGHT}");
        let full = format!(
            "Мало места: {}×{}, нужно {need}",
            canvas.width, canvas.height
        );
        let text = if display_width(&full) <= canvas.width {
            full
        } else {
            need
        };
        canvas.line(0, 0, vec![Seg::new(text, Tone::Yellow, 0)]);
        return;
    }
    app.too_small = false;
    tabs(canvas, app);
    let status = status_rows(app, canvas.width);
    // Строки состояния и строка клавиш внизу; тело вкладки занимает всё между шапкой и ними.
    let bottom_rows = status.len() + 1;
    let room = canvas.height.saturating_sub(bottom_rows + BODY_MIN);
    let mut y = HEAD_ROWS;
    y += banner(canvas, app, y, room.saturating_sub(y));
    canvas.set_dim(matches!(app.link, Link::Down { .. }));
    header(canvas, app);

    let end = canvas.height.saturating_sub(bottom_rows);
    if y < end {
        match app.tab {
            Tab::Overview => pages::overview(canvas, app, y, end, zone),
            Tab::Nodes => pages::nodes(canvas, app, y, end),
            Tab::Subscriptions => pages::subscriptions(canvas, app, y, end, zone),
            Tab::Journal => pages::journal(canvas, app, y, end, zone),
            Tab::Settings => pages::settings(canvas, app, y, end),
        }
    }
    canvas.set_dim(false);
    bottom(canvas, app, status);
    overlay(canvas, app);
}

/// Вкладки во второй строке; каждая — область нажатия. Активная — акцентом с
/// подчёркиванием, остальные серые.
fn tabs(canvas: &mut Canvas<'_>, app: &mut App) {
    let mut x = 0;
    for (index, tab) in Tab::ALL.iter().enumerate() {
        let number = index + 1;
        let title = tab.title();
        let label = format!("{number} {title}");
        let label_width = display_width(&label);
        // Поле в одну ячейку с каждой стороны: по нему тоже можно щёлкнуть.
        let width = label_width + 2;
        if *tab == app.tab {
            let style = canvas.active_tab();
            canvas.put_style(x + 1, 1, &label, label_width, style);
        } else {
            canvas.put(x + 1, 1, &label, label_width, Tone::Dim);
        }
        app.hits.push(Hit::new(x, 1, width, Target::Tab(*tab)));
        x += width + 1;
    }
}

/// Шапка в первой строке: название акцентом и состояние туннеля цветом, справа серым
/// режим, killswitch и время работы. Текущий узел здесь не показывается.
fn header(canvas: &mut Canvas<'_>, app: &App) {
    let name = " raycat";
    let name_width = display_width(name);
    let style = canvas.accent();
    canvas.put_style(0, 0, name, name_width, style);
    let state = tunnel_seg(app);
    let state_width = display_width(&state.text);
    let left = name_width + GAP;
    let style = canvas.state(state.tone);
    canvas.put_style(left, 0, &state.text, state_width, style);
    let left_end = left + state_width;
    let room = canvas.width.saturating_sub(left_end + GAP + 1);
    let right = header_right(app, room);
    let right_width = segs_width(&right);
    // Справа поле в одну ячейку, как слева у названия.
    if right_width > 0 && left_end + GAP + right_width < canvas.width {
        canvas.chain(
            0,
            canvas.width - right_width - 1,
            SEPARATOR,
            right,
            canvas.width - 1,
        );
    }
}

fn segs_width(segs: &[Seg]) -> usize {
    segs.iter()
        .map(|seg| display_width(&seg.text))
        .sum::<usize>()
        + display_width(SEPARATOR) * segs.len().saturating_sub(1)
}

/// Серая часть шапки: режим, выключатель и время работы. Выключенный killswitch —
/// жёлтый: это риск, а не второстепенная подпись. Что не помещается, уходит первым.
fn header_right(app: &App, room: usize) -> Vec<Seg> {
    let Some(status) = &app.status else {
        return Vec::new();
    };
    let mut segs = vec![Seg::new(render::mode_name(status.mode), Tone::Dim, 0)];
    if let Some(on) = status.kill_switch {
        let (state, tone) = if on {
            ("вкл", Tone::Dim)
        } else {
            ("выкл", Tone::Yellow)
        };
        segs.push(Seg::new(format!("killswitch {state}"), tone, 1));
    }
    let uptime = status.uptime_secs + app.now.saturating_sub(app.status_at);
    segs.push(Seg::new(render::span(uptime), Tone::Dim, 2));
    fit(segs, room, display_width(SEPARATOR))
}

fn banner(canvas: &mut Canvas<'_>, app: &App, y0: usize, limit: usize) -> usize {
    let lines: Vec<Vec<Seg>> = match &app.link {
        Link::Up | Link::Connecting => Vec::new(),
        Link::Down {
            reason,
            hint,
            retry_at,
        } => {
            let text = format!("демон недоступен: {reason}");
            let mut lines: Vec<Vec<Seg>> = wrap(&text, canvas.width, BANNER_LINES)
                .into_iter()
                .map(|line| vec![Seg::new(line, Tone::Red, 0)])
                .collect();
            if let Some(hint) = hint {
                let hint_lines = wrap(hint, canvas.width, BANNER_HINT_LINES);
                lines.extend(
                    hint_lines
                        .into_iter()
                        .map(|line| vec![Seg::new(line, Tone::Plain, 0)]),
                );
            }
            let wait = retry_at.saturating_sub(app.now);
            let retry = if wait == 0 {
                "повторное подключение…".to_owned()
            } else {
                format!("повторное подключение через {wait} с")
            };
            lines.push(vec![Seg::new(retry, Tone::Dim, 0)]);
            lines
        }
    };
    let count = lines.len().min(limit);
    for (row, segs) in lines.into_iter().take(count).enumerate() {
        canvas.line(y0 + row, 0, segs);
    }
    count
}

/// Состояние туннеля: по нему видно, идёт ли трафик через VPN. Связь с демоном — отдельно,
/// без неё состояния туннеля нет.
pub(super) fn tunnel_seg(app: &App) -> Seg {
    match (&app.link, &app.status) {
        (Link::Down { .. }, _) => Seg::new("● нет связи с демоном", Tone::Red, 0),
        (Link::Connecting, _) | (Link::Up, None) => Seg::new("● подключение…", Tone::Yellow, 0),
        (Link::Up, Some(status)) => {
            let text = render::tunnel_text(status.tunnel, status.mode, status.kill_switch);
            Seg::new(text.headline, text.tone, 0)
        }
    }
}

/// Пояснение к состоянию туннеля, когда живых узлов нет.
pub(super) fn tunnel_hint(app: &App) -> Option<&'static str> {
    let status = app
        .status
        .as_ref()
        .filter(|_| matches!(app.link, Link::Up))?;
    render::tunnel_text(status.tunnel, status.mode, status.kill_switch).hint
}

/// Перезапуски xray; состояние самого процесса и API показывает `tunnel_seg`.
pub(super) fn xray_segs(xray: &XrayStatus) -> Vec<Seg> {
    let mut segs = Vec::new();
    if xray.restarts > 0 {
        let text = format!("xray перезапускался: {}", xray.restarts);
        segs.push(Seg::new(text, Tone::Yellow, 1));
    }
    segs
}

/// Без данных задержка тусклая, иначе цвет по порогам из `render`.
pub(super) fn delay_tone(latency: Option<u64>) -> Tone {
    if latency.is_none() {
        Tone::Dim
    } else {
        render::latency_tone(latency)
    }
}

/// Приём и отдача; в каждую сторону ниже 1 Кбит/с показывается «—».
pub(super) fn speed_label(down: u64, up: u64) -> String {
    format!("↓ {} ↑ {}", speed_part(down), speed_part(up))
}

pub(super) fn speed_part(bits: u64) -> String {
    if bits < MIN_SPEED {
        "—".to_owned()
    } else {
        render::speed_text(bits)
    }
}

/// Трафик подписки: процент и объёмы. Без лимита остаётся только объём. Полоски здесь нет:
/// одним цветом тонкая линия выглядит заполненной при любом проценте, а двумя цветами
/// её рисует `Canvas::gauge` там, где для неё есть колонка.
pub(super) fn traffic_seg(used: u64, total: Option<u64>) -> Seg {
    let Some(total) = total.filter(|total| *total > 0) else {
        let (text, tone) = render::traffic_text(used, total);
        return Seg::new(text, tone, 1);
    };
    let percent = u128::from(used) * 100 / u128::from(total);
    let tone = render::traffic_tone(percent);
    let (used, total) = (format_bytes(used), format_bytes(total));
    let text = format!("{percent}% · {used} из {total}");
    Seg::new(text, tone, 1)
}

/// Срок подписки прошёл. Бессрочная подписка (срок 0) не истекает.
pub(super) fn is_expired(sub: &SubscriptionStatus, now: u64) -> bool {
    sub.expire
        .is_some_and(|expire| expire != 0 && expire <= now)
}

/// Состояние подписки одним словом; ошибка уходит в отдельную вкладку. Для истёкшей
/// подписки дата идёт здесь, поэтому отдельный кусок «срок» на обзоре её не повторяет.
pub(super) fn sub_phrase(sub: &SubscriptionStatus, now: u64, zone: &TimeZone) -> (String, Tone) {
    // Заглушка провайдера называет причину: «истекла 25.10.2026», «лимит устройств».
    if let Some(note) = &sub.note {
        return (note.clone(), Tone::Red);
    }
    if sub.last_error.is_some() {
        return ("ошибка".to_owned(), Tone::Red);
    }
    if is_expired(sub, now) {
        let date = sub
            .expire
            .map_or_else(String::new, |expire| format_date(expire, zone));
        return (format!("истекла {date}"), Tone::Red);
    }
    if let (Some(used), Some(total)) = (sub.used_bytes, sub.total_bytes)
        && total > 0
        && used >= total
    {
        return ("трафик исчерпан".to_owned(), Tone::Red);
    }
    if sub.updating {
        return ("обновляется".to_owned(), Tone::Yellow);
    }
    if sub.updated_at.is_none() {
        return ("ещё не получена".to_owned(), Tone::Yellow);
    }
    ("работает".to_owned(), Tone::Green)
}

/// Состояние подписки на обзоре: истёкшая подписка показывает дату без года, остальное как в
/// `sub_phrase`. Полная дата остаётся на вкладке «Подписки».
pub(super) fn brief_phrase(sub: &SubscriptionStatus, now: u64, zone: &TimeZone) -> (String, Tone) {
    if is_expired(sub, now) {
        let day_month: String = sub
            .expire
            .map_or_else(String::new, |expire| format_date(expire, zone))
            .chars()
            .take(5)
            .collect();
        return (format!("истекла {day_month}"), Tone::Red);
    }
    sub_phrase(sub, now, zone)
}

const SUBSCRIPTION_HINTS: [(&str, u8); 10] = [
    ("↑↓ выбор", 1),
    ("u обновить", 1),
    ("m маски", 1),
    ("n добавить", 2),
    ("e изменить", 2),
    ("d удалить", 3),
    ("[ ] приоритет", 2),
    ("Enter ошибка", 2),
    ("? справка", 0),
    ("q выход", 0),
];

/// Подсказки «клавиша описание»: клавиша в плашке, описание обычным текстом.
fn normal_hints(app: &App) -> Vec<Seg> {
    let wide_nodes = app.screen_width >= super::app::NODE_SPLIT;
    let items: &[(&str, u8)] = match app.tab {
        Tab::Overview => &[
            ("u обновить", 1),
            ("s скорость", 2),
            ("a автовыбор", 3),
            ("2 узлы", 2),
            ("? справка", 0),
            ("q выход", 0),
        ],
        Tab::Nodes if app.details => &[
            ("Esc назад", 0),
            ("↑↓ прокрутка", 1),
            ("p закрепить", 1),
            ("t скорость", 1),
            ("? справка", 0),
            ("q выход", 0),
        ],
        Tab::Nodes if wide_nodes && app.focus == Focus::Details => &[
            ("↑↓ прокрутка", 1),
            ("Tab таблица", 2),
            ("Esc таблица", 0),
            ("p закрепить", 1),
            ("t скорость", 1),
            ("? справка", 0),
            ("q выход", 0),
        ],
        Tab::Nodes if wide_nodes => &[
            ("↑↓ выбор", 1),
            ("Tab подробности", 2),
            ("p закрепить", 1),
            ("t скорость", 2),
            ("d мёртвые", 3),
            ("s подписка", 4),
            ("o сортировка", 4),
            ("h скрытые", 4),
            ("x исключить", 3),
            ("e исключённые", 4),
            ("/ поиск", 3),
            ("? справка", 0),
            ("q выход", 0),
        ],
        Tab::Nodes => &[
            ("↑↓ выбор", 1),
            ("Enter подробности", 2),
            ("p закрепить", 1),
            ("t скорость", 2),
            ("d мёртвые", 3),
            ("s подписка", 4),
            ("o сортировка", 4),
            ("h скрытые", 4),
            ("x исключить", 3),
            ("e исключённые", 4),
            ("/ поиск", 3),
            ("? справка", 0),
            ("q выход", 0),
        ],
        Tab::Subscriptions if app.details => &[
            ("↑↓ прокрутка", 1),
            ("Esc закрыть", 0),
            ("u обновить", 1),
            ("m маски", 1),
            ("? справка", 0),
            ("q выход", 0),
        ],
        Tab::Subscriptions => &SUBSCRIPTION_HINTS,
        Tab::Journal => &[
            ("↑↓ листать", 1),
            ("w предупреждения", 2),
            ("End к концу", 3),
            ("? справка", 0),
            ("q выход", 0),
        ],
        Tab::Settings if matches!(app.settings_state, SettingsState::Failed(_)) => &[
            ("↑↓ выбор", 1),
            ("r повторить", 0),
            ("? справка", 0),
            ("q выход", 0),
        ],
        Tab::Settings => &[
            ("↑↓ выбор", 1),
            ("Enter изменить", 1),
            ("Пробел переключить", 2),
            ("? справка", 0),
            ("q выход", 0),
        ],
    };
    items
        .iter()
        .map(|(text, priority)| Seg::new(*text, Tone::Dim, *priority))
        .collect()
}

/// Ширина подсказки: клавиша и подпись через пробел.
fn hint_width(key: &str, desc: &str) -> usize {
    let label = if desc.is_empty() {
        0
    } else {
        1 + display_width(desc)
    };
    display_width(key) + label
}

/// Какие подсказки помещаются в ширину: обязательные всегда, остальные по приоритету.
fn keep_hints(items: &[(&str, &str, u8)], width: usize) -> Vec<bool> {
    let sep = display_width(SEPARATOR);
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&index| items[index].2);
    let mut keep = vec![false; items.len()];
    // Поля по одной ячейке у краёв строки.
    let mut used = 2;
    for (count, index) in order.into_iter().enumerate() {
        let (key, desc, priority) = items[index];
        let need = hint_width(key, desc) + if count > 0 { sep } else { 0 };
        if priority > 0 && used + need > width {
            break;
        }
        used += need;
        keep[index] = true;
    }
    keep
}

/// Клавиша, которую нажимает плашка. Стрелки и пары клавиш плашкой не нажимаются.
fn key_code(key: &str) -> Option<KeyCode> {
    match key {
        "Enter" => Some(KeyCode::Enter),
        "Esc" => Some(KeyCode::Esc),
        "End" => Some(KeyCode::End),
        "Пробел" => Some(KeyCode::Char(' ')),
        _ => {
            let mut chars = key.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some(KeyCode::Char(c)),
                _ => None,
            }
        }
    }
}

/// Строка клавиш: клавиша ярким жирным, подпись серым, между подсказками серая точка.
/// Клик по подсказке работает как клавиша; пока открыто поле ввода, подсказки не нажимаются.
fn keys_line(canvas: &mut Canvas<'_>, app: &mut App, y: usize, hints: &[Seg]) {
    let items: Vec<(&str, &str, u8)> = hints
        .iter()
        .map(|seg| {
            let (key, desc) = seg.text.split_once(' ').unwrap_or((seg.text.as_str(), ""));
            (key, desc, seg.priority)
        })
        .collect();
    let keep = keep_hints(&items, canvas.width);
    let style = canvas.key_style();
    let sep = display_width(SEPARATOR);
    // Справка и выход прижаты к правому краю; остальные подсказки идут слева по порядку.
    let kept: Vec<usize> = (0..items.len()).filter(|&index| keep[index]).collect();
    let (right, left): (Vec<usize>, Vec<usize>) = kept
        .into_iter()
        .partition(|&index| matches!(items[index].0, "?" | "q"));
    let mut x = 1;
    for (count, index) in left.into_iter().enumerate() {
        if count > 0 {
            canvas.put(x, y, SEPARATOR, sep, Tone::Dim);
            x += sep;
        }
        x = draw_hint(canvas, app, x, y, items[index], style);
    }
    let right_width = right
        .iter()
        .map(|&index| hint_width(items[index].0, items[index].1))
        .sum::<usize>()
        + sep * right.len().saturating_sub(1);
    let mut x = canvas.width.saturating_sub(right_width + 1).max(x + sep);
    for (count, index) in right.into_iter().enumerate() {
        if count > 0 {
            canvas.put(x, y, SEPARATOR, sep, Tone::Dim);
            x += sep;
        }
        x = draw_hint(canvas, app, x, y, items[index], style);
    }
}

/// Одна подсказка: клавиша и подпись серым. Возвращает x после неё. Клик по подсказке
/// выполняет клавишу, если окно не открыто.
fn draw_hint(
    canvas: &mut Canvas<'_>,
    app: &mut App,
    x: usize,
    y: usize,
    (key, desc, _): (&str, &str, u8),
    style: Style,
) -> usize {
    let key_width = display_width(key);
    canvas.put_style(x, y, key, key_width, style);
    let mut next = x + key_width;
    if !desc.is_empty() {
        let text = format!(" {desc}");
        let room = canvas.width.saturating_sub(next);
        canvas.put(next, y, &text, room, Tone::Dim);
        next += display_width(&text);
    }
    if app.input == InputMode::Normal
        && let Some(code) = key_code(key)
    {
        app.hits.push(Hit::new(x, y, next - x, Target::Key(code)));
    }
    next
}

fn filter_hint(app: &App, width: usize) -> Vec<Seg> {
    let field = app.filters.text.display(width.saturating_sub(2));
    vec![
        Seg::new(format!("/{field}"), Tone::Bold, 0),
        Seg::new("Enter — применить, Esc — сбросить фильтры", Tone::Dim, 1),
    ]
}

/// Варианты маски диалога исключения: выбранный отмечен стрелкой.
fn exclude_options(dialog: &ExcludeDialog) -> String {
    dialog
        .choices
        .iter()
        .enumerate()
        .map(|(index, mask)| {
            let mark = if index == dialog.selected { "►" } else { " " };
            let number = index + 1;
            format!("{mark}{number} «{mask}»")
        })
        .collect::<Vec<_>>()
        .join("   ")
}

/// Итог диалога исключения в одну строку окна.
fn exclude_summary(app: &App, dialog: &ExcludeDialog) -> String {
    if dialog.remove {
        let mask = dialog.choices.first().map_or("", String::as_str);
        format!(
            "Снять маску «{mask}»: вернётся узлов: {}",
            app.affected(&dialog.subscription, mask)
        )
    } else {
        let choice = dialog
            .choices
            .get(dialog.selected)
            .map_or("", String::as_str);
        format!(
            "Исключить «{}» маской «{choice}»: затронет узлов: {}",
            dialog.node,
            app.affected(&dialog.subscription, choice)
        )
    }
}

/// Строки состояния над подсказками. Сообщение переносится по словам, но не больше
/// `STATUS_LINES` строк; пустая строка состояния не даёт ни одной строки.
fn status_rows(app: &App, width: usize) -> Vec<Seg> {
    status_text(app).map_or_else(Vec::new, |(text, tone)| {
        wrap(&text, width, STATUS_LINES)
            .into_iter()
            .map(|line| Seg::new(line, tone, 0))
            .collect()
    })
}

/// Текст строки состояния и его тон; `None`, когда показывать нечего.
fn status_text(app: &App) -> Option<(String, Tone)> {
    if app.saving.is_some() {
        return Some(("* Сохраняю настройки…".to_owned(), Tone::Green));
    }
    if let Some(run) = &app.update {
        let target = run.target.as_deref().map_or_else(
            || "всех подписок".to_owned(),
            |name| format!("подписки «{name}»"),
        );
        let text = format!(
            "* Обновление {target}… {} с",
            app.now.saturating_sub(run.since)
        );
        return Some((text, Tone::Green));
    }
    if let Some(run) = &app.speed {
        let progress = match &run.progress {
            Some(progress) if progress.run == 0 => "узел применяется".to_owned(),
            Some(progress) => format!(
                "замер {} из {}, {}%",
                progress.run, progress.runs, progress.percent
            ),
            None => format!("{} с", app.now.saturating_sub(run.since)),
        };
        let text = format!(
            "* Тест скорости через «{}»: {progress} · Esc — отменить",
            run.target
        );
        return Some((text, Tone::Green));
    }
    app.notice
        .as_ref()
        .map(|notice| (notice.text.clone(), notice.tone))
}

/// Строки состояния над строкой клавиш; поле фильтра заменяет клавиши.
fn bottom(canvas: &mut Canvas<'_>, app: &mut App, status: Vec<Seg>) {
    let hints_y = canvas.height.saturating_sub(1);
    let top = hints_y.saturating_sub(status.len());
    for (row, seg) in status.into_iter().enumerate() {
        canvas.line(top + row, 0, vec![seg]);
    }
    if app.input == InputMode::Filter {
        let hint = filter_hint(app, canvas.width);
        canvas.line(hints_y, 0, hint);
    } else {
        let hints = normal_hints(app);
        keys_line(canvas, app, hints_y, &hints);
    }
}

/// Окно поверх экрана: одновременно открыто не больше одного. Нарисовано последним, чтобы
/// его кнопки были единственными областями нажатия.
fn overlay(canvas: &mut Canvas<'_>, app: &mut App) {
    if app.input == InputMode::Help {
        help_popup(canvas, app);
    } else if app.confirm.is_some() {
        confirm_popup(canvas, app);
    } else if app.exclude.is_some() {
        exclude_popup(canvas, app);
    } else if app.input == InputMode::Masks {
        masks_popup(canvas, app);
    } else if app.sub_edit.is_some() {
        sub_popup(canvas, app);
    } else if app.sub_form.is_some() {
        sub_form_popup(canvas, app);
    } else if app.input == InputMode::Rules {
        rules_popup(canvas, app);
    } else if app.rule_form.is_some() {
        rule_form_popup(canvas, app);
    }
}

/// Ширина окна: почти весь экран, но не шире `POPUP_MAX`.
fn popup_width(canvas: &Canvas<'_>) -> usize {
    canvas.width.saturating_sub(4).min(POPUP_MAX)
}

/// Ширина текста внутри окна: рамка и отступ по две ячейки с каждой стороны.
fn popup_text(canvas: &Canvas<'_>) -> usize {
    popup_width(canvas).saturating_sub(4)
}

/// Переносит текст по словам в строки окна одного тона.
fn wrapped(text: &str, width: usize, tone: Tone) -> Vec<(String, Tone)> {
    wrap(text, width, usize::MAX)
        .into_iter()
        .map(|line| (line, tone))
        .collect()
}

/// Окно по центру поверх экрана. Очищает свою область, рисует рамку акцентом, строки и
/// кнопки-плашки. Кнопки становятся областями нажатия, остальной экран нажатий не принимает.
fn popup(
    canvas: &mut Canvas<'_>,
    app: &mut App,
    heading: &str,
    lines: &[(String, Tone)],
    buttons: &[(&str, Target)],
) {
    app.hits.clear();
    let width = popup_width(canvas);
    let button_rows = if buttons.is_empty() { 0 } else { 2 };
    let height = (lines.len() + button_rows + 3).min(canvas.height);
    let x = (canvas.width - width) / 2;
    let y = (canvas.height - height) / 2;
    canvas.clear_rect(x, y, width, height);
    canvas.scrim(x, y, width, height);
    let border = canvas.active_frame();
    let title = vec![Seg::new(heading, Tone::Header, 0)];
    let mut inner = canvas.boxed(x, y, width, height, title, border);
    // Сверху пустая строка: текст не прилипает к рамке окна.
    for (row, (text, tone)) in lines.iter().enumerate() {
        inner.line(row + 1, 0, vec![Seg::new(text.as_str(), *tone, 0)]);
    }
    let style = inner.accent();
    let row = lines.len() + 2;
    let mut at = 0;
    for (label, target) in buttons {
        let text_width = display_width(label);
        inner.put_style(at, row, label, text_width, style);
        app.hits
            .push(Hit::new(x + 2 + at, y + 1 + row, text_width, *target));
        at += text_width + 2 * GAP;
    }
}

enum HelpLine {
    Entry { keys: Option<String>, text: String },
    Note(String),
}

fn help_popup(canvas: &mut Canvas<'_>, app: &mut App) {
    let text_width = popup_text(canvas).saturating_sub(KEY_COLUMN);
    let mut body: Vec<HelpLine> = Vec::new();
    for (keys, text) in HELP {
        for (index, part) in wrap(text, text_width, usize::MAX).into_iter().enumerate() {
            body.push(HelpLine::Entry {
                keys: (index == 0).then(|| keys.to_owned()),
                text: part,
            });
        }
    }
    body.push(HelpLine::Note(String::new()));
    body.push(HelpLine::Note("► выбран   * закреплён вручную".to_owned()));
    let width = popup_width(canvas);
    let needed = body.len().saturating_add(3);
    let height = needed
        .min(canvas.height.saturating_sub(4))
        .max(6)
        .min(canvas.height);
    let x = (canvas.width - width) / 2;
    let y = (canvas.height - height) / 2;
    app.hits.clear();
    canvas.clear_rect(x, y, width, height);
    canvas.scrim(x, y, width, height);
    let title = vec![Seg::new("raycat tui: клавиши", Tone::Header, 0)];
    let border = canvas.active_frame();
    let mut inner = canvas.boxed(x, y, width, height, title, border);
    // Последняя строка окна — подсказка; остальное прокручивается.
    let rows = inner.height.saturating_sub(1).max(1);
    app.help_page = rows;
    app.help_offset = app.help_offset.min(body.len().saturating_sub(rows));
    let key_style = inner.key_style();
    let inner_width = inner.width;
    for (row, line) in body.iter().skip(app.help_offset).take(rows).enumerate() {
        match line {
            HelpLine::Entry { keys, text } => {
                if let Some(keys) = keys {
                    inner.put_style(0, row, keys, display_width(keys), key_style);
                }
                inner.put(
                    KEY_COLUMN,
                    row,
                    text,
                    inner_width.saturating_sub(KEY_COLUMN),
                    Tone::Plain,
                );
            }
            HelpLine::Note(text) => inner.put(0, row, text, inner_width, Tone::Dim),
        }
    }
    let remaining = body
        .len()
        .saturating_sub(rows.saturating_add(app.help_offset));
    let footer = if remaining > 0 {
        format!("Esc закрыть · ещё {remaining} строк · ↑↓ PgUp PgDn")
    } else {
        "Esc закрыть · ↑↓ PgUp PgDn".to_owned()
    };
    inner.line(rows, 0, vec![Seg::new(footer, Tone::Dim, 0)]);
}

fn confirm_popup(canvas: &mut Canvas<'_>, app: &mut App) {
    let Some(question) = app.confirm.as_ref().map(|confirm| confirm.question.clone()) else {
        return;
    };
    let lines = wrapped(&question, popup_text(canvas), Tone::Plain);
    let buttons = [
        ("[Enter] Подтвердить", Target::ConfirmYes),
        ("[Esc] Отмена", Target::ConfirmNo),
    ];
    popup(canvas, app, "Подтверждение", &lines, &buttons);
}

fn exclude_popup(canvas: &mut Canvas<'_>, app: &mut App) {
    let Some(dialog) = app.exclude.as_ref() else {
        return;
    };
    let heading = if dialog.remove {
        "Снять исключение"
    } else {
        "Исключить узел"
    };
    let mut lines = wrapped(
        &exclude_summary(app, dialog),
        popup_text(canvas),
        Tone::Plain,
    );
    lines.push((String::new(), Tone::Plain));
    lines.push((exclude_options(dialog), Tone::Bold));
    let buttons = [
        ("[Enter] Проверить и сохранить", Target::Key(KeyCode::Enter)),
        ("[Esc] Отмена", Target::Key(KeyCode::Esc)),
    ];
    popup(canvas, app, heading, &lines, &buttons);
}

fn masks_popup(canvas: &mut Canvas<'_>, app: &mut App) {
    let mut lines = wrapped(
        "Через запятую, * — любая часть имени. Скрытые узлы не попадают в таблицу.",
        popup_text(canvas),
        Tone::Dim,
    );
    lines.push((String::new(), Tone::Plain));
    let field = app
        .mask_edit
        .display(popup_text(canvas).saturating_sub("скрыть: ".len()));
    lines.push((format!("скрыть: {field}"), Tone::Bold));
    let buttons = [
        ("[Enter] Применить", Target::Key(KeyCode::Enter)),
        ("[Esc] Отмена", Target::Key(KeyCode::Esc)),
    ];
    popup(canvas, app, "Скрытые узлы", &lines, &buttons);
}

fn sub_popup(canvas: &mut Canvas<'_>, app: &mut App) {
    let Some(edit) = app.sub_edit.as_ref() else {
        return;
    };
    let heading = format!("Маски подписки «{}»", edit.subscription);
    let affected = app.sub_affected(&edit.subscription, edit.kind, edit.text.text());
    let lists = ListKind::ALL
        .iter()
        .map(|kind| {
            let mark = if edit.dirty(*kind) { "*" } else { "" };
            let name = format!("{}{mark}", kind.key());
            if *kind == edit.kind {
                format!("[{name}]")
            } else {
                name
            }
        })
        .collect::<Vec<_>>()
        .join("  ");
    let mark = if edit.dirty(edit.kind) { " *" } else { "" };
    let mut lines = vec![
        (format!("Список: {}{mark}", edit.kind.title()), Tone::Plain),
        (format!("{lists} · Tab — другой список"), Tone::Dim),
        (String::new(), Tone::Plain),
        (edit.text.display(popup_text(canvas)), Tone::Bold),
    ];
    let note = format!("через запятую, * — любая часть имени · затронет узлов: {affected}");
    lines.extend(wrapped(&note, popup_text(canvas), Tone::Dim));
    let buttons = [
        ("[Enter] Проверить и сохранить", Target::Key(KeyCode::Enter)),
        ("[Esc] Отмена", Target::Key(KeyCode::Esc)),
    ];
    popup(canvas, app, &heading, &lines, &buttons);
}

fn form_marker(focused: bool) -> &'static str {
    if focused { "► " } else { "  " }
}

fn field_tone(focused: bool) -> Tone {
    if focused { Tone::Bold } else { Tone::Plain }
}

fn choices_line(label: &str, options: &[(&str, bool)]) -> String {
    let text = options
        .iter()
        .map(|(name, selected)| {
            if *selected {
                format!("[{name}]")
            } else {
                (*name).to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("  ");
    format!("{label}: {text}")
}

fn sub_form_popup(canvas: &mut Canvas<'_>, app: &mut App) {
    let Some(form) = app.sub_form.as_ref() else {
        return;
    };
    let heading = form.editing.as_ref().map_or_else(
        || "Новая подписка".to_owned(),
        |name| format!("Подписка «{name}»"),
    );
    let text_width = popup_text(canvas);
    let room = text_width.saturating_sub(9).max(4);
    let name = form.name.display(room);
    let url = form.url.display_masked(room);
    let app_index = form.app.min(APPS.len() - 1);
    let current_app = APPS[app_index];
    let apps: Vec<(&str, bool)> = APPS
        .iter()
        .enumerate()
        .map(|(index, name)| (app_label(name), index == app_index))
        .collect();
    let platforms = platform_options(current_app);
    let platform_options = platforms
        .iter()
        .enumerate()
        .map(|(index, name)| (platform_label(name), index == form.platform))
        .collect::<Vec<_>>();
    let url_hint = if form.editing.is_some() {
        "Ссылка: пусто — оставить прежнюю"
    } else {
        "Ссылка подписки хранится в файле и на экране скрыта"
    };
    let mut lines = vec![
        (
            format!("{}Имя: {name}", form_marker(form.focus == 0)),
            field_tone(form.focus == 0),
        ),
        (
            format!("{}Ссылка: {url}", form_marker(form.focus == 1)),
            field_tone(form.focus == 1),
        ),
        (
            choices_line(
                &format!("{}Приложение", form_marker(form.focus == 2)),
                &apps,
            ),
            field_tone(form.focus == 2),
        ),
        (
            choices_line(
                &format!("{}Платформа", form_marker(form.focus == 3)),
                &platform_options,
            ),
            field_tone(form.focus == 3),
        ),
        (String::new(), Tone::Plain),
        (url_hint.to_owned(), Tone::Dim),
    ];
    if let Some(error) = &form.error {
        lines.push((String::new(), Tone::Plain));
        lines.extend(wrapped(error, text_width, Tone::Red));
    }
    let buttons = [
        ("[Enter] Сохранить", Target::Key(KeyCode::Enter)),
        ("[Esc] Отмена", Target::Key(KeyCode::Esc)),
    ];
    popup(canvas, app, &heading, &lines, &buttons);
}

fn rule_form_popup(canvas: &mut Canvas<'_>, app: &mut App) {
    let Some(form) = app.rule_form.as_ref() else {
        return;
    };
    let heading = match form.editing {
        Some(index) => format!("Правило {}", index + 1),
        None => "Новое правило".to_owned(),
    };
    let text_width = popup_text(canvas);
    let room = text_width.saturating_sub(14).max(4);
    let domains = form.domains.display(room);
    let ips = form.ips.display(room);
    let actions: Vec<(&str, bool)> = ACTIONS
        .iter()
        .enumerate()
        .map(|(index, name)| (action_label(name), index == form.action))
        .collect();
    let mut lines = vec![
        (
            choices_line(
                &format!("{}Действие", form_marker(form.focus == 0)),
                &actions,
            ),
            field_tone(form.focus == 0),
        ),
        (
            format!("{}Домены: {domains}", form_marker(form.focus == 1)),
            field_tone(form.focus == 1),
        ),
        (
            format!("{}Подсети: {ips}", form_marker(form.focus == 2)),
            field_tone(form.focus == 2),
        ),
        (String::new(), Tone::Plain),
        (
            "Домены и подсети через запятую; * — любая часть имени".to_owned(),
            Tone::Dim,
        ),
    ];
    if let Some(error) = &form.error {
        lines.push((String::new(), Tone::Plain));
        lines.extend(wrapped(error, text_width, Tone::Red));
    }
    let buttons = [
        ("[Enter] Сохранить", Target::Key(KeyCode::Enter)),
        ("[Esc] Отмена", Target::Key(KeyCode::Esc)),
    ];
    popup(canvas, app, &heading, &lines, &buttons);
}

fn rules_popup(canvas: &mut Canvas<'_>, app: &mut App) {
    app.hits.clear();
    let width = popup_width(canvas);
    let height = canvas
        .height
        .saturating_sub(4)
        .clamp(8, 24)
        .min(canvas.height);
    let x = (canvas.width - width) / 2;
    let y = (canvas.height - height) / 2;
    canvas.clear_rect(x, y, width, height);
    canvas.scrim(x, y, width, height);
    let title = vec![Seg::new("Правила маршрутизации", Tone::Header, 0)];
    let border = canvas.active_frame();
    let mut inner = canvas.boxed(x, y, width, height, title, border);
    let inner_width = inner.width;
    let body_rows = inner.height.saturating_sub(1).max(1);
    let footer_row = inner.height.saturating_sub(1);
    app.rules_rows = body_rows;
    let rules = app.rules.as_ref().map(|rules| rules.rules.clone());
    let error = app.rules_error.clone();
    let loading = app.rules_loading;
    match (loading, error, rules) {
        (true, _, _) => {
            inner.put(0, 0, "Загрузка правил…", inner_width, Tone::Dim);
        }
        (false, Some(error), _) => {
            for (row, line) in wrap(&error, inner_width, body_rows).into_iter().enumerate() {
                inner.put(0, row, &line, inner_width, Tone::Red);
            }
            if body_rows > 2 {
                inner.put(
                    0,
                    body_rows - 1,
                    "r — повторить загрузку",
                    inner_width,
                    Tone::Yellow,
                );
            }
        }
        (false, None, Some(rules)) if !rules.is_empty() => {
            app.rules_cursor = app.rules_cursor.min(rules.len() - 1);
            if app.rules_cursor < app.rules_offset {
                app.rules_offset = app.rules_cursor;
            } else if app.rules_cursor >= app.rules_offset + body_rows {
                app.rules_offset = app.rules_cursor + 1 - body_rows;
            }
            app.rules_offset = app.rules_offset.min(rules.len().saturating_sub(body_rows));
            for (row, (index, rule)) in rules
                .iter()
                .enumerate()
                .skip(app.rules_offset)
                .take(body_rows)
                .enumerate()
            {
                let selected = index == app.rules_cursor;
                let text = format!(
                    "{}. {} · {}",
                    index + 1,
                    action_label(&rule.action),
                    rule_items(rule)
                );
                if selected {
                    inner.fill(row, inner.selected());
                    let style = inner.selected_style(Tone::Plain);
                    inner.put_style(0, row, &text, inner_width, style);
                } else {
                    inner.put(0, row, &text, inner_width, Tone::Plain);
                }
            }
        }
        (false, None, Some(_)) => {
            inner.put(
                0,
                0,
                "Своих правил нет. Нажмите a, чтобы добавить.",
                inner_width,
                Tone::Dim,
            );
        }
        (false, None, None) => {
            inner.put(
                0,
                0,
                "Правила ещё не загружены. Нажмите r.",
                inner_width,
                Tone::Dim,
            );
        }
    }
    if footer_row >= body_rows {
        inner.line(
            footer_row,
            0,
            vec![Seg::new(
                "a добавить · Enter изменить · d удалить · [ ] порядок · Esc закрыть",
                Tone::Dim,
                0,
            )],
        );
    }
}

/// Заголовок подписок в таблице и подсказках; нужен и вкладкам. У активной панели
/// заголовок акцентный, у неактивной — обычный жирный, как у остальных панелей.
pub(super) fn subscription_title(selected: usize, count: usize, focused: bool) -> Vec<Seg> {
    let position = if count == 0 {
        "0".to_owned()
    } else {
        format!("{}/{}", selected.saturating_add(1).min(count), count)
    };
    let tone = if focused { Tone::Header } else { Tone::Bold };
    vec![
        Seg::new("Подписки", tone, 0),
        Seg::new(position, Tone::Dim, 2),
    ]
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::{Buffer, Cell};
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::style::{Color, Modifier};
    use raycat_proto::{
        CurrentNode, Event, Mode, Node, NodeCheck, NodeStatus, Nodes, SettingItem, SettingValue,
        SettingsView, Status, Tunnel, XHTTP_PROVIDER,
    };

    use super::super::app::{
        Confirm, ConfirmKind, Edit, Effect, InputMode, LineEdit, Msg, Setting, Snapshot, Tab,
    };
    use super::super::canvas::{Colors, PANEL_GAP};
    use super::*;

    const NOW: u64 = 1_790_596_800;
    const DAY: u64 = 86_400;

    fn node(name: &str, status: NodeStatus) -> Node {
        Node {
            id: format!("main/{name}"),
            subscription: "main".to_owned(),
            name: name.to_owned(),
            tag: "node-001".to_owned(),
            status,
            latency_ms: (status == NodeStatus::Alive).then_some(31),
            speed_bps: None,
            speed_at: None,
            failures: 0,
            alive_for_secs: None,
            last_error: None,
            selected: false,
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

    fn sample_nodes() -> Vec<Node> {
        let mut first = node("NL-1", NodeStatus::Alive);
        first.selected = true;
        first.pinned = true;
        let mut second = node("DE-2", NodeStatus::Alive);
        second.latency_ms = Some(45);
        let mut dead = node("US-3", NodeStatus::Dead);
        dead.failures = 3;
        dead.last_error = Some("тайм-аут".to_owned());
        vec![first, second, dead]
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
                pinned: true,
                reason: Some("выбран лучший живой узел".to_owned()),
            }),
            subscriptions: vec![SubscriptionStatus {
                name: "main".to_owned(),
                url: "https://sub.example.com/…1234".to_owned(),
                title: Some("Мой VPN".to_owned()),
                used_bytes: Some(3 * 1024 * 1024),
                total_bytes: Some(100 * 1024 * 1024 * 1024),
                expire: Some(NOW + 40 * DAY),
                nodes: 3,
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
            }],
        }
    }

    fn app_with(status: Status, nodes: Vec<Node>) -> App {
        let mut app = App::new(NOW);
        app.apply(snapshot_at(status, nodes, Instant::now()));
        app
    }

    fn snapshot_at(status: Status, nodes: Vec<Node>, at: Instant) -> Msg {
        Msg::Snapshot(Box::new(Snapshot {
            status,
            nodes: Nodes {
                selected: None,
                nodes,
            },
            at,
        }))
    }

    fn sample_app() -> App {
        let mut app = app_with(sample_status(), sample_nodes());
        app.apply(Msg::Event(Event::Hello {
            version: "0.1.0".to_owned(),
        }));
        app
    }

    fn rows(buffer: &Buffer) -> Vec<String> {
        let area = buffer.area;
        (0..area.height)
            .map(|y| {
                let mut line = String::new();
                let mut x = 0;
                while x < area.width {
                    let symbol = buffer[(x, y)].symbol();
                    line.push_str(symbol);
                    x += u16::try_from(display_width(symbol).max(1)).unwrap_or(1);
                }
                line.trim_end().to_owned()
            })
            .collect()
    }

    fn any_cell(buffer: &Buffer, test: impl Fn(&Cell) -> bool) -> bool {
        let area = buffer.area;
        (0..area.height).any(|y| (0..area.width).any(|x| test(&buffer[(x, y)])))
    }

    fn paint(app: &mut App, width: u16, height: u16, color: bool) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let palette = if color {
                    Palette::new(Colors::Ansi256)
                } else {
                    Palette::new(Colors::None)
                };
                draw_at(frame, app, palette, &TimeZone::UTC);
            })
            .unwrap();
        terminal
    }

    fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        rows(paint(app, width, height, false).backend().buffer())
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn on_nodes(app: &mut App) {
        press(app, KeyCode::Char('2'));
    }

    fn has_line(lines: &[String], text: &str) -> bool {
        lines.iter().any(|line| line.contains(text))
    }

    #[test]
    fn the_tab_row_names_every_tab_and_is_clickable() {
        let mut app = sample_app();
        let lines = screen(&mut app, 100, 30);
        for word in ["1 Обзор", "2 Узлы", "3 Подписки", "4 Журнал", "5 Настройки"]
        {
            assert!(lines[1].contains(word), "{word}: {:?}", lines[1]);
        }
        assert!(
            app.hits
                .iter()
                .any(|hit| hit.target == Target::Tab(Tab::Journal))
        );
    }

    #[test]
    fn the_full_tab_row_starts_at_56_columns_and_44_is_honestly_too_narrow() {
        let mut app = sample_app();
        let narrow = screen(&mut app, 44, 12);
        assert_eq!(narrow[0], "Мало места: 44×12, нужно 56×12");
        assert!(
            app.hits.is_empty(),
            "на экране «Мало места» нажимать нечего"
        );

        let labels = ["1 Обзор", "2 Узлы", "3 Подписки", "4 Журнал", "5 Настройки"];
        let lines = screen(&mut app, 56, 12);
        for label in labels {
            assert!(lines[1].contains(label), "{label}: {:?}", lines[1]);
        }
        assert!(display_width(&lines[1]) <= 56, "{:?}", lines[1]);
        for (index, tab) in Tab::ALL.iter().enumerate() {
            assert!(
                app.hit_at(Target::Tab(*tab)).is_some(),
                "вкладка {} без области нажатия",
                index + 1
            );
            app.handle_key(KeyEvent::new(
                KeyCode::Char(char::from(b'1' + u8::try_from(index).unwrap())),
                KeyModifiers::NONE,
            ));
            assert_eq!(app.tab, *tab);
            let lines = screen(&mut app, 56, 12);
            for label in labels {
                assert!(lines[1].contains(label), "{label}: {:?}", lines[1]);
            }
        }
    }

    #[test]
    fn a_disabled_killswitch_is_yellow_and_keeps_a_risk_line_on_the_overview() {
        let mut app = sample_app();
        if let Some(status) = &mut app.status {
            status.kill_switch = Some(false);
        }
        let terminal = paint(&mut app, 80, 24, true);
        let buffer = terminal.backend().buffer();
        let lines = rows(buffer);
        assert!(lines[0].contains("killswitch выкл"), "{lines:?}");
        let header_at = lines[0].find("killswitch выкл").unwrap();
        let header_x = u16::try_from(display_width(&lines[0][..header_at])).unwrap();
        assert_eq!(buffer[(header_x, 0)].style().fg, Some(Color::Indexed(222)));
        assert!(
            !buffer[(header_x, 0)]
                .style()
                .add_modifier
                .contains(Modifier::DIM)
        );

        let risk = lines
            .iter()
            .position(|line| line.contains("Killswitch выключен"))
            .expect("строка риска на обзоре");
        assert!(
            lines[risk].contains("при обрыве трафик пойдёт напрямую"),
            "{:?}",
            lines[risk]
        );
        assert_eq!(
            buffer[(0, u16::try_from(risk).unwrap())].style().fg,
            Some(Color::Indexed(222))
        );
        // Заголовок туннеля остаётся зелёным, но риск теперь виден отдельной строкой.
        assert!(has_line(&lines, "● VPN работает"), "{lines:?}");
    }

    #[test]
    fn the_settings_row_of_a_disabled_killswitch_is_yellow() {
        let mut app = sample_app();
        on_settings(&mut app);
        app.prefs_path = "/home/u/.config/raycat/tui.toml".to_owned();
        app.apply(Msg::Settings(Ok(SettingsView {
            items: vec![SettingItem {
                table: Some("mode".to_owned()),
                subscription: None,
                key: "kill_switch".to_owned(),
                value: SettingValue::Bool(false),
                source: "из файла".to_owned(),
            }],
        })));
        app.setting_cursor = Setting::KillSwitch.row();
        let terminal = paint(&mut app, 80, 24, true);
        let buffer = terminal.backend().buffer();
        let lines = rows(buffer);
        let row = lines
            .iter()
            .position(|line| line.contains("○ выкл"))
            .expect("строка killswitch в списке");
        let at = lines[row].find("○ выкл").unwrap();
        let x = u16::try_from(display_width(&lines[row][..at])).unwrap();
        assert_eq!(
            buffer[(x, u16::try_from(row).unwrap())].style().fg,
            Some(Color::Indexed(222))
        );
    }

    #[test]
    fn the_overview_shows_the_connection_the_subscriptions_and_the_buttons() {
        let mut app = sample_app();
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "● VPN работает"), "{lines:?}");
        assert!(has_line(&lines, "Подписки · 1"), "{lines:?}");
        assert!(!has_line(&lines, "[u] Обновить подписки"), "{lines:?}");
        assert!(has_line(&lines, "работает"), "{lines:?}");
        assert!(has_line(&lines, "[a] Автовыбор"), "{lines:?}");
        assert!(app.hits.iter().any(|hit| hit.target == Target::Autoselect));
    }

    #[test]
    fn the_tunnel_panel_draws_the_speed_graph_from_the_history() {
        let mut nodes = sample_nodes();
        nodes[0].uplink_bytes = Some(0);
        nodes[0].downlink_bytes = Some(0);
        let mut app = App::new(NOW);
        let base = Instant::now();
        app.apply(snapshot_at(sample_status(), nodes.clone(), base));
        nodes[0].downlink_bytes = Some(125_000);
        app.apply(snapshot_at(
            sample_status(),
            nodes,
            base + Duration::from_secs(1),
        ));
        assert_eq!(app.speeds.len(), 1);
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "↓ "), "{lines:?}");
        assert!(has_line(&lines, "Мбит/с"), "{lines:?}");
        // Один замер — правый столбец точек на всю высоту в обеих строках, у правого края
        // панели: новые замеры справа.
        let full = lines.iter().filter(|line| line.contains("⢸ │")).count();
        assert_eq!(full, 2, "{lines:?}");
    }

    #[test]
    fn the_latency_and_the_choice_sit_at_the_right_of_the_node_row() {
        let mut app = sample_app();
        let lines = screen(&mut app, 100, 30);
        let row = lines.iter().find(|line| line.contains("► NL-1")).unwrap();
        assert!(row.contains("31 мс · закреплён │"), "{lines:?}");
    }

    #[test]
    fn without_a_speed_the_tunnel_panel_shows_a_dash_and_no_graph() {
        let mut app = sample_app();
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "↓ —"), "{lines:?}");
        let graph = lines.iter().flat_map(|line| line.chars()).any(is_braille);
        assert!(!graph, "{lines:?}");
    }

    #[test]
    fn the_node_details_sit_beside_the_table_from_120_columns() {
        let mut app = sample_app();
        on_nodes(&mut app);
        let wide = screen(&mut app, 160, 30);
        assert!(has_line(&wide, "Узел · подробности"), "{wide:?}");
        assert!(has_line(&wide, "Протокол"), "{wide:?}");
        let narrow = screen(&mut app, 100, 30);
        assert!(!has_line(&narrow, "Узел · подробности"), "{narrow:?}");
    }

    #[test]
    fn enter_opens_the_node_window_on_a_narrow_screen_and_esc_closes_it() {
        let mut app = sample_app();
        on_nodes(&mut app);
        press(&mut app, KeyCode::Enter);
        let open = screen(&mut app, 100, 30);
        assert!(has_line(&open, "Узел · подробности"), "{open:?}");
        press(&mut app, KeyCode::Esc);
        let closed = screen(&mut app, 100, 30);
        assert!(!has_line(&closed, "Узел · подробности"), "{closed:?}");
    }

    #[test]
    fn the_nodes_tab_shows_the_reason_and_the_safe_names() {
        let mut nodes = sample_nodes();
        nodes[0].name = "🇩🇪 Германия".to_owned();
        let mut app = app_with(sample_status(), nodes);
        on_nodes(&mut app);
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "DE Германия"), "{lines:?}");
        assert!(has_line(&lines, "Причина"), "{lines:?}");
        assert!(has_line(&lines, "нет ответа"), "{lines:?}");
        assert!(app.hits.iter().any(|hit| hit.target == Target::NodeRow(0)));
    }

    #[test]
    fn a_selected_node_row_is_painted_to_the_panel_edges() {
        let mut app = sample_app();
        on_nodes(&mut app);
        let terminal = paint(&mut app, 100, 30, true);
        let buffer = terminal.backend().buffer();
        let lines = rows(buffer);
        let y = lines.iter().position(|line| line.contains("NL-1")).unwrap();
        for x in 1..99 {
            assert_eq!(
                buffer[(x, u16::try_from(y).unwrap())].bg,
                Color::Indexed(236),
                "ячейка {x}"
            );
        }
    }

    #[test]
    fn speed_below_one_kilobit_is_a_dash() {
        assert_eq!(speed_label(27, 23), "↓ — ↑ —");
        assert_eq!(speed_label(5_200_000, 300), "↓ 5.2 Мбит/с ↑ —");
    }

    #[test]
    fn without_a_daemon_the_banner_sits_under_the_tabs() {
        let mut app = App::new(NOW);
        let lines = screen(&mut app, 80, 20);
        assert!(lines[0].contains("● подключение…"), "{lines:?}");
        assert!(has_line(&lines, "данных от демона ещё нет"), "{lines:?}");
        assert!(lines.last().unwrap().contains("выход"));

        app.apply(Msg::Down {
            reason: "демон не запущен: сокета /run/raycat/raycat.sock нет".to_owned(),
            retry_in: Duration::from_secs(2),
        });
        let lines = screen(&mut app, 80, 20);
        assert!(lines[0].contains("● нет связи с демоном"), "{lines:?}");
        assert!(lines[1].contains("2 Узлы"), "{lines:?}");
        assert_eq!(
            lines[2],
            "демон недоступен: демон не запущен: сокета /run/raycat/raycat.sock нет"
        );
        assert_eq!(lines[3], "повторное подключение через 2 с");
    }

    #[test]
    fn a_lost_daemon_keeps_the_last_data_but_dims_it() {
        let mut app = sample_app();
        app.apply(Msg::Down {
            reason: "обрыв связи".to_owned(),
            retry_in: Duration::from_secs(1),
        });
        let terminal = paint(&mut app, 80, 24, false);
        let buffer = terminal.backend().buffer();
        let lines = rows(buffer);
        assert_eq!(lines[2], "демон недоступен: обрыв связи");
        assert_eq!(lines[3], "повторное подключение через 1 с");
        assert!(has_line(&lines, "NL-1"));
        let dimmed = |y: u16| buffer[(0, y)].style().add_modifier.contains(Modifier::DIM);
        assert!(!dimmed(1));
        assert!(dimmed(4));
    }

    #[test]
    fn a_lost_link_shows_in_the_header_in_red_without_a_plaque() {
        let mut app = sample_app();
        app.apply(Msg::Down {
            reason: "обрыв связи".to_owned(),
            retry_in: Duration::from_secs(1),
        });
        let terminal = paint(&mut app, 80, 24, true);
        let buffer = terminal.backend().buffer();
        let lines = rows(buffer);
        assert!(
            lines[0].starts_with(" raycat  ● нет связи с демоном"),
            "{lines:?}"
        );
        assert_eq!(buffer[(1, 0)].style().fg, Some(Color::Indexed(111)));
        assert_eq!(buffer[(9, 0)].symbol(), "●");
        assert_eq!(buffer[(9, 0)].style().fg, Some(Color::Indexed(210)));
        assert_eq!(buffer[(9, 0)].bg, Color::Reset);
    }

    #[test]
    fn the_active_tab_is_underlined_in_the_accent_and_the_others_are_grey() {
        let mut app = sample_app();
        on_nodes(&mut app);
        let terminal = paint(&mut app, 100, 30, true);
        let buffer = terminal.backend().buffer();
        let lines = rows(buffer);
        let x = |word: &str| {
            let at = lines[1].find(word).unwrap();
            u16::try_from(display_width(&lines[1][..at])).unwrap()
        };
        let active = buffer[(x("2 Узлы"), 1)].style();
        assert_eq!(active.fg, Some(Color::Indexed(111)));
        assert!(active.add_modifier.contains(Modifier::UNDERLINED));
        let other = buffer[(x("1 Обзор"), 1)].style();
        assert_eq!(other.fg, Some(Color::Indexed(248)));
        assert!(!other.add_modifier.contains(Modifier::UNDERLINED));
        let painted = |cell: &Cell| cell.bg != Color::Reset && cell.bg != Color::Indexed(236);
        assert!(!any_cell(buffer, painted));
    }

    #[test]
    fn a_long_reason_is_wrapped_over_a_few_lines() {
        let mut app = App::new(NOW);
        app.apply(Msg::Down {
            reason: "слово ".repeat(40),
            retry_in: Duration::from_secs(1),
        });
        let lines = screen(&mut app, 56, 20);
        assert!(lines[2].starts_with("демон недоступен: слово"));
        assert!(lines[3].starts_with("слово"));
        assert!(lines[4].ends_with('…'), "{:?}", lines[4]);
        assert_eq!(lines[5], "повторное подключение через 1 с");
    }

    #[test]
    fn the_smallest_supported_terminal_keeps_the_hints() {
        let mut app = sample_app();
        let lines = screen(&mut app, 56, 12);
        for line in &lines {
            assert!(display_width(line) <= 56, "{line:?}");
        }
        assert!(lines[1].contains("1 Обзор"));
        assert!(lines.last().unwrap().contains("справка"));
        assert!(lines.last().unwrap().contains("выход"));
    }

    #[test]
    fn a_terminal_below_the_minimum_says_its_size_and_the_needed_one() {
        let mut app = sample_app();
        let lines = screen(&mut app, 20, 5);
        assert_eq!(lines[0], "56×12");
        assert!(lines[1..].iter().all(String::is_empty));
        let lines = screen(&mut app, 80, 7);
        assert_eq!(lines[0], "Мало места: 80×7, нужно 56×12");
    }

    #[test]
    fn the_exit_and_help_hints_survive_every_width() {
        let mut app = sample_app();
        for width in 56..=80_u16 {
            let lines = screen(&mut app, width, 20);
            let last = lines.last().unwrap();
            assert!(
                last.contains("справка") && last.contains("выход"),
                "{width}: {last:?}"
            );
        }
    }

    #[test]
    fn help_is_a_window_over_the_screen_and_lists_the_new_keys() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('?'));
        let lines = screen(&mut app, 80, 40);
        let text = lines.join("\n");
        assert!(text.contains("raycat tui: клавиши"), "{text}");
        assert!(text.contains("2 Узлы"), "окно не закрывает экран: {text}");
        for word in ["Enter", "PgUp", "Shift+Tab", "Esc", "Ctrl+C", "закрепить"] {
            assert!(text.contains(word), "{word}: {text}");
        }
        assert!(text.contains("► выбран   * закреплён вручную"));
        let narrow = screen(&mut app, 56, 12);
        for line in &narrow {
            assert!(display_width(line) <= 56, "{line:?}");
        }
    }

    /// Щелчок левой кнопкой в клетку `(column, row)`, как его отдаёт терминал.
    fn click(app: &mut App, (column, row): (u16, u16)) -> Option<Effect> {
        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(mouse, Instant::now())
    }

    fn question(app: &mut App) {
        app.confirm = Some(Confirm {
            question: "xray перезапустится".to_owned(),
            kind: ConfirmKind::Edit(Edit {
                changes: Vec::new(),
                done: String::new(),
                row: None,
                warn: None,
            }),
        });
    }

    #[test]
    fn a_click_outside_the_question_window_cancels_it() {
        let mut app = sample_app();
        question(&mut app);
        screen(&mut app, 100, 24);
        assert!(click(&mut app, (0, 0)).is_none());
        assert!(app.confirm.is_none());
    }

    #[test]
    fn the_confirm_button_of_the_question_window_applies_the_change() {
        let mut app = sample_app();
        question(&mut app);
        screen(&mut app, 100, 24);
        let at = app.hit_at(Target::ConfirmYes).unwrap();
        assert!(matches!(click(&mut app, at), Some(Effect::Apply(_))));
    }

    #[test]
    fn the_cancel_button_of_the_exclusion_window_closes_it() {
        let mut app = sample_app();
        on_nodes(&mut app);
        press(&mut app, KeyCode::Char('x'));
        app.apply(Msg::Settings(Ok(SettingsView { items: Vec::new() })));
        screen(&mut app, 100, 30);
        assert!(app.exclude.is_some());
        let cancel = app.hit_at(Target::Key(KeyCode::Esc)).unwrap();
        click(&mut app, cancel);
        assert!(app.exclude.is_none());
    }

    #[test]
    fn the_masks_window_closes_by_its_button_and_by_a_click_outside() {
        let mut app = sample_app();
        on_nodes(&mut app);
        press(&mut app, KeyCode::Char('h'));
        screen(&mut app, 100, 30);
        let cancel = app.hit_at(Target::Key(KeyCode::Esc)).unwrap();
        click(&mut app, cancel);
        assert_eq!(app.input, InputMode::Normal);
        press(&mut app, KeyCode::Char('h'));
        screen(&mut app, 100, 30);
        click(&mut app, (0, 0));
        assert_eq!(app.input, InputMode::Normal);
    }

    #[test]
    fn the_filter_chips_in_the_nodes_panel_work_as_buttons() {
        let mut app = sample_app();
        on_nodes(&mut app);
        screen(&mut app, 100, 30);
        let at = app.hit_at(Target::DeadToggle).unwrap();
        click(&mut app, at);
        assert!(app.filters.hide_dead);
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "мёртвые скрыты"), "{lines:?}");
    }

    #[test]
    fn any_key_closes_the_help_window() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.input, InputMode::Normal);
    }

    #[test]
    fn progress_and_results_show_in_the_status_line() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('u'));
        app.set_now(NOW + 5);
        let lines = screen(&mut app, 80, 20);
        assert_eq!(lines[18], "* Обновление всех подписок… 5 с");
        app.apply(Msg::Updated(Err("демон не ответил вовремя".to_owned())));
        let lines = screen(&mut app, 80, 20);
        assert_eq!(
            lines[18],
            "Не удалось обновить подписки: демон не ответил вовремя"
        );
    }

    #[test]
    fn the_status_line_has_no_ready_word_when_idle() {
        let mut app = sample_app();
        let lines = screen(&mut app, 80, 20);
        assert!(!has_line(&lines, "готов"), "{lines:?}");
    }

    #[test]
    fn colors_follow_the_palette_and_vanish_without_it() {
        let mut app = sample_app();
        let colored = paint(&mut app, 80, 20, true);
        let has_color = |terminal: &Terminal<TestBackend>| {
            any_cell(terminal.backend().buffer(), |cell| {
                !matches!(cell.style().fg, None | Some(Color::Reset))
            })
        };
        assert!(has_color(&colored));
        let plain = paint(&mut app, 80, 20, false);
        assert!(!has_color(&plain));
    }

    #[test]
    fn latency_is_colored_by_its_thresholds() {
        assert_eq!(delay_tone(Some(31)), Tone::Green);
        assert_eq!(delay_tone(Some(499)), Tone::Green);
        assert_eq!(delay_tone(Some(500)), Tone::Yellow);
        assert_eq!(delay_tone(Some(999)), Tone::Yellow);
        assert_eq!(delay_tone(Some(1000)), Tone::Red);
        assert_eq!(delay_tone(None), Tone::Dim);
    }

    #[test]
    fn a_proxy_screen_has_no_kill_switch() {
        let mut status = sample_status();
        status.mode = Mode::Proxy;
        status.kill_switch = None;
        let mut app = app_with(status, sample_nodes());
        let lines = screen(&mut app, 80, 20);
        assert!(lines[0].contains("● VPN работает"), "{lines:?}");
        assert!(lines[0].contains("прокси"), "{lines:?}");
        assert!(!lines[0].contains("killswitch"), "{lines:?}");
    }

    #[test]
    fn a_warning_about_a_stopped_xray_and_kill_switch_is_loud() {
        let mut status = sample_status();
        status.xray = XrayStatus {
            running: false,
            pid: None,
            restarts: 3,
            api_silent_secs: None,
            api_stuck: false,
        };
        status.kill_switch = Some(false);
        status.tunnel = Tunnel::XrayDown;
        status.node = None;
        let mut app = app_with(status, Vec::new());
        let lines = screen(&mut app, 80, 20);
        assert!(lines[0].contains("● xray не запущен"), "{lines:?}");
        assert!(has_line(&lines, "узел не выбран"), "{lines:?}");

        let mut status = sample_status();
        status.xray.restarts = 2;
        let mut app = app_with(status, sample_nodes());
        let lines = screen(&mut app, 80, 20);
        assert!(lines[0].contains("● VPN работает"), "{lines:?}");
        assert!(has_line(&lines, "xray перезапускался: 2"), "{lines:?}");
    }

    #[test]
    fn a_stuck_xray_is_a_problem_in_the_header() {
        let mut status = sample_status();
        status.xray.api_stuck = true;
        status.xray.api_silent_secs = Some(120);
        status.tunnel = Tunnel::XrayStuck;
        let mut app = app_with(status, sample_nodes());
        let lines = screen(&mut app, 80, 20);
        assert!(lines[0].contains("● xray не отвечает"), "{lines:?}");
    }

    #[test]
    fn without_live_nodes_the_card_says_what_happens_to_the_traffic() {
        let mut status = sample_status();
        status.tunnel = Tunnel::NoLiveNodes;
        status.kill_switch = Some(true);
        let mut app = app_with(status, sample_nodes());
        let lines = screen(&mut app, 160, 30);
        assert!(has_line(&lines, "● нет живых узлов"), "{lines:?}");
        assert!(has_line(&lines, "мимо VPN он не уйдёт"), "{lines:?}");
    }

    #[test]
    fn checking_nodes_is_yellow_and_has_no_hint() {
        let mut status = sample_status();
        status.tunnel = Tunnel::Checking;
        let mut app = app_with(status, sample_nodes());
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "● проверяю узлы"), "{lines:?}");
        assert!(!has_line(&lines, "не уйдёт"), "{lines:?}");
    }

    #[test]
    fn a_two_line_error_shows_the_cause_in_red_and_the_hint_plain() {
        let mut app = App::new(NOW);
        app.apply(Msg::Down {
            reason: "raycat не запущен\nЗапустите службу: sudo systemctl start raycat".to_owned(),
            retry_in: Duration::from_secs(1),
        });
        let terminal = paint(&mut app, 80, 24, true);
        let buffer = terminal.backend().buffer();
        let lines = rows(buffer);
        assert_eq!(lines[2], "демон недоступен: raycat не запущен");
        assert_eq!(lines[3], "Запустите службу: sudo systemctl start raycat");
        assert_eq!(lines[4], "повторное подключение через 1 с");
        assert_eq!(buffer[(0, 2)].style().fg, Some(Color::Indexed(210)));
        assert_ne!(buffer[(0, 3)].style().fg, Some(Color::Indexed(210)));
    }

    #[test]
    fn a_flag_in_a_name_is_a_code_and_the_status_column_stays_aligned() {
        let mut nodes = sample_nodes();
        nodes[0].name = "🇩🇪 Германия".to_owned();
        let mut app = app_with(sample_status(), nodes);
        on_nodes(&mut app);
        let lines = screen(&mut app, 100, 30);
        let flagged = lines
            .iter()
            .find(|line| line.contains("DE Германия"))
            .unwrap();
        let plain = lines.iter().find(|line| line.contains("DE-2")).unwrap();
        let status_at = |line: &str| display_width(&line[..line.find("жив").unwrap()]);
        assert_eq!(status_at(flagged), status_at(plain));
    }

    #[test]
    fn provider_text_cannot_reach_the_terminal_as_control_codes() {
        let mut nodes = sample_nodes();
        nodes[0].name = "NL\x1b[31m-1".to_owned();
        nodes[2].last_error = Some("a\x1b]0;взлом\x07b".to_owned());
        let mut status = sample_status();
        status.subscriptions[0].title = Some("\x1b[2JМой".to_owned());
        status.subscriptions[0].last_error = Some("пан\x1b[1Aель".to_owned());
        if let Some(node) = &mut status.node {
            node.reason = Some("причина\x07".to_owned());
        }
        let mut app = app_with(status, nodes);
        app.apply(Msg::Event(Event::Warning {
            level: "warn".to_owned(),
            message: "x\x1b[2Jy".to_owned(),
        }));
        on_nodes(&mut app);
        let terminal = paint(&mut app, 120, 30, false);
        let buffer = terminal.backend().buffer();
        assert!(!any_cell(buffer, |cell| cell
            .symbol()
            .chars()
            .any(char::is_control)));
        let lines = rows(buffer);
        assert!(has_line(&lines, "NL [31m-1"), "{lines:?}");
    }

    #[test]
    fn frames_have_rounded_corners_on_the_subscriptions_tab() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('3'));
        let terminal = paint(&mut app, 80, 20, true);
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 2)].symbol(), "╭");
        assert_eq!(buffer[(79, 2)].symbol(), "╮");
        assert_eq!(buffer[(0, 2)].style().fg, Some(Color::Indexed(111)));
    }

    #[test]
    fn the_header_drops_its_right_part_first_when_narrow() {
        let mut app = sample_app();
        let wide = screen(&mut app, 100, 20);
        assert!(wide[0].contains("killswitch вкл"), "{wide:?}");
        assert!(wide[0].contains("шлюз"), "{wide:?}");
        // Время работы — самый низкий приоритет: на 56 столбцах уходит оно, а
        // killswitch остаётся видимым.
        if let Some(status) = &mut app.status {
            status.uptime_secs = 1_000_000;
        }
        let narrow = screen(&mut app, 56, 20);
        assert!(narrow[0].contains("killswitch вкл"), "{narrow:?}");
        assert!(!narrow[0].contains("дн"), "{narrow:?}");
    }

    fn text(value: &str) -> SettingValue {
        SettingValue::Text(value.to_owned())
    }

    fn setting_item(table: &str, key: &str, value: SettingValue, source: &str) -> SettingItem {
        SettingItem {
            table: Some(table.to_owned()),
            subscription: None,
            key: key.to_owned(),
            value,
            source: source.to_owned(),
        }
    }

    fn settings_view() -> SettingsView {
        SettingsView {
            items: vec![
                setting_item("routing", "ru_direct", SettingValue::Bool(true), "из файла"),
                setting_item(
                    "mode",
                    "kill_switch",
                    SettingValue::Bool(true),
                    "по умолчанию",
                ),
                setting_item("selection", "check_interval", text("30s"), "по умолчанию"),
                setting_item("selection", "switch_gain", text("150ms"), "по умолчанию"),
                setting_item("selection", "return_delay", text("5m"), "по умолчанию"),
                setting_item(
                    "selection",
                    "prefer_speed",
                    SettingValue::Bool(true),
                    "по умолчанию",
                ),
                setting_item("selection", "speed_ttl", text("6h"), "по умолчанию"),
                setting_item("selection", "failures", SettingValue::Number(3), "из файла"),
                setting_item(
                    "xray",
                    "xhttp_connections",
                    text(XHTTP_PROVIDER),
                    "по умолчанию",
                ),
                setting_item("log", "level", text("warn"), "из файла"),
            ],
        }
    }

    fn on_settings(app: &mut App) {
        press(app, KeyCode::Char('5'));
        app.apply(Msg::Settings(Ok(settings_view())));
    }

    #[test]
    fn the_settings_tab_shows_a_list_and_the_details_of_the_chosen_row() {
        let mut app = sample_app();
        on_settings(&mut app);
        let lines = screen(&mut app, 120, 30);
        for word in [
            "Россия напрямую",
            "● вкл",
            "как у провайдера",
            "warn",
            "Демон",
            "Интерфейс",
            "Цвета",
            "авто",
            "Сейчас",
            "По умолчанию",
            "В файле",
            "российские домены и подсети идут напрямую",
            "Файл настроек: не найден",
            "Остальное в файле, raycat config покажет итог",
        ] {
            assert!(has_line(&lines, word), "{word}: {lines:?}");
        }
        let row = lines.iter().find(|line| line.contains("В файле")).unwrap();
        let set = row.contains("задано") && !row.contains("не задано");
        assert!(set, "{row}");
        assert!(!has_line(&lines, "Откуда"), "{lines:?}");
    }

    #[test]
    fn a_setting_absent_from_the_file_says_so_instead_of_repeating_the_default() {
        let mut app = sample_app();
        on_settings(&mut app);
        press(&mut app, KeyCode::Down);
        let lines = screen(&mut app, 120, 30);
        let row = lines.iter().find(|line| line.contains("В файле")).unwrap();
        assert!(row.contains("не задано"), "{lines:?}");
    }

    #[test]
    fn a_section_has_an_empty_row_above_it_except_the_first() {
        let mut app = sample_app();
        on_settings(&mut app);
        let lines = screen(&mut app, 120, 40);
        assert!(lines[3].starts_with("│ Демон"), "{lines:?}");
        let heading = lines
            .iter()
            .position(|line| line.starts_with("│ Интерфейс"))
            .unwrap();
        let above: String = lines[heading - 1].chars().skip(1).take(40).collect();
        assert!(above.trim().is_empty(), "{lines:?}");
    }

    #[test]
    fn the_interface_rows_point_to_tui_toml_not_to_the_daemon_config() {
        let mut app = sample_app();
        on_settings(&mut app);
        app.settings_path = "/etc/raycat/config.toml".to_owned();
        app.prefs_path = "/home/u/.config/raycat/tui.toml".to_owned();
        app.setting_cursor = Setting::Names.row();
        let wide = screen(&mut app, 140, 40);
        assert!(
            has_line(&wide, "Файл интерфейса: /home/u/.config/raycat/tui.toml"),
            "{wide:?}"
        );
        assert!(
            has_line(
                &wide,
                "Меняется только здесь, raycat config его не показывает"
            ),
            "{wide:?}"
        );
        let narrow = screen(&mut app, 56, 40);
        assert!(
            has_line(&narrow, "Файл интерфейса: /home/u/.config/raycat/tui.toml"),
            "{narrow:?}"
        );
        assert!(has_line(&narrow, "raycat config"), "{narrow:?}");
        assert!(!has_line(&narrow, "/etc/raycat/config.toml"), "{narrow:?}");
        app.setting_cursor = Setting::RuDirect.row();
        let lines = screen(&mut app, 120, 40);
        assert!(
            has_line(&lines, "Файл настроек: /etc/raycat/config.toml"),
            "{lines:?}"
        );
    }

    #[test]
    fn the_selected_setting_row_is_painted_to_the_panel_edges() {
        let mut app = sample_app();
        on_settings(&mut app);
        let terminal = paint(&mut app, 100, 30, true);
        let buffer = terminal.backend().buffer();
        let lines = rows(buffer);
        let y = lines
            .iter()
            .position(|line| line.starts_with("│ Россия напрямую"))
            .unwrap();
        let y = u16::try_from(y).unwrap();
        for x in 1..54 {
            assert_eq!(buffer[(x, y)].bg, Color::Indexed(236), "ячейка {x}");
        }
    }

    #[test]
    fn a_field_shows_its_text_with_a_cursor_and_what_keys_do() {
        let mut app = sample_app();
        on_settings(&mut app);
        app.setting_cursor = Setting::CheckInterval.row();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('9'));
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "[30s9█]"), "{lines:?}");
        assert!(
            has_line(&lines, "Enter — сохранить · Esc — отмена"),
            "{lines:?}"
        );
    }

    #[test]
    fn the_subscription_form_shows_the_url_only_as_dots() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Tab);
        for c in "https://private.example.com/token5555".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let lines = screen(&mut app, 100, 30);
        let text = lines.join("\n");
        for word in [
            "Новая подписка",
            "Имя:",
            "Ссылка:",
            "Приложение:",
            "Платформа:",
            "Happ",
            "Windows",
            "[Enter] Сохранить",
            "[Esc] Отмена",
        ] {
            assert!(text.contains(word), "{word}: {text}");
        }
        assert!(!text.contains("token5555"), "{text}");
        assert!(!text.contains("private.example.com"), "{text}");
        assert!(text.contains("•••"), "{text}");
        for line in &lines {
            assert!(display_width(line) <= 100, "{line:?}");
        }
    }

    #[test]
    fn the_rules_window_lists_rules_and_scrolls_to_the_cursor() {
        let mut app = sample_app();
        app.tab = Tab::Settings;
        app.input = InputMode::Rules;
        app.rules = Some(raycat_proto::RoutingRules {
            rules: vec![raycat_proto::RoutingRuleSpec {
                action: "direct".to_owned(),
                domains: vec!["example.com".to_owned()],
                ips: Vec::new(),
            }],
        });
        let lines = screen(&mut app, 100, 24);
        let text = lines.join("\n");
        assert!(text.contains("Правила маршрутизации"), "{text}");
        assert!(text.contains("1. напрямую · example.com"), "{text}");
        assert!(text.contains("a добавить"), "{text}");

        app.rules = Some(raycat_proto::RoutingRules {
            rules: (0..30)
                .map(|index| raycat_proto::RoutingRuleSpec {
                    action: "block".to_owned(),
                    domains: vec![format!("host{index}.example")],
                    ips: Vec::new(),
                })
                .collect(),
        });
        app.rules_cursor = 29;
        let lines = screen(&mut app, 100, 24);
        let text = lines.join("\n");
        assert!(
            text.contains("30. заблокировать · host29.example"),
            "{text}"
        );
        assert!(!text.contains("host0.example"), "{text}");
        assert!(app.rules_offset > 0);
        for line in &lines {
            assert!(display_width(line) <= 100, "{line:?}");
        }

        app.rules = None;
        app.rules_error = Some("демон не ответил".to_owned());
        let lines = screen(&mut app, 100, 24);
        let text = lines.join("\n");
        assert!(text.contains("демон не ответил"), "{text}");
        assert!(text.contains("r — повторить загрузку"), "{text}");

        app.rules = Some(raycat_proto::RoutingRules {
            rules: vec![raycat_proto::RoutingRuleSpec {
                action: "direct".to_owned(),
                domains: vec!["stale.example".to_owned()],
                ips: Vec::new(),
            }],
        });
        app.rules_error = Some("сеть пропала".to_owned());
        let lines = screen(&mut app, 100, 24);
        let text = lines.join("\n");
        assert!(text.contains("сеть пропала"), "{text}");
        assert!(text.contains("r — повторить загрузку"), "{text}");
        assert!(
            !text.contains("stale.example"),
            "устаревшие правила не должны прятать ошибку: {text}"
        );
    }

    #[test]
    fn a_question_is_a_window_with_two_buttons() {
        let mut app = sample_app();
        let edit = Edit {
            changes: Vec::new(),
            done: String::new(),
            row: None,
            warn: None,
        };
        app.confirm = Some(Confirm {
            question: "xray перезапустится: связь прервётся на несколько секунд".to_owned(),
            kind: ConfirmKind::Edit(edit),
        });
        let lines = screen(&mut app, 100, 24);
        assert!(has_line(&lines, "xray перезапустится"), "{lines:?}");
        assert!(has_line(&lines, "[Enter] Подтвердить"), "{lines:?}");
        assert!(has_line(&lines, "[Esc] Отмена"), "{lines:?}");
        assert!(app.hits.iter().any(|hit| hit.target == Target::ConfirmYes));
        assert!(app.hits.iter().any(|hit| hit.target == Target::ConfirmNo));
    }

    #[test]
    fn a_narrow_settings_tab_keeps_names_and_values_and_drops_the_details() {
        let mut app = sample_app();
        on_settings(&mut app);
        let lines = screen(&mut app, 56, 30);
        for word in ["Россия напрямую", "● вкл", "как у провайдера", "warn"]
        {
            assert!(has_line(&lines, word), "{word}: {lines:?}");
        }
        assert!(!has_line(&lines, "В файле"), "{lines:?}");
        assert!(has_line(&lines, "Файл настроек"), "{lines:?}");
        assert!(
            lines.iter().all(|line| display_width(line) <= 56),
            "{lines:?}"
        );
    }

    #[test]
    fn the_subscriptions_panel_shows_the_selected_subscription() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('3'));
        let lines = screen(&mut app, 100, 30);
        for word in [
            "Подписка «main»",
            "happ · windows",
            "Отсечено масками",
            "Узлов живых",
        ] {
            assert!(has_line(&lines, word), "{word}: {lines:?}");
        }
        assert!(!has_line(&lines, "[m] Маски"), "{lines:?}");
        assert!(!has_line(&lines, "[u] Обновить"), "{lines:?}");
    }

    #[test]
    fn the_node_details_show_protocol_security_and_the_last_checks() {
        let mut nodes = sample_nodes();
        nodes[0].protocol = Some("vless".to_owned());
        nodes[0].transport = Some("xhttp".to_owned());
        nodes[0].security = Some("reality".to_owned());
        nodes[0].checks = vec![
            NodeCheck {
                at: NOW - 120,
                alive: true,
                latency_ms: Some(31),
            },
            NodeCheck {
                at: NOW - 60,
                alive: false,
                latency_ms: None,
            },
        ];
        let mut app = app_with(sample_status(), nodes);
        on_nodes(&mut app);
        press(&mut app, KeyCode::Enter);
        let lines = screen(&mut app, 100, 30);
        for word in [
            "Протокол",
            "vless",
            "Транспорт",
            "xhttp",
            "Безопасность",
            "reality",
        ] {
            assert!(has_line(&lines, word), "{word}: {lines:?}");
        }
        assert!(has_line(&lines, "31 мс"), "{lines:?}");
        assert!(has_line(&lines, "×"), "{lines:?}");
    }

    #[test]
    fn the_node_details_show_the_last_speed_measurement_and_its_age() {
        let mut nodes = sample_nodes();
        nodes[0].speed_bps = Some(95_300_000);
        nodes[0].speed_at = Some(NOW - 120);
        let mut app = app_with(sample_status(), nodes);
        on_nodes(&mut app);
        press(&mut app, KeyCode::Enter);
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "Замер скорости"), "{lines:?}");
        let text = lines.join("\n");
        assert!(text.contains("95.3 Мбит/с"), "{text}");
        assert!(text.contains("назад"), "{text}");

        let mut nodes = sample_nodes();
        nodes[0].speed_bps = None;
        nodes[0].speed_at = None;
        let mut app = app_with(sample_status(), nodes);
        on_nodes(&mut app);
        press(&mut app, KeyCode::Enter);
        let lines = screen(&mut app, 100, 30);
        assert!(!has_line(&lines, "Замер скорости"), "{lines:?}");
    }

    #[test]
    fn the_node_details_list_the_checks_before_the_full_error() {
        let mut nodes = sample_nodes();
        nodes[0].checks = vec![NodeCheck {
            at: NOW - 60,
            alive: true,
            latency_ms: Some(31),
        }];
        nodes[0].last_error = Some("тайм-аут соединения".to_owned());
        let mut app = app_with(sample_status(), nodes);
        on_nodes(&mut app);
        press(&mut app, KeyCode::Enter);
        let lines = screen(&mut app, 100, 30);
        let line_of = |text: &str| lines.iter().position(|line| line.contains(text));
        let checks = line_of("Последние проверки:");
        let error = line_of("Ошибка полностью:");
        assert!(checks.is_some() && checks < error, "{lines:?}");
    }

    #[test]
    fn the_node_details_hide_the_reason_and_the_error_when_there_is_none() {
        let mut app = sample_app();
        on_nodes(&mut app);
        press(&mut app, KeyCode::Enter);
        let lines = screen(&mut app, 100, 30);
        assert!(!has_line(&lines, "Причина: нет"), "{lines:?}");
        assert!(!has_line(&lines, "Ошибка полностью"), "{lines:?}");
    }

    #[test]
    fn the_keys_line_shows_bright_keys_with_grey_labels_and_pins_help_and_quit_right() {
        let mut app = sample_app();
        let terminal = paint(&mut app, 140, 30, true);
        let buffer = terminal.backend().buffer();
        let y = buffer.area.height - 1;
        let lines = rows(buffer);
        let last = lines.last().unwrap();
        assert!(last.ends_with("? справка · q выход"), "{lines:?}");
        assert!(last.starts_with(" u обновить · s скорость"), "{lines:?}");
        for key in ["?", "q", "u"] {
            let x = (0..buffer.area.width)
                .find(|&x| buffer[(x, y)].symbol() == key)
                .unwrap_or_else(|| panic!("клавиши {key} нет: {lines:?}"));
            let style = buffer[(x, y)].style();
            assert_eq!(style.fg, Some(Color::Indexed(255)), "{key}");
            assert!(style.add_modifier.contains(Modifier::BOLD), "{key}");
            // Пробел, потом подпись серым; фона нет ни у клавиши, ни у подписи.
            assert_eq!(buffer[(x + 2, y)].fg, Color::Indexed(248), "{key}");
            assert_eq!(buffer[(x, y)].bg, Color::Reset, "{key}");
        }
        let at = app.hit_at(Target::Key(KeyCode::Char('u'))).unwrap();
        assert_eq!(at, (1, y));
    }

    #[test]
    fn a_subscription_without_a_limit_keeps_its_columns_and_shows_no_percent() {
        let mut status = sample_status();
        status.subscriptions[0].total_bytes = None;
        status.subscriptions.push(SubscriptionStatus {
            name: "n1".to_owned(),
            total_bytes: Some(100),
            used_bytes: Some(50),
            ..status.subscriptions[0].clone()
        });
        let mut app = app_with(status, sample_nodes());
        let lines = screen(&mut app, 100, 30);
        let plain = lines.iter().find(|line| line.contains("main")).unwrap();
        assert!(plain.contains("без лимита"), "{lines:?}");
        assert!(!plain.contains('%'), "{lines:?}");
        let limited = lines.iter().find(|line| line.contains("n1")).unwrap();
        assert!(limited.contains("50%"), "{lines:?}");
        // Полоска и «без лимита» начинаются в одной колонке.
        let at = |line: &str, mark: &str| display_width(&line[..line.find(mark).unwrap()]);
        assert_eq!(at(plain, "без лимита"), at(limited, "━"), "{lines:?}");
    }

    #[test]
    fn the_node_details_scroll_to_the_end_of_a_long_error() {
        let mut nodes = sample_nodes();
        nodes[0].last_error = Some(format!("{} ХВОСТ", "ошибка соединения ".repeat(40)));
        let mut app = app_with(sample_status(), nodes);
        on_nodes(&mut app);
        press(&mut app, KeyCode::Enter);
        let top = screen(&mut app, 100, 20);
        assert!(has_line(&top, "[p] закрепить"), "{top:?}");
        assert!(!has_line(&top, "ХВОСТ"), "{top:?}");
        press(&mut app, KeyCode::End);
        let end = screen(&mut app, 100, 20);
        assert!(has_line(&end, "ХВОСТ"), "{end:?}");
        assert!(has_line(&end, "[p] закрепить"), "{end:?}");
        press(&mut app, KeyCode::Home);
        let back = screen(&mut app, 100, 20);
        assert!(has_line(&back, "Выбор"), "{back:?}");
        assert!(!has_line(&back, "ХВОСТ"), "{back:?}");
    }

    #[test]
    fn the_layout_stays_inside_the_terminal_on_every_tab() {
        let mut app = sample_app();
        on_settings(&mut app);
        for key in ['1', '2', '3', '4', '5'] {
            press(&mut app, KeyCode::Char(key));
            for (width, height) in [(56_u16, 12_u16), (80, 20), (120, 40)] {
                for line in screen(&mut app, width, height) {
                    assert!(display_width(&line) <= usize::from(width), "{line:?}");
                }
            }
        }
    }

    const WRAPPED: &str = "демон не ответил вовремя: файл настроек смонтирован отдельным файлом, его нельзя заменить: смонтируйте каталог или правьте файл на хосте и выполните raycat reload";

    #[test]
    fn a_long_status_message_wraps_above_the_hints_at_100_columns() {
        let mut app = sample_app();
        app.apply(Msg::Updated(Err(WRAPPED.to_owned())));
        let lines = screen(&mut app, 100, 24);
        let start = lines
            .iter()
            .position(|line| line.starts_with("Не удалось обновить"))
            .unwrap();
        let shown: Vec<&str> = lines[start..23]
            .iter()
            .map(|line| line.trim_end())
            .collect();
        assert_eq!(
            shown.join(" "),
            format!("Не удалось обновить подписки: {WRAPPED}")
        );
        assert!(lines[23].contains("справка"), "{lines:?}");
    }

    #[test]
    fn a_status_message_is_cut_only_after_three_lines_at_56_columns() {
        let mut app = sample_app();
        app.apply(Msg::Updated(Err(WRAPPED.to_owned())));
        let lines = screen(&mut app, 56, 20);
        let start = lines
            .iter()
            .position(|line| line.starts_with("Не удалось обновить"))
            .unwrap();
        assert_eq!(start, 16, "{lines:?}");
        assert!(lines[18].ends_with('…'), "{lines:?}");
        assert!(
            lines[19].contains("справка") && lines[19].contains("выход"),
            "{lines:?}"
        );
    }

    #[test]
    fn an_expired_subscription_gives_its_date_once() {
        let mut status = sample_status();
        let expire = NOW - DAY;
        let date = format_date(expire, &TimeZone::UTC);
        status.subscriptions[0].expire = Some(expire);
        status.subscriptions[0].note = Some(format!("истекла {date}"));
        let mut app = app_with(status, sample_nodes());
        let overview = screen(&mut app, 100, 30);
        let short: String = date.chars().take(5).collect();
        assert!(
            has_line(&overview, &format!("истекла {short}")),
            "{overview:?}"
        );
        assert!(!has_line(&overview, "истёк"), "{overview:?}");
        assert!(!overview.join("\n").contains(date.as_str()), "{overview:?}");
        press(&mut app, KeyCode::Char('3'));
        let subs = screen(&mut app, 100, 30);
        assert!(has_line(&subs, "узлов 2/3"), "{subs:?}");
        assert!(
            subs.iter()
                .any(|line| line.contains("узлов 2/3") && line.contains("истекла")),
            "{subs:?}"
        );
        let state = subs.iter().find(|line| line.contains("Состояние")).unwrap();
        assert!(state.contains(&format!("истекла {date}")), "{state}");
    }

    #[test]
    fn traffic_tone_is_the_same_for_the_bar_the_gauge_and_the_text() {
        let sub = &sample_status().subscriptions[0];
        for (used, tone) in [
            (79_u64, Tone::Plain),
            (80, Tone::Yellow),
            (94, Tone::Yellow),
            (95, Tone::Red),
            (100, Tone::Red),
        ] {
            let seg = traffic_seg(used, Some(100));
            assert_eq!(seg.tone, tone, "{used}%: {}", seg.text);
            assert!(seg.text.starts_with(&format!("{used}%")), "{}", seg.text);
        }
        assert_eq!(traffic_seg(50, None).tone, Tone::Plain);
        let mut updating = sub.clone();
        updating.updating = true;
        assert_eq!(
            sub_phrase(&updating, NOW, &TimeZone::UTC),
            ("обновляется".to_owned(), Tone::Yellow)
        );
    }

    #[test]
    fn the_overview_bar_uses_the_shared_traffic_tone() {
        let mut status = sample_status();
        status.subscriptions[0].used_bytes = Some(85);
        status.subscriptions[0].total_bytes = Some(100);
        let mut app = app_with(status, sample_nodes());
        let terminal = paint(&mut app, 100, 30, true);
        let buffer = terminal.backend().buffer();
        let lines = rows(buffer);
        let row = lines
            .iter()
            .position(|line| line.contains("main") && line.contains("85%"))
            .expect("строка подписки");
        let at = lines[row].find('━').expect("полоска трафика");
        let x = u16::try_from(display_width(&lines[row][..at])).unwrap();
        assert_eq!(
            buffer[(x, u16::try_from(row).unwrap())].style().fg,
            Some(Color::Indexed(222))
        );
    }

    #[test]
    fn the_overview_row_shows_a_short_expiry_next_to_the_state() {
        let mut app = sample_app();
        let date: String = format_date(NOW + 40 * DAY, &TimeZone::UTC)
            .chars()
            .take(5)
            .collect();
        for width in [80_u16, 124] {
            let lines = screen(&mut app, width, 30);
            assert!(has_line(&lines, &format!("до {date} · 40 дн")), "{lines:?}");
            assert!(!has_line(&lines, "осталось"), "{lines:?}");
        }
    }

    #[test]
    fn the_subscription_list_shows_a_state_word_and_the_node_count() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('3'));
        let lines = screen(&mut app, 100, 30);
        let row = lines
            .iter()
            .find(|line| line.contains("узлов 2/3"))
            .unwrap();
        assert!(
            row.contains("main") && row.contains("работает"),
            "{lines:?}"
        );
    }

    #[test]
    fn provider_emoji_is_removed_from_the_subscription_panel() {
        let mut status = sample_status();
        status.subscriptions[0].title = Some("❗ Мой VPN 🌐".to_owned());
        status.subscriptions[0].announce = Some("⚡ Скидка 🆔 для всех".to_owned());
        let mut app = app_with(status, sample_nodes());
        press(&mut app, KeyCode::Char('3'));
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "Мой VPN"), "{lines:?}");
        assert!(has_line(&lines, "Скидка для всех"), "{lines:?}");
        let emoji = ['❗', '🌐', '⚡', '🆔'];
        assert!(!lines.iter().any(|line| line.contains(emoji)), "{lines:?}");
    }

    #[test]
    fn a_long_detail_value_wraps_under_its_label_instead_of_being_cut() {
        let mut status = sample_status();
        status.subscriptions[0].url = format!("{} ХВОСТ", "адрес ".repeat(12));
        let mut app = app_with(status, sample_nodes());
        press(&mut app, KeyCode::Char('3'));
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "ХВОСТ"), "{lines:?}");
        assert!(has_line(&lines, "Состояние"), "{lines:?}");
    }

    #[test]
    fn the_journal_names_the_warnings_filter_in_its_title_only_when_it_is_on() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('4'));
        let off = screen(&mut app, 100, 30);
        assert!(!has_line(&off, "только предупреждения"), "{off:?}");
        assert!(!has_line(&off, "[w]"), "{off:?}");
        press(&mut app, KeyCode::Char('w'));
        let on = screen(&mut app, 100, 30);
        assert!(
            has_line(&on, "Журнал · время UTC · только предупреждения"),
            "{on:?}"
        );
    }

    #[test]
    fn a_warning_in_the_journal_shows_its_level_once() {
        let mut app = sample_app();
        app.apply(Msg::Event(Event::Warning {
            level: "warn".to_owned(),
            message: "медленно".to_owned(),
        }));
        press(&mut app, KeyCode::Char('4'));
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "внимание"), "{lines:?}");
        assert!(has_line(&lines, "медленно"), "{lines:?}");
        assert!(!has_line(&lines, "WARN"), "{lines:?}");
    }

    #[test]
    fn the_subscription_column_is_never_narrower_than_its_title() {
        let mut app = sample_app();
        on_nodes(&mut app);
        let wide = screen(&mut app, 100, 30);
        assert!(has_line(&wide, "Подписка"), "{wide:?}");
        let narrow = screen(&mut app, 79, 30);
        assert!(has_line(&narrow, "Подп."), "{narrow:?}");
        assert!(!has_line(&narrow, "Подписка"), "{narrow:?}");
    }

    #[test]
    fn the_node_details_say_the_choice_in_a_word_and_the_speed_in_two_rows() {
        let mut nodes = sample_nodes();
        nodes[0].uplink_bytes = Some(0);
        nodes[0].downlink_bytes = Some(0);
        let mut app = App::new(NOW);
        let base = Instant::now();
        app.apply(snapshot_at(sample_status(), nodes.clone(), base));
        nodes[0].downlink_bytes = Some(125_000);
        app.apply(snapshot_at(
            sample_status(),
            nodes,
            base + Duration::from_secs(1),
        ));
        on_nodes(&mut app);
        press(&mut app, KeyCode::Enter);
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "Скорость ↓"), "{lines:?}");
        assert!(has_line(&lines, "Скорость ↑"), "{lines:?}");
        let choice = lines.iter().find(|line| line.contains("Выбор")).unwrap();
        assert!(choice.contains("закреплён"), "{lines:?}");
    }

    #[test]
    fn a_long_node_value_wraps_under_its_label() {
        let mut nodes = sample_nodes();
        nodes[0].subscription = format!("{} ХВОСТ", "подписка ".repeat(12));
        let mut app = app_with(sample_status(), nodes);
        on_nodes(&mut app);
        press(&mut app, KeyCode::Enter);
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "ХВОСТ"), "{lines:?}");
    }

    /// Символы, которые консоль Windows показывает: ASCII, кириллица, Latin-1, рамки,
    /// точки Брайля (их нет в Consolas, но консоль берёт их из запасного шрифта, как у
    /// btop; проверено в cmd) и символы того же набора, которыми пользуется TUI.
    fn in_console_font(c: char) -> bool {
        c.is_ascii()
            || ('\u{0400}'..='\u{04FF}').contains(&c)
            || ('\u{00A0}'..='\u{00FF}').contains(&c)
            || ('\u{2500}'..='\u{257F}').contains(&c)
            || is_braille(c)
            || "–—…●○▲▼↑↓←→►█▄░√".contains(c)
    }

    fn is_braille(c: char) -> bool {
        ('\u{2801}'..='\u{28FF}').contains(&c)
    }

    #[test]
    fn every_screen_uses_only_symbols_the_console_font_has() {
        let mut app = sample_app();
        app.apply(Msg::Settings(Ok(settings_view())));
        let mut screens = Vec::new();
        for key in ['1', '2', '3', '4', '5'] {
            press(&mut app, KeyCode::Char(key));
            screens.push(screen(&mut app, 100, 30));
        }
        press(&mut app, KeyCode::Char('?'));
        screens.push(screen(&mut app, 80, 40));
        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Char('2'));
        press(&mut app, KeyCode::Enter);
        screens.push(screen(&mut app, 100, 30));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('u'));
        screens.push(screen(&mut app, 100, 30));
        for line in screens.iter().flatten() {
            if let Some(symbol) = line.chars().find(|c| !in_console_font(*c)) {
                panic!("символ {symbol:?} нет в шрифте консоли: {line:?}");
            }
        }
    }

    #[test]
    fn the_events_card_takes_the_rest_of_the_screen() {
        let mut app = sample_app();
        for index in 0..10 {
            app.apply(Msg::Event(Event::Warning {
                level: "warn".to_owned(),
                message: format!("событие {index}"),
            }));
        }
        let lines = screen(&mut app, 80, 30);
        let shown = lines.iter().filter(|line| line.contains("событие")).count();
        assert!(shown > 5, "{lines:?}");
        let top = lines
            .iter()
            .position(|line| line.contains("Последние события"))
            .unwrap();
        let bottom = top
            + lines[top..]
                .iter()
                .position(|line| line.starts_with('╰'))
                .unwrap();
        assert_eq!(bottom, 28, "{lines:?}");
    }

    #[test]
    fn changed_mask_lists_are_marked_with_a_star() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Char('m'));
        app.apply(Msg::Settings(Ok(SettingsView { items: Vec::new() })));
        for c in "DE*".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "allow*"), "{lines:?}");
        assert!(
            has_line(&lines, "Список: allow (только эти узлы) *"),
            "{lines:?}"
        );
    }

    #[test]
    fn the_node_focus_switches_the_border_and_the_hint_without_hiding_details() {
        let mut app = sample_app();
        on_nodes(&mut app);
        let lines = screen(&mut app, 160, 30);
        assert!(has_line(&lines, "Узел · подробности"), "{lines:?}");
        assert!(!has_line(&lines, "Enter подробности"), "{lines:?}");
        assert!(has_line(&lines, "Tab подробности"), "{lines:?}");
        let terminal = paint(&mut app, 160, 30, true);
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 2)].style().fg, Some(Color::Indexed(111)));
        press(&mut app, KeyCode::Tab);
        let lines = screen(&mut app, 160, 30);
        assert!(has_line(&lines, "Tab таблица"), "{lines:?}");
        assert!(has_line(&lines, "Узел · подробности"), "{lines:?}");
        let terminal = paint(&mut app, 160, 30, true);
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 2)].style().fg, Some(Color::Indexed(239)));
        let table = 160 * 70 / 100;
        let details = table + PANEL_GAP;
        // Между панелями есть незакрашенный столбец-зазор, а рамка подробностей активна.
        assert_eq!(buffer[(u16::try_from(table).unwrap(), 2)].symbol(), " ");
        assert_eq!(
            buffer[(u16::try_from(details).unwrap(), 2)].style().fg,
            Some(Color::Indexed(111))
        );
    }

    #[test]
    fn every_help_line_is_reachable_on_a_short_screen() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('?'));
        let top = screen(&mut app, 80, 24);
        assert!(!has_line(&top, "► выбран"), "{top:?}");
        assert!(has_line(&top, "Esc закрыть"), "{top:?}");
        press(&mut app, KeyCode::End);
        let bottom = screen(&mut app, 80, 24);
        assert!(has_line(&bottom, "► выбран"), "{bottom:?}");
        assert!(has_line(&bottom, "q  Ctrl+C"), "{bottom:?}");
        assert!(has_line(&bottom, "Esc закрыть"), "{bottom:?}");

        press(&mut app, KeyCode::Home);
        let top = screen(&mut app, 56, 12);
        assert!(!has_line(&top, "► выбран"), "{top:?}");
        press(&mut app, KeyCode::End);
        let bottom = screen(&mut app, 56, 12);
        assert!(has_line(&bottom, "► выбран"), "{bottom:?}");
        assert!(has_line(&bottom, "q  Ctrl+C"), "{bottom:?}");
        for line in &bottom {
            assert!(display_width(line) <= 56, "{line:?}");
        }
    }

    #[test]
    fn the_first_run_points_to_a_safe_init_or_the_config_file_on_every_empty_tab() {
        let mut status = sample_status();
        status.subscriptions.clear();
        let mut app = app_with(status, Vec::new());
        for (key, name) in [
            (KeyCode::Char('1'), "обзор"),
            (KeyCode::Char('3'), "подписки"),
            (KeyCode::Char('2'), "узлы"),
        ] {
            press(&mut app, key);
            let width = if name == "узлы" { 100 } else { 160 };
            let lines = screen(&mut app, width, 30);
            let text = lines.join(" ");
            assert!(text.contains("Подписок нет"), "{name}: {lines:?}");
            assert!(text.contains("printf"), "{name}: {lines:?}");
            assert!(text.contains("raycat init"), "{name}: {lines:?}");
            assert!(text.contains("--subscription-file -"), "{name}: {lines:?}");
            assert!(!text.contains("--subscription <url>"), "{name}: {lines:?}");
            assert!(
                text.contains("/etc/raycat/config.toml"),
                "{name}: {lines:?}"
            );
            assert!(text.contains("raycat reload"), "{name}: {lines:?}");
        }
    }

    #[test]
    fn without_status_the_onboarding_waits_for_data() {
        let mut app = App::new(NOW);
        for key in [KeyCode::Char('1'), KeyCode::Char('2'), KeyCode::Char('3')] {
            press(&mut app, key);
            let lines = screen(&mut app, 100, 30);
            let text = lines.join(" ");
            assert!(!text.contains("Подписок нет"), "{key:?}: {lines:?}");
            assert!(!text.contains("raycat init"), "{key:?}: {lines:?}");
            assert!(
                text.contains("данных от демона ещё нет"),
                "{key:?}: {lines:?}"
            );
        }
    }

    #[test]
    fn the_full_subscription_error_scrolls_to_its_end() {
        let mut status = sample_status();
        status.subscriptions[0].last_error =
            Some(format!("{} ХВОСТ", "ошибка обновления ".repeat(40)));
        let mut app = app_with(status, sample_nodes());
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Enter);
        let top = screen(&mut app, 100, 24);
        assert!(has_line(&top, "Ошибка полностью:"), "{top:?}");
        assert!(!has_line(&top, "ХВОСТ"), "{top:?}");
        press(&mut app, KeyCode::End);
        let end = screen(&mut app, 100, 24);
        assert!(has_line(&end, "ХВОСТ"), "{end:?}");
        press(&mut app, KeyCode::Esc);
        assert!(!app.details);
    }

    #[test]
    fn the_subscription_title_counts_the_selected_row_and_the_list_scrolls() {
        let mut app = sample_app();
        if let Some(status) = app.status.as_mut() {
            let template = status.subscriptions[0].clone();
            status.subscriptions = (0..10)
                .map(|index| SubscriptionStatus {
                    name: format!("sub{index}"),
                    ..template.clone()
                })
                .collect();
        }
        press(&mut app, KeyCode::Char('3'));
        let top = screen(&mut app, 80, 24);
        assert!(has_line(&top, "Подписки · 1/10"), "{top:?}");
        for _ in 0..9 {
            press(&mut app, KeyCode::Down);
        }
        let bottom = screen(&mut app, 80, 24);
        assert!(has_line(&bottom, "Подписки · 10/10"), "{bottom:?}");
        assert!(has_line(&bottom, "sub9"), "{bottom:?}");
    }

    #[test]
    fn the_filter_summary_is_in_the_title_and_the_search_chip_is_truncated() {
        let mut app = sample_app();
        on_nodes(&mut app);
        press(&mut app, KeyCode::Char('/'));
        for _ in 0..30 {
            press(&mut app, KeyCode::Char('n'));
        }
        let wide = screen(&mut app, 160, 30);
        assert!(has_line(&wide, "поиск: nnnn"), "{wide:?}");
        let narrow = screen(&mut app, 56, 24);
        assert!(has_line(&narrow, "поиск"), "{narrow:?}");
        assert!(app.hit_at(Target::Search).is_some());
    }

    #[test]
    fn a_failed_settings_load_is_shown_with_a_retry_hint() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('5'));
        app.apply(Msg::Settings(Err("демон не ответил".to_owned())));
        let lines = screen(&mut app, 100, 30);
        assert!(has_line(&lines, "Ошибка загрузки"), "{lines:?}");
        assert!(has_line(&lines, "r — повторить"), "{lines:?}");
        assert!(has_line(&lines, "r повторить"), "{lines:?}");
    }

    #[test]
    fn a_long_field_shows_its_tail_and_cursor_at_56_and_80_columns() {
        let mut app = sample_app();
        on_settings(&mut app);
        app.setting_cursor = Setting::CheckInterval.row();
        press(&mut app, KeyCode::Enter);
        app.field = LineEdit::new("9".repeat(120));
        for width in [56_u16, 80] {
            let lines = screen(&mut app, width, 30);
            let line = lines
                .iter()
                .find(|line| line.contains("Новое значение"))
                .unwrap_or_else(|| panic!("{width}: {lines:?}"));
            assert!(line.contains('█'), "{width}: {line:?}");
            assert!(line.contains("999"), "{width}: {line:?}");
            assert!(
                display_width(line) <= usize::from(width),
                "{width}: {line:?}"
            );
        }
        press(&mut app, KeyCode::Home);
        let lines = screen(&mut app, 80, 30);
        let line = lines
            .iter()
            .find(|line| line.contains("Новое значение"))
            .unwrap();
        assert!(line.contains("[█9"), "{line:?}");
    }

    #[test]
    fn too_small_ignores_keys_and_mouse_except_quit() {
        let mut app = sample_app();
        let narrow = screen(&mut app, 44, 12);
        assert_eq!(narrow[0], "Мало места: 44×12, нужно 56×12");
        assert!(app.too_small);
        let tab = app.tab;
        for key in [
            KeyCode::Char('2'),
            KeyCode::Char('5'),
            KeyCode::Char('?'),
            KeyCode::Esc,
            KeyCode::Enter,
        ] {
            press(&mut app, key);
        }
        assert_eq!(app.tab, tab);
        assert_eq!(app.input, InputMode::Normal);
        assert!(!app.quit);
        let _ = click(&mut app, (2, 2));
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 2,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            Instant::now(),
        );
        assert_eq!(app.tab, tab);
        assert!(screen(&mut app, 56, 12).len() > 1);
        assert!(!app.too_small);
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.tab, Tab::Nodes);

        let _ = screen(&mut app, 44, 12);
        assert!(app.too_small);
        press(&mut app, KeyCode::Char('q'));
        assert!(app.quit);

        let mut by_signal = sample_app();
        let _ = screen(&mut by_signal, 44, 12);
        by_signal.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(by_signal.quit);
    }

    #[test]
    fn settings_show_loading_and_actual_view_mode_without_a_file_source() {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char('5'));
        let wide = screen(&mut app, 120, 30);
        assert!(has_line(&wide, "Загрузка настроек"), "{wide:?}");
        let narrow = screen(&mut app, 56, 30);
        assert!(has_line(&narrow, "Загрузка настроек"), "{narrow:?}");

        on_settings(&mut app);
        app.setting_cursor = Setting::Names.row();
        let wide = screen(&mut app, 120, 40);
        assert!(has_line(&wide, "Значки в именах"), "{wide:?}");
        assert!(!has_line(&wide, "В файле"), "{wide:?}");
        assert!(!has_line(&wide, "вид TUI"), "{wide:?}");

        app.setting_cursor = Setting::Colors.row();
        app.color_allowed = false;
        let wide = screen(&mut app, 120, 40);
        assert!(has_line(&wide, "без цвета"), "{wide:?}");
        assert!(!has_line(&wide, "В файле"), "{wide:?}");
        assert!(!has_line(&wide, "вид TUI"), "{wide:?}");
    }

    #[test]
    fn overview_panels_have_a_blank_gutter_between_them() {
        let mut app = sample_app();
        let lines = screen(&mut app, 100, 30);
        let top: Vec<char> = lines[2].chars().collect();
        // Левая панель заканчивается на 49-м столбце, зазор пустой, правая начинается
        // со следующего.
        assert_eq!(top[48], '╮', "{:?}", lines[2]);
        assert_eq!(top[49], ' ', "{:?}", lines[2]);
        assert_eq!(top[50], '╭', "{:?}", lines[2]);
    }

    #[test]
    fn overview_subscription_states_start_in_one_column() {
        let mut status = sample_status();
        let mut broken = status.subscriptions[0].clone();
        broken.name = "backup".to_owned();
        broken.last_error = Some("провайдер не ответил".to_owned());
        status.subscriptions.push(broken);
        let mut app = app_with(status, sample_nodes());
        let lines = screen(&mut app, 120, 30);
        let column = |name: &str, state: &str| {
            let line = lines
                .iter()
                .find(|line| line.contains(name) && line.contains(state))
                .unwrap_or_else(|| panic!("{name} {state}: {lines:?}"));
            let at = line.find(state).unwrap();
            display_width(&line[..at])
        };
        assert_eq!(column("main", "работает"), column("backup", "ошибка"));
    }

    #[test]
    fn an_excluded_node_is_excluded_in_its_details_too() {
        let mut nodes = sample_nodes();
        nodes[0].excluded = true;
        let mut app = app_with(sample_status(), nodes);
        on_nodes(&mut app);
        press(&mut app, KeyCode::Enter);
        let lines = screen(&mut app, 100, 30);
        let status = lines
            .iter()
            .find(|line| {
                line.contains("Статус")
                    && (line.contains("исключён")
                        || line.contains("жив")
                        || line.contains("не отвечает"))
            })
            .unwrap_or_else(|| panic!("{lines:?}"));
        assert!(status.contains("исключён"), "{status:?}");
        assert!(!status.contains("жив"), "{status:?}");
    }

    #[test]
    fn empty_events_and_journal_explain_where_content_will_appear() {
        let mut app = App::new(NOW);
        app.apply(snapshot_at(sample_status(), sample_nodes(), Instant::now()));
        let overview = screen(&mut app, 100, 30);
        assert!(has_line(&overview, "Событий пока нет"), "{overview:?}");
        assert!(
            has_line(&overview, "здесь появятся подключения"),
            "{overview:?}"
        );

        press(&mut app, KeyCode::Char('4'));
        let journal = screen(&mut app, 100, 30);
        assert!(has_line(&journal, "Записей пока нет"), "{journal:?}");
        assert!(
            has_line(&journal, "здесь появятся события демона"),
            "{journal:?}"
        );
        press(&mut app, KeyCode::Char('w'));
        let warnings = screen(&mut app, 100, 30);
        assert!(has_line(&warnings, "предупреждений нет"), "{warnings:?}");
    }

    #[test]
    fn settings_details_never_paint_the_footer_over_short_content() {
        let mut app = sample_app();
        on_settings(&mut app);
        let lines = screen(&mut app, 120, 12);
        assert!(has_line(&lines, "Сейчас"), "{lines:?}");
        assert!(has_line(&lines, "По умолчанию"), "{lines:?}");
        assert!(has_line(&lines, "В файле"), "{lines:?}");
        assert!(!has_line(&lines, "Остальное в файле"), "{lines:?}");
    }
}
