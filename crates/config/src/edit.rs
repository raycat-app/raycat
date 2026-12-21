//! Правка файла настроек без потери комментариев: `toml_edit` меняет только нужные ключи,
//! закомментированный образец из примера раскомментируется, запись атомарная.

use std::ffi::{CString, OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, Value};

use crate::secure::{self, OpenError};

/// Что меняем: таблица верхнего уровня или подписка по имени (`main`, `backup`, `3`…).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Table(&'static str),
    Subscription(String),
}

#[derive(Debug, Clone)]
pub struct Change {
    pub target: Target,
    pub key: &'static str,
    /// `None` убирает ключ из файла: значение становится значением по умолчанию.
    pub value: Option<Value>,
}

#[derive(Debug)]
pub enum Error {
    Parse(String),
    NoSubscription(String),
    SubscriptionExists(String),
    ReadOnly(String),
    /// Файл смонтирован отдельным файлом (Docker): его нельзя заменить через rename.
    SingleFileMount,
    /// Не удалось передать владельца и группу исходного файла: файл не заменён.
    Owner(String),
    Io(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(text) => write!(f, "не удалось разобрать файл настроек: {text}"),
            Self::NoSubscription(name) => write!(f, "подписки «{name}» нет в файле настроек"),
            Self::SubscriptionExists(name) => {
                write!(f, "подписка «{name}» уже есть в файле настроек")
            }
            Self::ReadOnly(path) => write!(
                f,
                "файл настроек только для чтения: {path}\nснимите запрет записи или поправьте файл вручную и выполните raycat reload"
            ),
            Self::SingleFileMount => write!(
                f,
                "файл настроек смонтирован отдельным файлом, его нельзя заменить: смонтируйте каталог или правьте файл на хосте и выполните raycat reload"
            ),
            Self::Owner(text) => write!(
                f,
                "не удалось сохранить владельца файла настроек, файл не изменён: {text}"
            ),
            Self::Io(text) => write!(f, "не удалось записать файл настроек: {text}"),
        }
    }
}

impl std::error::Error for Error {}

/// Имя подписки, как его видит raycat: явное `name`, иначе по порядку main, backup, 3…
fn subscription_name(index: usize, table: &Table) -> String {
    match table.get("name").and_then(Item::as_str) {
        Some(name) => name.to_owned(),
        None => match index {
            0 => "main".to_owned(),
            1 => "backup".to_owned(),
            _ => (index + 1).to_string(),
        },
    }
}

/// Разбирает TOML без цитаты строки: в ошибке только строка, столбец и, если его можно
/// выделить, имя ключа. В значениях могут быть ссылка подписки, seed или пароль.
fn parse_document(text: &str) -> Result<DocumentMut, Error> {
    text.parse::<DocumentMut>()
        .map_err(|error: toml_edit::TomlError| parse_error(text, &error))
}

fn parse_error(text: &str, error: &toml_edit::TomlError) -> Error {
    let Some(span) = error.span() else {
        return Error::Parse("ошибка синтаксиса TOML".to_owned());
    };
    let mut offset = span.start.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = text.get(..offset).unwrap_or_default();
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let column = before
        .get(line_start..)
        .map_or(1, |part| part.chars().count() + 1);
    let key = text
        .get(line_start..)
        .and_then(|rest| rest.lines().next())
        .and_then(|line| line.split_once('='))
        .map(|(key, _)| key.trim())
        .filter(|key| {
            !key.is_empty()
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        });
    let message = match key {
        Some(key) => format!("строка {line}, столбец {column} ({key}): ошибка синтаксиса TOML"),
        None => format!("строка {line}, столбец {column}: ошибка синтаксиса TOML"),
    };
    Error::Parse(message)
}

fn subscription_header_lines(lines: &[String]) -> Vec<usize> {
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.trim_start().starts_with("[[subscription]]"))
        .map(|(index, _)| index)
        .collect()
}

/// Материализует явные `name` у безымянных подписок по номерам до правки. Иначе
/// перестановка или удаление подписки меняет имя соседней: `main`, `backup`, `3`…
/// считаются по позиции.
fn materialize_subscription_names(text: &str) -> Result<String, Error> {
    let mut doc = parse_document(text)?;
    let Some(tables) = doc.get("subscription").and_then(Item::as_array_of_tables) else {
        return Ok(text.to_owned());
    };
    let resolved: Vec<Option<String>> = tables
        .iter()
        .enumerate()
        .map(|(index, table)| {
            table
                .get("name")
                .is_none()
                .then(|| subscription_name(index, table))
        })
        .collect();
    if resolved.iter().all(Option::is_none) {
        return Ok(text.to_owned());
    }
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let headers = subscription_header_lines(&lines);
    if headers.len() == tables.len() {
        for (index, header) in headers.iter().enumerate().rev() {
            let Some(name) = &resolved[index] else {
                continue;
            };
            let indent: String = lines[*header]
                .chars()
                .take_while(|c| c.is_whitespace())
                .collect();
            let value = string_value(name).to_string();
            lines.insert(*header + 1, format!("{indent}name = {value}"));
        }
        return Ok(join(text, &lines));
    }
    // Заголовки записаны нестандартно: имена всё равно нужны, правим таблицы через toml_edit.
    let Some(subscriptions) = doc
        .as_table_mut()
        .get_mut("subscription")
        .and_then(Item::as_array_of_tables_mut)
    else {
        return Ok(text.to_owned());
    };
    for (index, table) in subscriptions.iter_mut().enumerate() {
        if let Some(name) = resolved.get(index).and_then(Option::as_deref) {
            set(table, "name", string_value(name));
        }
    }
    Ok(doc.to_string())
}

/// Записан ли ключ в файле (а не взят по умолчанию). Закомментированный образец — не запись.
pub fn has_key(text: &str, target: &Target, key: &str) -> bool {
    let Ok(doc) = parse_document(text) else {
        return false;
    };
    match target {
        Target::Table(name) => doc
            .get(name)
            .and_then(Item::as_table)
            .is_some_and(|table| table.contains_key(key)),
        Target::Subscription(name) => doc
            .get("subscription")
            .and_then(Item::as_array_of_tables)
            .is_some_and(|subscriptions| {
                subscriptions.iter().enumerate().any(|(index, table)| {
                    subscription_name(index, table) == *name && table.contains_key(key)
                })
            }),
    }
}

/// Применяет изменения к тексту файла. Комментарии и порядок сохраняются.
pub fn apply(text: &str, changes: &[Change]) -> Result<String, Error> {
    let mut text = text.to_owned();
    for change in changes {
        match (&change.target, &change.value) {
            (Target::Table(table), Some(value)) => {
                text = uncomment(&text, table, change.key, &value.to_string());
            }
            (Target::Table(table), None) => text = comment_out(&text, table, change.key),
            (Target::Subscription(name), None) => {
                text = comment_out_subscription(&text, name, change.key)?;
            }
            (Target::Subscription(_), Some(_)) => {}
        }
    }
    let mut doc = parse_document(&text)?;
    for change in changes {
        match &change.target {
            Target::Table(name) => {
                if change.value.is_none() {
                    let table = doc
                        .as_table_mut()
                        .get_mut(name)
                        .and_then(Item::as_table_mut);
                    if let Some(table) = table {
                        remove(table, change.key);
                    }
                    continue;
                }
                let Some(table) = doc
                    .as_table_mut()
                    .entry(name)
                    .or_insert(toml_edit::table())
                    .as_table_mut()
                else {
                    return Err(Error::Parse(format!("[{name}] — не таблица")));
                };
                put(table, change.key, change.value.as_ref());
            }
            Target::Subscription(name) => {
                let subscriptions = doc
                    .as_table_mut()
                    .get_mut("subscription")
                    .and_then(Item::as_array_of_tables_mut)
                    .ok_or_else(|| Error::NoSubscription(name.clone()))?;
                let mut found = None;
                for (index, table) in subscriptions.iter_mut().enumerate() {
                    if subscription_name(index, table) == *name {
                        found = Some(table);
                        break;
                    }
                }
                let table = found.ok_or_else(|| Error::NoSubscription(name.clone()))?;
                put(table, change.key, change.value.as_ref());
            }
        }
    }
    Ok(doc.to_string())
}

fn put(table: &mut Table, key: &str, value: Option<&Value>) {
    match value {
        Some(value) => set(table, key, value.clone()),
        None => remove(table, key),
    }
}

/// Убирает ключ вместе с его комментариями. Пустую таблицу не удаляет: её заголовок
/// мог быть нужен другим ключам или читателю файла.
fn remove(table: &mut Table, key: &str) {
    let _ = table.remove(key);
}

/// Значение ключа. Меняется только значение: комментарии над ключом и хвостовой
/// комментарий остаются (`insert` стёр бы их вместе с ключом).
fn set(table: &mut Table, key: &str, value: Value) {
    if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) {
        let mut value = value;
        *value.decor_mut() = old.decor().clone();
        *old = value;
    } else {
        table.insert(key, Item::Value(value));
    }
}

/// Имя таблицы из строки `[name]`; `[[name]]` и прочее — `None`.
fn header_name(trimmed: &str) -> Option<&str> {
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?;
    (!inner.starts_with('[')).then_some(inner.trim())
}

/// Строка начинается с ключа и знака `=`, после которого идёт значение.
fn starts_key(text: &str, key: &str) -> bool {
    text.strip_prefix(key)
        .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('='))
}

/// Раскомментирует образец `# key = …` в таблице `table`, если активного ключа нет.
/// Закомментированный заголовок `# [table]` тоже становится заголовком.
fn uncomment(text: &str, table: &str, key: &str, literal: &str) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let header = format!("[{table}]");
    if !lines.iter().any(|line| line.trim() == header)
        && let Some(line) = lines
            .iter_mut()
            .find(|line| line.trim() == format!("# {header}"))
    {
        *line = header;
    }
    let mut section = String::new();
    let mut active = false;
    for line in &lines {
        let trimmed = line.trim();
        if let Some(name) = header_name(trimmed) {
            section.clear();
            section.push_str(name);
        } else if section == table && starts_key(trimmed, key) {
            active = true;
        }
    }
    if active {
        return join(text, &lines);
    }
    section.clear();
    for line in &mut lines {
        let trimmed = line.trim().to_owned();
        if let Some(name) = header_name(&trimmed) {
            section.clear();
            section.push_str(name);
            continue;
        }
        if section != table {
            continue;
        }
        let Some(body) = trimmed.strip_prefix('#') else {
            continue;
        };
        if starts_key(body.trim_start(), key) {
            let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
            *line = format!("{indent}{key} = {literal}");
            break;
        }
    }
    join(text, &lines)
}

/// Убирает активный ключ `key` из таблицы `table`, оставляя его строку закомментированной:
/// так файл выглядит как образец по умолчанию, а соседние комментарии остаются на месте.
/// Ключ в несколько строк не трогается: для таких значений raycat сам не пишет.
fn comment_out(text: &str, table: &str, key: &str) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut section = String::new();
    for line in &mut lines {
        let trimmed = line.trim().to_owned();
        if trimmed.starts_with('[') {
            header_name(&trimmed)
                .unwrap_or_default()
                .clone_into(&mut section);
            continue;
        }
        if section == table && starts_key(&trimmed, key) {
            comment(line);
            break;
        }
    }
    join(text, &lines)
}

/// То же для ключа подписки `name`: её строка становится образцом, соседние строки и
/// комментарии остаются. Массив на несколько строк закомментируется целиком.
fn comment_out_subscription(text: &str, name: &str, key: &str) -> Result<String, Error> {
    let doc = parse_document(text)?;
    let tables = doc
        .get("subscription")
        .and_then(Item::as_array_of_tables)
        .ok_or_else(|| Error::NoSubscription(name.to_owned()))?;
    let index = tables
        .iter()
        .enumerate()
        .position(|(index, table)| subscription_name(index, table) == name)
        .ok_or_else(|| Error::NoSubscription(name.to_owned()))?;
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let headers = subscription_header_lines(&lines);
    if headers.len() != tables.len() {
        return Err(Error::Parse(
            "заголовки [[subscription]] записаны нестандартно, маска не снята".to_owned(),
        ));
    }
    let Some(&header) = headers.get(index) else {
        return Err(Error::NoSubscription(name.to_owned()));
    };
    let end = lines[header + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with('['))
        .map_or(lines.len(), |offset| header + 1 + offset);
    let Some(start) = (header + 1..end).find(|&number| starts_key(lines[number].trim(), key))
    else {
        return Ok(join(text, &lines));
    };
    let mut last = start;
    if opens_array(lines[start].trim()) {
        while last + 1 < end {
            last += 1;
            if closes_array(lines[last].trim()) {
                break;
            }
        }
    }
    for line in &mut lines[start..=last] {
        comment(line);
    }
    Ok(join(text, &lines))
}

/// Строка становится комментарием, отступ остаётся на месте.
fn comment(line: &mut String) {
    let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
    let trimmed = line.trim().to_owned();
    *line = format!("{indent}# {trimmed}");
}

/// Значение начато массивом `[`, который не закрыт на этой строке.
fn opens_array(trimmed: &str) -> bool {
    trimmed
        .split_once('=')
        .is_some_and(|(_, value)| value.trim_start().starts_with('[') && !closes_array(value))
}

/// В строке есть `]` вне строки в кавычках: массив закрыт.
fn closes_array(text: &str) -> bool {
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '"' => quoted = !quoted,
            ']' if !quoted => return true,
            _ => {}
        }
    }
    false
}

/// Переставляет блок `[[subscription]]` с именем `name` на место `to` (с нуля). Блоки идут
/// подряд; комментарии сразу над заголовком едут вместе с блоком, пустые строки между
/// блоками остаются на своих местах.
pub fn move_subscription(text: &str, name: &str, to: usize) -> Result<String, Error> {
    let text = materialize_subscription_names(text)?;
    let doc = parse_document(&text)?;
    let tables = doc
        .get("subscription")
        .and_then(Item::as_array_of_tables)
        .ok_or_else(|| Error::NoSubscription(name.to_owned()))?;
    let names: Vec<String> = tables
        .iter()
        .enumerate()
        .map(|(index, table)| subscription_name(index, table))
        .collect();
    let from = names
        .iter()
        .position(|candidate| candidate == name)
        .ok_or_else(|| Error::NoSubscription(name.to_owned()))?;
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let headers = subscription_header_lines(&lines);
    if headers.len() != names.len() {
        return Err(Error::Parse(
            "заголовки [[subscription]] записаны нестандартно, подписки не переставлены".to_owned(),
        ));
    }
    let last = headers[headers.len() - 1];
    let next_table = lines[last + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with('['))
        .map_or(lines.len(), |offset| last + 1 + offset);
    let mut tail = next_table;
    while tail > last + 1 && lines[tail - 1].trim_start().starts_with('#') {
        tail -= 1;
    }
    let mut starts = Vec::with_capacity(headers.len());
    for (index, header) in headers.iter().enumerate() {
        let floor = if index == 0 {
            0
        } else {
            headers[index - 1] + 1
        };
        let mut start = *header;
        while start > floor && lines[start - 1].trim_start().starts_with('#') {
            start -= 1;
        }
        starts.push(start);
    }
    // Каждый блок: (начало, конец содержимого, конец вместе с пустыми строками).
    let mut blocks = Vec::with_capacity(headers.len());
    for (index, header) in headers.iter().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(tail);
        let mut content_end = end;
        while content_end > header + 1 && lines[content_end - 1].trim().is_empty() {
            content_end -= 1;
        }
        blocks.push((starts[index], content_end, end));
    }
    let mut order: Vec<usize> = (0..blocks.len()).collect();
    let moved = order.remove(from);
    order.insert(to.min(order.len()), moved);
    let mut out: Vec<String> = lines[..blocks[0].0].to_vec();
    for (slot, source) in order.iter().enumerate() {
        let (start, content_end, _) = blocks[*source];
        out.extend_from_slice(&lines[start..content_end]);
        let (_, slot_content_end, slot_end) = blocks[slot];
        out.extend_from_slice(&lines[slot_content_end..slot_end]);
    }
    out.extend_from_slice(&lines[tail..]);
    let result = join(&text, &out);
    let _ = parse_document(&result)?;
    Ok(result)
}

fn join(text: &str, lines: &[String]) -> String {
    let mut out = lines.join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Одно своё правило маршрутизации; строки проходят обычную проверку конфига.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleEdit {
    pub action: String,
    pub domains: Vec<String>,
    pub ips: Vec<String>,
}

fn string_value(text: &str) -> Value {
    Value::from(text)
}

fn strings_value(items: &[String]) -> Value {
    let mut array = Array::new();
    for item in items {
        array.push(item.as_str());
    }
    Value::Array(array)
}

/// Добавляет блок `[[subscription]]` в конец списка; имя должно быть свободным.
pub fn add_subscription(
    text: &str,
    name: &str,
    url: &str,
    app: &str,
    platform: &str,
) -> Result<String, Error> {
    let mut doc = parse_document(text)?;
    let root = doc.as_table_mut();
    let subscriptions = root
        .entry("subscription")
        .or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .ok_or_else(|| Error::Parse("[[subscription]] — не список таблиц".to_owned()))?;
    if subscriptions
        .iter()
        .enumerate()
        .any(|(index, table)| subscription_name(index, table) == name)
    {
        return Err(Error::SubscriptionExists(name.to_owned()));
    }
    let mut table = Table::new();
    table.insert("name", Item::Value(string_value(name)));
    table.insert("url", Item::Value(string_value(url)));
    table.insert("app", Item::Value(string_value(app)));
    table.insert("platform", Item::Value(string_value(platform)));
    subscriptions.push(table);
    Ok(doc.to_string())
}

/// Меняет ссылку, приложение или платформу существующей подписки. `None` оставляет поле
/// как есть; при смене ссылки ключ `url_file` убирается, иначе в файле две ссылки.
pub fn edit_subscription(
    text: &str,
    name: &str,
    url: Option<&str>,
    app: Option<&str>,
    platform: Option<&str>,
) -> Result<String, Error> {
    let mut doc = parse_document(text)?;
    let subscriptions = doc
        .as_table_mut()
        .get_mut("subscription")
        .and_then(Item::as_array_of_tables_mut)
        .ok_or_else(|| Error::NoSubscription(name.to_owned()))?;
    let index = subscriptions
        .iter()
        .enumerate()
        .position(|(index, table)| subscription_name(index, table) == name)
        .ok_or_else(|| Error::NoSubscription(name.to_owned()))?;
    let table = subscriptions
        .get_mut(index)
        .ok_or_else(|| Error::NoSubscription(name.to_owned()))?;
    if let Some(url) = url {
        set(table, "url", string_value(url));
        let _ = table.remove("url_file");
    }
    if let Some(app) = app {
        set(table, "app", string_value(app));
    }
    if let Some(platform) = platform {
        set(table, "platform", string_value(platform));
    }
    Ok(doc.to_string())
}

/// Удаляет блок подписки с её именем. Последняя подписка не даст разобрать конфиг, и
/// проверка после правки вернёт понятную ошибку до записи файла.
pub fn remove_subscription(text: &str, name: &str) -> Result<String, Error> {
    let text = materialize_subscription_names(text)?;
    let mut doc = parse_document(&text)?;
    let root = doc.as_table_mut();
    let subscriptions = root
        .get_mut("subscription")
        .and_then(Item::as_array_of_tables_mut)
        .ok_or_else(|| Error::NoSubscription(name.to_owned()))?;
    let index = subscriptions
        .iter()
        .enumerate()
        .position(|(index, table)| subscription_name(index, table) == name)
        .ok_or_else(|| Error::NoSubscription(name.to_owned()))?;
    let _ = subscriptions.remove(index);
    if subscriptions.is_empty() {
        let _ = root.remove("subscription");
    }
    Ok(doc.to_string())
}

fn table_texts(table: &Table, key: &str) -> Vec<String> {
    table
        .get(key)
        .and_then(Item::as_value)
        .and_then(Value::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn table_action(table: &Table) -> String {
    table
        .get("action")
        .and_then(Item::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn same_rule(table: &Table, rule: &RuleEdit) -> bool {
    table_action(table) == rule.action
        && table_texts(table, "domains") == rule.domains
        && table_texts(table, "ips") == rule.ips
}

fn rule_table(rule: &RuleEdit) -> Table {
    let mut table = Table::new();
    fill_rule(&mut table, rule);
    table
}

fn fill_rule(table: &mut Table, rule: &RuleEdit) {
    if rule.domains.is_empty() {
        let _ = table.remove("domains");
    } else {
        set(table, "domains", strings_value(&rule.domains));
    }
    if rule.ips.is_empty() {
        let _ = table.remove("ips");
    } else {
        set(table, "ips", strings_value(&rule.ips));
    }
    set(table, "action", string_value(&rule.action));
}

/// Заменяет список `[[routing.rule]]`, по возможности сохраняя блоки и комментарии
/// неизменившихся правил.
pub fn set_rules(text: &str, rules: &[RuleEdit]) -> Result<String, Error> {
    let mut doc = parse_document(text)?;
    let old: Vec<Table> = doc
        .get("routing")
        .and_then(Item::as_table)
        .and_then(|routing| routing.get("rule"))
        .and_then(Item::as_array_of_tables)
        .map(|tables| tables.iter().cloned().collect())
        .unwrap_or_default();
    let mut used = vec![false; old.len()];
    let mut result: Vec<Option<Table>> = vec![None; rules.len()];
    for (index, rule) in rules.iter().enumerate() {
        if let Some(position) = old
            .iter()
            .enumerate()
            .position(|(position, table)| !used[position] && same_rule(table, rule))
        {
            used[position] = true;
            result[index] = Some(old[position].clone());
        }
    }
    let remaining: Vec<Table> = old
        .into_iter()
        .enumerate()
        .filter_map(|(index, table)| (!used[index]).then_some(table))
        .collect();
    let mut remaining = remaining.into_iter();
    for (index, rule) in rules.iter().enumerate() {
        if result[index].is_some() {
            continue;
        }
        if let Some(mut table) = remaining.next() {
            fill_rule(&mut table, rule);
            result[index] = Some(table);
        } else {
            result[index] = Some(rule_table(rule));
        }
    }
    let mut tables = ArrayOfTables::new();
    for table in result.into_iter().flatten() {
        tables.push(table);
    }
    let root = doc.as_table_mut();
    let routing = root
        .entry("routing")
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .ok_or_else(|| Error::Parse("[routing] — не таблица".to_owned()))?;
    if tables.is_empty() {
        let _ = routing.remove("rule");
    } else {
        routing.insert("rule", Item::ArrayOfTables(tables));
    }
    Ok(doc.to_string())
}

/// Пишет файл через временный файл рядом с настоящим файлом и атомарную замену
/// (`renameat2`) поверх него. Читатель видит либо старый, либо новый файл. Обычный
/// пользователь сохраняет симлинк: пишется файл, на который он указывает. Root по
/// ссылкам не ходит: путь и каталог открываются через `openat`/`O_NOFOLLOW`, временный
/// файл создаётся и переименовывается относительно дескриптора проверенного каталога.
/// Временный файл получает случайное имя и права 0600 сразу; владелец и права
/// выставляются через `fchown`/`fchmod` на открытом fd до переименования. Файл только
/// для чтения — понятная ошибка.
pub fn write(path: &Path, text: &str) -> Result<(), Error> {
    write_with_root(path, text, effective_root())
}

fn write_with_root(path: &Path, text: &str, root: bool) -> Result<(), Error> {
    if root {
        write_root(path, text.as_bytes())
    } else {
        write_user(path, text.as_bytes())
    }
}

fn write_user(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let (target, meta) = writable_target(path)?;
    // Остаток временного файла старой версии с фиксированным именем не блокирует запись.
    let _ = fs::remove_file(target.with_extension("raycat-tmp"));
    let (tmp, file) = create_tmp(&target).map_err(|error| classify(&target, &error))?;
    let result = replace(&target, &tmp, file, bytes, &meta);
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[allow(unsafe_code)]
fn effective_root() -> bool {
    // SAFETY: geteuid не имеет побочных эффектов и не обращается к памяти процесса.
    unsafe { libc::geteuid() == 0 }
}

fn write_root(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let target = root_target(path)?;
    write_safe_parent(&target.parent, &target.meta, bytes)
}

/// Атомарно пишет приватный файл (0600) по пути, создавая его при отсутствии и
/// заменяя существующий. Для root действует та же политика, что у [`write`]: путь и
/// каталог открываются через `openat`/`O_NOFOLLOW`, временный файл создаётся и
/// переименовывается относительно дескриптора проверенного каталога, файл и каталог
/// синхронизируются; символические ссылки и небезопасные каталоги отклоняются.
/// Обычный пользователь пишет файл обычным образом (через временный файл и `rename`).
pub fn write_private(path: &Path, bytes: &[u8], root: bool) -> Result<(), Error> {
    if root {
        write_private_root(path, bytes)
    } else {
        write_private_user(path, bytes)
    }
}

fn write_private_user(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let target = private_target_user(path)?;
    let (tmp, mut file) = create_tmp(&target).map_err(|error| classify(&target, &error))?;
    let fail = |error: io::Error| classify(&target, &error);
    let result = (|| {
        file.write_all(bytes).map_err(fail)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(fail)?;
        file.sync_all().map_err(fail)?;
        rename_atomic(&tmp, &target).map_err(fail)?;
        drop(file);
        let dir = parent_dir(&target);
        fs::File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(fail)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Существующий файл (в том числе цель символической ссылки) пишется по раскрытому
/// пути: проверяются права и отдельное монтирование, временный файл создаётся рядом
/// с настоящим файлом, а ссылка остаётся на месте. Висячая ссылка — ошибка, а не
/// новый файл на её месте.
fn private_target_user(path: &Path) -> Result<PathBuf, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => writable_target(path).map(|(target, _)| target),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path.to_path_buf()),
        Err(error) => Err(classify(path, &error)),
    }
}

fn write_private_root(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    secure::create_parent_dirs_root(path).map_err(|error| map_open_error(path, error))?;
    let parent = secure::open_parent_root(path).map_err(|error| map_open_error(path, error))?;
    let meta = match secure::target_metadata(&parent.dir, &parent.name, &parent.display) {
        Ok(meta) => Some(meta),
        Err(OpenError::Io(error)) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(map_open_error(&parent.display, error)),
    };
    if let Some(meta) = &meta {
        if meta.permissions().readonly() {
            return Err(Error::ReadOnly(parent.display.display().to_string()));
        }
        let dir_meta = parent
            .dir
            .metadata()
            .map_err(|error| Error::Io(format!("{}: {error}", parent.display.display())))?;
        if single_file_mount(meta.dev(), dir_meta.dev()) {
            return Err(Error::SingleFileMount);
        }
    }
    let legacy = Path::new(&parent.name)
        .with_extension("raycat-tmp")
        .into_os_string();
    let _ = secure::unlink_at(&parent.dir, &legacy);
    let (tmp, file) = create_tmp_at(&parent.dir, &parent.name)
        .map_err(|error| classify(&parent.display, &error))?;
    let result = match meta {
        Some(meta) => replace_root(&parent, &tmp, file, bytes, &meta),
        None => replace_root_new(&parent, &tmp, file, bytes),
    };
    if result.is_err() {
        let _ = secure::unlink_at(&parent.dir, &tmp);
    }
    result
}

fn write_safe_parent(
    parent: &secure::RootParent,
    meta: &fs::Metadata,
    bytes: &[u8],
) -> Result<(), Error> {
    let legacy = Path::new(&parent.name)
        .with_extension("raycat-tmp")
        .into_os_string();
    let _ = secure::unlink_at(&parent.dir, &legacy);
    let (tmp, file) = create_tmp_at(&parent.dir, &parent.name)
        .map_err(|error| classify(&parent.display, &error))?;
    let result = replace_root(parent, &tmp, file, bytes, meta);
    if result.is_err() {
        let _ = secure::unlink_at(&parent.dir, &tmp);
    }
    result
}

/// Можно ли записать файл настроек. Проверка та же, что у `write`: в каталоге создаётся и
/// сразу удаляется временный файл, так видны права каталога и файловая система только для чтения.
pub fn writable(path: &Path) -> Result<(), Error> {
    writable_with_root(path, effective_root())
}

fn writable_with_root(path: &Path, root: bool) -> Result<(), Error> {
    if root {
        let target = root_target(path)?;
        let (tmp, file) = create_tmp_at(&target.parent.dir, &target.parent.name)
            .map_err(|error| classify(&target.parent.display, &error))?;
        drop(file);
        secure::unlink_at(&target.parent.dir, &tmp)
            .map_err(|error| classify(&target.parent.display, &error))
    } else {
        let (target, _) = writable_target(path)?;
        let (tmp, file) = create_tmp(&target).map_err(|error| classify(&target, &error))?;
        drop(file);
        fs::remove_file(&tmp).map_err(|error| classify(&target, &error))
    }
}

struct RootTarget {
    parent: secure::RootParent,
    meta: fs::Metadata,
}

fn root_target(path: &Path) -> Result<RootTarget, Error> {
    let parent = secure::open_parent_root(path).map_err(|error| map_open_error(path, error))?;
    let meta = secure::target_metadata(&parent.dir, &parent.name, &parent.display)
        .map_err(|error| map_open_error(&parent.display, error))?;
    if meta.permissions().readonly() {
        return Err(Error::ReadOnly(parent.display.display().to_string()));
    }
    let dir_meta = parent
        .dir
        .metadata()
        .map_err(|error| Error::Io(format!("{}: {error}", parent.display.display())))?;
    if single_file_mount(meta.dev(), dir_meta.dev()) {
        return Err(Error::SingleFileMount);
    }
    Ok(RootTarget { parent, meta })
}

fn map_open_error(path: &Path, error: OpenError) -> Error {
    match error {
        OpenError::Io(error) => Error::Io(format!("{}: {error}", path.display())),
        OpenError::Insecure(message) => Error::Io(message),
    }
}

/// Настоящий путь файла (симлинк раскрыт) и его метаданные. Файл только для чтения — ошибка.
/// Файл на другом устройстве, чем его каталог, смонтирован отдельно: заменить его нельзя.
fn writable_target(path: &Path) -> Result<(PathBuf, fs::Metadata), Error> {
    let target = fs::canonicalize(path)
        .map_err(|error| Error::Io(format!("{}: {error}", path.display())))?;
    let meta = fs::metadata(&target)
        .map_err(|error| Error::Io(format!("{}: {error}", target.display())))?;
    if meta.permissions().readonly() {
        return Err(Error::ReadOnly(target.display().to_string()));
    }
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let dir_meta =
        fs::metadata(dir).map_err(|error| Error::Io(format!("{}: {error}", dir.display())))?;
    if single_file_mount(meta.dev(), dir_meta.dev()) {
        return Err(Error::SingleFileMount);
    }
    Ok((target, meta))
}

/// Файл и его каталог на разных устройствах: так выглядит одиночный файл, смонтированный в
/// контейнер (`-v ./config.toml:/etc/raycat/config.toml`). `rename` поверх него не пройдёт.
fn single_file_mount(file_dev: u64, dir_dev: u64) -> bool {
    file_dev != dir_dev
}

/// Код ошибки (Linux): EBUSY и EXDEV бывают, когда файл смонтирован в контейнер отдельным
/// файлом и его нельзя заменить, EROFS — файловая система только для чтения.
const EBUSY: i32 = 16;
const EXDEV: i32 = 18;
const EROFS: i32 = 30;

fn classify(target: &Path, error: &io::Error) -> Error {
    match error.raw_os_error() {
        Some(EBUSY | EXDEV) => Error::SingleFileMount,
        Some(EROFS) => Error::ReadOnly(target.display().to_string()),
        _ if error.kind() == io::ErrorKind::PermissionDenied => {
            Error::ReadOnly(target.display().to_string())
        }
        _ => Error::Io(format!("{}: {error}", target.display())),
    }
}

/// Временный файл создаётся сразу с правами 0600: никакой момент, когда он шире.
/// `create_new` — это `O_CREAT|O_EXCL`, плюс явный `O_NOFOLLOW`; чужой файл или
/// символическая ссылка по этому пути не открываются.
fn open_tmp(tmp: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(tmp)
}

fn temp_component(target: Option<&OsStr>) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 8];
    if let Ok(mut random) = fs::File::open("/dev/urandom") {
        let _ = random.read_exact(&mut bytes);
    }
    let random = u64::from_ne_bytes(bytes);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = target.map_or_else(
        || "config".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    format!(".{name}.{}.{random:016x}.{counter}.tmp", std::process::id())
}

/// Каталог для временного файла и fsync: у голого `config.toml` `parent()` — пустой путь.
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn temp_name(target: &Path) -> PathBuf {
    let dir = parent_dir(target);
    dir.join(temp_component(target.file_name()))
}

/// Уникальное имя с `O_EXCL|O_NOFOLLOW`: не переиспользует предсказуемый
/// `config.raycat-tmp` и не открывает подложенную ссылку.
fn create_tmp(target: &Path) -> io::Result<(PathBuf, fs::File)> {
    for _ in 0..16 {
        let tmp = temp_name(target);
        match open_tmp(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "не удалось создать уникальный временный файл",
    ))
}

fn create_tmp_at(dir: &fs::File, target: &OsStr) -> io::Result<(OsString, fs::File)> {
    for _ in 0..16 {
        let tmp = OsString::from(temp_component(Some(target)));
        match secure::create_private_at(dir, &tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "не удалось создать уникальный временный файл",
    ))
}

fn fill_temp(
    file: &mut fs::File,
    bytes: &[u8],
    meta: &fs::Metadata,
    target: &Path,
) -> Result<(), Error> {
    let fail = |error: io::Error| classify(target, &error);
    file.write_all(bytes).map_err(fail)?;
    // Владелец и права меняются на открытом fd, а не по пути: между fchown/fchmod и
    // rename путь tmp подменить нельзя, пока мы держим этот inode.
    keep_owner(file, meta)
        .map_err(|error| Error::Owner(format!("{}: {error}", target.display())))?;
    // Настройки содержат ссылку подписки: права шире 0600 не сохраняем, даже если они
    // были у исходного файла.
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(fail)?;
    file.sync_all().map_err(fail)?;
    Ok(())
}

fn replace(
    target: &Path,
    tmp: &Path,
    mut file: fs::File,
    bytes: &[u8],
    meta: &fs::Metadata,
) -> Result<(), Error> {
    fill_temp(&mut file, bytes, meta, target)?;
    let fail = |error: io::Error| classify(target, &error);
    rename_atomic(tmp, target).map_err(fail)?;
    drop(file);
    let dir = parent_dir(target);
    fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(fail)
}

fn replace_root(
    parent: &secure::RootParent,
    tmp: &OsStr,
    mut file: fs::File,
    bytes: &[u8],
    meta: &fs::Metadata,
) -> Result<(), Error> {
    fill_temp(&mut file, bytes, meta, &parent.display)?;
    let fail = |error: io::Error| classify(&parent.display, &error);
    rename_at(&parent.dir, tmp, &parent.name).map_err(fail)?;
    drop(file);
    parent.dir.sync_all().map_err(fail)
}

fn replace_root_new(
    parent: &secure::RootParent,
    tmp: &OsStr,
    mut file: fs::File,
    bytes: &[u8],
) -> Result<(), Error> {
    let fail = |error: io::Error| classify(&parent.display, &error);
    file.write_all(bytes).map_err(fail)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(fail)?;
    file.sync_all().map_err(fail)?;
    rename_at(&parent.dir, tmp, &parent.name).map_err(fail)?;
    drop(file);
    parent.dir.sync_all().map_err(fail)
}

/// Временный файл принадлежит процессу. Владелец и группа исходного файла переходят на него,
/// иначе после замены файл настроек достаётся пользователю процесса (root в службе).
fn keep_owner(file: &fs::File, meta: &fs::Metadata) -> io::Result<()> {
    let made = file.metadata()?;
    if made.uid() == meta.uid() && made.gid() == meta.gid() {
        return Ok(());
    }
    fchown(file, meta.uid(), meta.gid())
}

#[allow(unsafe_code)]
fn fchown(file: &fs::File, uid: u32, gid: u32) -> io::Result<()> {
    // SAFETY: fchown работает с живым дескриптором и не трогает память процесса.
    let result = unsafe { libc::fchown(file.as_raw_fd(), uid, gid) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Атомарная замена через `renameat2` (Linux): обычный rename поверх цели, но без
/// неявного следования по ссылкам и с единой точкой для будущих флагов.
#[allow(unsafe_code)]
fn rename_atomic(from: &Path, to: &Path) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "путь содержит NUL"))?;
    let to = CString::new(to.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "путь содержит NUL"))?;
    // SAFETY: обе строки — валидные NUL-терминированные пути. Прямой syscall, а не
    // libc::renameat2: у musl нет обёртки с таким именем, символ не линкуется.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            0,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// То же для root-записи: оба имени заменяются относительно одного проверенного
/// дескриптора каталога, поэтому подменить каталог или увести замену по ссылке нельзя.
#[allow(unsafe_code)]
fn rename_at(dir: &fs::File, from: &OsStr, to: &OsStr) -> io::Result<()> {
    let from = CString::new(from.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "имя содержит NUL"))?;
    let to = CString::new(to.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "имя содержит NUL"))?;
    // SAFETY: оба имени — валидные NUL-терминированные строки, dir — живой дескриптор
    // каталога.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            dir.as_raw_fd(),
            from.as_ptr(),
            dir.as_raw_fd(),
            to.as_ptr(),
            0,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../../../deploy/config.example.toml");

    fn comments(text: &str) -> usize {
        text.lines()
            .filter(|line| line.trim_start().starts_with('#'))
            .count()
    }

    #[test]
    fn an_edit_of_the_example_keeps_every_comment() {
        let change = Change {
            target: Target::Table("routing"),
            key: "ru_direct",
            value: Some(Value::from(true)),
        };
        let out = apply(EXAMPLE, &[change]).unwrap();
        assert_eq!(comments(&out), comments(EXAMPLE));
        let doc: DocumentMut = out.parse().unwrap();
        assert_eq!(doc["routing"]["ru_direct"].as_bool(), Some(true));
        assert!(out.starts_with("#:schema"));
    }

    #[test]
    fn a_commented_sample_becomes_the_value_and_its_header_too() {
        let text = "[mode]\ntype = \"proxy\"\n\n# [log]\n# level = \"info\"   # уровень\n";
        let change = Change {
            target: Target::Table("log"),
            key: "level",
            value: Some(Value::from("debug")),
        };
        let out = apply(text, &[change]).unwrap();
        assert!(out.contains("\n[log]\nlevel = \"debug\"\n"), "{out}");
        assert!(!out.contains("# level"), "{out}");
        let doc: DocumentMut = out.parse().unwrap();
        assert_eq!(doc["log"]["level"].as_str(), Some("debug"));
    }

    #[test]
    fn a_missing_key_is_added_to_its_table() {
        let text = "[selection]\nfailures = 3\n";
        let change = Change {
            target: Target::Table("selection"),
            key: "return_delay",
            value: Some(Value::from("10m")),
        };
        let out = apply(text, &[change]).unwrap();
        let doc: DocumentMut = out.parse().unwrap();
        assert_eq!(doc["selection"]["return_delay"].as_str(), Some("10m"));
        assert_eq!(doc["selection"]["failures"].as_integer(), Some(3));
    }

    #[test]
    fn a_subscription_is_found_by_its_name_or_its_order() {
        let text = "[[subscription]]\nurl = \"https://a.example.com/x\"\n\n[[subscription]]\nurl = \"https://b.example.com/x\"\n";
        let mut deny = toml_edit::Array::new();
        deny.push("*Обход*");
        let change = Change {
            target: Target::Subscription("backup".to_owned()),
            key: "deny",
            value: Some(Value::Array(deny)),
        };
        let out = apply(text, &[change]).unwrap();
        let doc: DocumentMut = out.parse().unwrap();
        let subs = doc["subscription"].as_array_of_tables().unwrap();
        assert!(subs.get(0).unwrap().get("deny").is_none());
        let deny = subs.get(1).unwrap()["deny"].as_array().unwrap();
        assert_eq!(deny.get(0).and_then(Value::as_str), Some("*Обход*"));
    }

    #[test]
    fn an_unknown_subscription_is_refused() {
        let change = Change {
            target: Target::Subscription("nope".to_owned()),
            key: "deny",
            value: Some(Value::Array(toml_edit::Array::new())),
        };
        let error = apply(EXAMPLE, &[change]).unwrap_err();
        assert!(error.to_string().contains("«nope» нет"), "{error}");
    }

    #[test]
    fn broken_text_is_not_written_back() {
        let change = Change {
            target: Target::Table("routing"),
            key: "ru_direct",
            value: Some(Value::from(true)),
        };
        assert!(matches!(
            apply("[routing\n", &[change]),
            Err(Error::Parse(_))
        ));
    }

    #[test]
    fn parse_errors_never_expose_secret_source_lines() {
        let url_text = "[[subscription]]\nurl = \"https://sub.example.com/api/SECRETURL\napp = \"happ\"\nplatform = \"windows\"\n";
        let seed_text = "[[subscription]]\nurl = \"https://sub.example.com/x\"\napp = \"happ\"\nplatform = \"windows\"\nseed = \"SECRETSEED\n";
        let change = Change {
            target: Target::Subscription("main".to_owned()),
            key: "deny",
            value: None,
        };
        for text in [url_text, seed_text] {
            let errors = [
                apply(text, std::slice::from_ref(&change)).unwrap_err(),
                add_subscription(text, "backup", "https://b.example.com/x", "incy", "android")
                    .unwrap_err(),
                edit_subscription(text, "main", Some("https://c.example.com/x"), None, None)
                    .unwrap_err(),
                remove_subscription(text, "main").unwrap_err(),
                move_subscription(text, "main", 0).unwrap_err(),
                set_rules(text, &[]).unwrap_err(),
            ];
            for error in errors {
                let message = error.to_string();
                assert!(matches!(&error, Error::Parse(_)), "{error}");
                assert!(
                    !message.contains("SECRETURL") && !message.contains("SECRETSEED"),
                    "{message}"
                );
                assert!(message.contains("ошибка синтаксиса TOML"), "{message}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_write_keeps_the_mode_and_a_read_only_file_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("raycat-edit-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, "old = 1\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        write(&path, "new = 2\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new = 2\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mut readonly = fs::metadata(&path).unwrap().permissions();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly).unwrap();
        let error = write(&path, "x = 3\n").unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("файл настроек только для чтения:"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "new = 2\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("raycat-edit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn the_temporary_file_is_private_from_the_start() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("private-tmp");
        let tmp = dir.join("config.raycat-tmp");
        drop(open_tmp(&tmp).unwrap());
        assert_eq!(
            fs::metadata(&tmp).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // create_new не открывает уже существующий файл и не идёт по ссылке.
        assert!(open_tmp(&tmp).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_the_settings_stays_a_symlink() {
        let dir = scratch("symlink");
        let real = dir.join("real.toml");
        let link = dir.join("config.toml");
        fs::write(&real, "old = 1\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_with_root(&link, "new = 2\n", false).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), "new = 2\n");
        assert!(!dir.join("real.raycat-tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_root_write_rejects_symlinks_and_keeps_them_untouched() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = scratch("root-symlink");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let real = dir.join("real.toml");
        fs::write(&real, "old = 1\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("config.toml");
        symlink(&real, &link).unwrap();
        let error = write_with_root(&link, "new = 2\n", true).unwrap_err();
        assert!(error.to_string().contains("ссылк"), "{error}");
        assert_eq!(fs::read_to_string(&real).unwrap(), "old = 1\n");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(matches!(writable_with_root(&link, true), Err(Error::Io(_))));

        let real_dir = dir.join("real-dir");
        fs::create_dir(&real_dir).unwrap();
        fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let target = real_dir.join("config.toml");
        fs::write(&target, "old = 1\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        let dir_link = dir.join("link-dir");
        symlink(&real_dir, &dir_link).unwrap();
        let error = write_with_root(&dir_link.join("config.toml"), "new = 2\n", true).unwrap_err();
        assert!(error.to_string().contains("ссылк"), "{error}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "old = 1\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_root_write_replaces_a_regular_file_privately() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("root-write");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, "old = 1\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_with_root(&path, "new = 2\n", true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new = 2\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        writable_with_root(&path, true).unwrap();

        let open_dir = dir.join("open");
        fs::create_dir(&open_dir).unwrap();
        fs::set_permissions(&open_dir, fs::Permissions::from_mode(0o777)).unwrap();
        let in_open = open_dir.join("config.toml");
        fs::write(&in_open, "old = 1\n").unwrap();
        fs::set_permissions(&in_open, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(write_with_root(&in_open, "x = 3\n", true).is_err());
        assert_eq!(fs::read_to_string(&in_open).unwrap(), "old = 1\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_root_private_write_creates_files_and_rejects_symlinks() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = scratch("root-private-write");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let nested = dir.join("etc").join("raycat");
        let path = nested.join("config.toml");
        write_private(&path, b"new = 2\n", true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new = 2\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&nested).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let real = dir.join("real.toml");
        fs::write(&real, "old = 1\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link.toml");
        symlink(&real, &link).unwrap();
        let error = write_private(&link, b"bad = 1\n", true).unwrap_err();
        assert!(error.to_string().contains("ссылк"), "{error}");
        assert_eq!(fs::read_to_string(&real).unwrap(), "old = 1\n");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let dangling = dir.join("dangling.toml");
        let missing = dir.join("missing.toml");
        symlink(&missing, &dangling).unwrap();
        let error = write_private(&dangling, b"bad = 1\n", true).unwrap_err();
        assert!(error.to_string().contains("ссылк"), "{error}");
        assert!(!missing.exists());

        let parent_link = dir.join("linked-dir");
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&outside, &parent_link).unwrap();
        assert!(write_private(&parent_link.join("config.toml"), b"x = 1\n", true).is_err());
        assert!(!outside.join("config.toml").exists());

        let user_path = dir.join("user.toml");
        write_private(&user_path, b"user = 1\n", false).unwrap();
        assert_eq!(fs::read_to_string(&user_path).unwrap(), "user = 1\n");
        assert_eq!(
            fs::metadata(&user_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_user_private_write_preserves_symlinks_and_checks_the_target() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = scratch("user-private-write");
        let real_dir = dir.join("real-dir");
        fs::create_dir(&real_dir).unwrap();
        let real = real_dir.join("real.toml");
        fs::write(&real, "old = 1\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("config.toml");
        symlink(&real, &link).unwrap();

        write_private(&link, b"new = 2\n", false).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), "new = 2\n");
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(fs::read_dir(&real_dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));

        fs::set_permissions(&real, fs::Permissions::from_mode(0o400)).unwrap();
        let error = write_private(&link, b"bad = 1\n", false).unwrap_err();
        assert!(matches!(error, Error::ReadOnly(_)), "{error}");
        assert_eq!(fs::read_to_string(&real).unwrap(), "new = 2\n");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let dangling = dir.join("dangling.toml");
        let missing = dir.join("missing.toml");
        symlink(&missing, &dangling).unwrap();
        let error = write_private(&dangling, b"bad = 1\n", false).unwrap_err();
        assert!(matches!(error, Error::Io(_)), "{error}");
        assert!(!missing.exists());
        assert!(
            fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let new_path = dir.join("new.toml");
        write_private(&new_path, b"fresh = 1\n", false).unwrap();
        assert_eq!(fs::read_to_string(&new_path).unwrap(), "fresh = 1\n");
        assert_eq!(
            fs::metadata(&new_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let existing = dir.join("existing.toml");
        fs::write(&existing, "old = 1\n").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&existing, b"updated = 1\n", false).unwrap();
        assert_eq!(fs::read_to_string(&existing).unwrap(), "updated = 1\n");
        assert_eq!(
            fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o400)).unwrap();
        let error = write_private(&existing, b"bad = 2\n", false).unwrap_err();
        assert!(matches!(error, Error::ReadOnly(_)), "{error}");
        assert_eq!(fs::read_to_string(&existing).unwrap(), "updated = 1\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bare_relative_file_syncs_the_current_directory() {
        assert_eq!(parent_dir(Path::new("config.toml")), Path::new("."));
        assert_eq!(parent_dir(Path::new("dir/config.toml")), Path::new("dir"));
    }

    #[cfg(unix)]
    #[test]
    fn a_leftover_temporary_file_does_not_block_a_write() {
        let dir = scratch("leftover");
        let path = dir.join("config.toml");
        fs::write(&path, "old = 1\n").unwrap();
        fs::write(dir.join("config.raycat-tmp"), "stale").unwrap();
        write(&path, "new = 2\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new = 2\n");
        assert!(!dir.join("config.raycat-tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_write_keeps_the_owner_and_narrows_the_mode_to_0600() {
        use std::os::unix::fs::MetadataExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("owner");
        let path = dir.join("config.toml");
        fs::write(&path, "old = 1\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let before = fs::metadata(&path).unwrap();
        write(&path, "new = 2\n").unwrap();
        let after = fs::metadata(&path).unwrap();
        assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
        assert_eq!(after.mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), "new = 2\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_removed_key_becomes_a_commented_sample_and_its_neighbours_stay() {
        let text =
            "[xray]\n# сколько соединений\nxhttp_connections = 4   # быстрее\npath = \"/x\"\n";
        let change = Change {
            target: Target::Table("xray"),
            key: "xhttp_connections",
            value: None,
        };
        let out = apply(text, &[change]).unwrap();
        assert_eq!(
            out,
            "[xray]\n# сколько соединений\n# xhttp_connections = 4   # быстрее\npath = \"/x\"\n"
        );
    }

    #[test]
    fn removing_from_a_missing_table_adds_nothing() {
        let text = "[routing]\nru_direct = true\n";
        let change = Change {
            target: Target::Table("xray"),
            key: "xhttp_connections",
            value: None,
        };
        assert_eq!(apply(text, &[change]).unwrap(), text);
    }

    #[cfg(unix)]
    #[test]
    fn writable_says_so_without_touching_the_file() {
        let dir = scratch("writable");
        let path = dir.join("config.toml");
        fs::write(&path, "old = 1\n").unwrap();
        assert!(writable(&path).is_ok());
        let mut readonly = fs::metadata(&path).unwrap().permissions();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly).unwrap();
        assert!(matches!(writable(&path), Err(Error::ReadOnly(_))));
        assert_eq!(fs::read_to_string(&path).unwrap(), "old = 1\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_subscription_moves_with_its_comments_and_the_rest_stays() {
        let text = "[routing]\nru_direct = false\n\n# основная\n[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/x\"\n\n# резервная\n[[subscription]]\nname = \"backup\"\nurl = \"https://b.example.com/x\"\n\n[xray]\npath = \"/x\"\n";
        let out = move_subscription(text, "backup", 0).unwrap();
        let expected = "[routing]\nru_direct = false\n\n# резервная\n[[subscription]]\nname = \"backup\"\nurl = \"https://b.example.com/x\"\n\n# основная\n[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/x\"\n\n[xray]\npath = \"/x\"\n";
        assert_eq!(out, expected);
        let back = move_subscription(&out, "main", 0).unwrap();
        assert_eq!(back, text);
    }

    #[test]
    fn moving_an_unknown_subscription_is_refused() {
        let text = "[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/x\"\n";
        assert!(matches!(
            move_subscription(text, "nope", 0),
            Err(Error::NoSubscription(_))
        ));
    }

    #[test]
    fn moving_unnamed_subscriptions_keeps_provider_names() {
        let text = "[[subscription]]\nurl = \"https://a.example.com/x\"\n\n# вторая\n[[subscription]]\nurl = \"https://b.example.com/x\"\n";
        let moved = move_subscription(text, "backup", 0).unwrap();
        let doc: DocumentMut = moved.parse().unwrap();
        let tables = doc["subscription"].as_array_of_tables().unwrap();
        assert_eq!(
            tables.get(0).unwrap().get("name").and_then(Item::as_str),
            Some("backup")
        );
        assert_eq!(
            tables.get(0).unwrap().get("url").and_then(Item::as_str),
            Some("https://b.example.com/x")
        );
        assert_eq!(
            tables.get(1).unwrap().get("name").and_then(Item::as_str),
            Some("main")
        );
        assert_eq!(
            tables.get(1).unwrap().get("url").and_then(Item::as_str),
            Some("https://a.example.com/x")
        );
        assert!(moved.contains("# вторая"), "{moved}");
        let again = move_subscription(&moved, "main", 1).unwrap();
        assert_eq!(again.matches("name = \"main\"").count(), 1, "{again}");
        assert_eq!(again.matches("name = \"backup\"").count(), 1, "{again}");
    }

    #[test]
    fn removing_unnamed_subscriptions_keeps_provider_names() {
        let text = "[[subscription]]\nurl = \"https://a.example.com/x\"\n\n[[subscription]]\nurl = \"https://b.example.com/x\"\n\n[[subscription]]\nurl = \"https://c.example.com/x\"\n";
        let removed = remove_subscription(text, "backup").unwrap();
        let doc: DocumentMut = removed.parse().unwrap();
        let tables = doc["subscription"].as_array_of_tables().unwrap();
        let entries: Vec<_> = tables
            .iter()
            .map(|table| {
                (
                    table.get("name").and_then(Item::as_str),
                    table.get("url").and_then(Item::as_str),
                )
            })
            .collect();
        assert_eq!(
            entries,
            vec![
                (Some("main"), Some("https://a.example.com/x")),
                (Some("3"), Some("https://c.example.com/x")),
            ]
        );

        let removed_first = remove_subscription(text, "main").unwrap();
        let doc: DocumentMut = removed_first.parse().unwrap();
        let tables = doc["subscription"].as_array_of_tables().unwrap();
        assert_eq!(
            tables.get(0).unwrap().get("name").and_then(Item::as_str),
            Some("backup")
        );
        assert_eq!(
            tables.get(1).unwrap().get("name").and_then(Item::as_str),
            Some("3")
        );
    }

    #[test]
    fn moving_and_removing_mixed_names_do_not_collide() {
        let text = "[[subscription]]\nurl = \"https://a.example.com/x\"\n\n[[subscription]]\nname = \"backup\"\nurl = \"https://b.example.com/x\"\n";
        let moved = move_subscription(text, "backup", 0).unwrap();
        let doc: DocumentMut = moved.parse().unwrap();
        let names: Vec<_> = doc["subscription"]
            .as_array_of_tables()
            .unwrap()
            .iter()
            .filter_map(|table| table.get("name").and_then(Item::as_str))
            .collect();
        assert_eq!(names, vec!["backup", "main"]);

        let three = "[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/x\"\n\n[[subscription]]\nname = \"backup\"\nurl = \"https://b.example.com/x\"\n\n[[subscription]]\nurl = \"https://c.example.com/x\"\n";
        let removed = remove_subscription(three, "main").unwrap();
        let doc: DocumentMut = removed.parse().unwrap();
        let names: Vec<_> = doc["subscription"]
            .as_array_of_tables()
            .unwrap()
            .iter()
            .filter_map(|table| table.get("name").and_then(Item::as_str))
            .collect();
        assert_eq!(names, vec!["backup", "3"]);
    }

    #[test]
    fn a_busy_or_cross_device_rename_says_the_file_is_mounted_alone() {
        let target = Path::new("/etc/raycat/config.toml");
        let busy = classify(target, &io::Error::from_raw_os_error(16));
        assert!(matches!(busy, Error::SingleFileMount));
        let cross = classify(target, &io::Error::from_raw_os_error(18));
        assert!(cross.to_string().contains("смонтирован отдельным файлом"));
    }

    #[test]
    fn a_file_on_another_device_than_its_directory_is_a_single_file_mount() {
        assert!(single_file_mount(7, 3));
        assert!(!single_file_mount(3, 3));
    }

    #[test]
    fn a_read_only_filesystem_says_the_file_is_read_only() {
        let target = Path::new("/etc/raycat/config.toml");
        let error = classify(target, &io::Error::from_raw_os_error(30));
        assert!(matches!(error, Error::ReadOnly(_)), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_that_takes_no_new_file_is_refused_before_the_save() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("dir-readonly");
        let path = dir.join("config.toml");
        fs::write(&path, "old = 1\n").unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        // Root пишет и в каталог без прав: тогда отказа нет и проверять нечего.
        let privileged = open_tmp(&dir.join("probe")).is_ok();
        let _ = fs::remove_file(dir.join("probe"));
        if !privileged {
            assert!(matches!(writable(&path), Err(Error::ReadOnly(_))));
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "old = 1\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_emptied_mask_becomes_a_commented_sample_and_its_neighbours_stay() {
        let text = "[routing]\nru_direct = true\n\n[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/x\"\n# маски\ndeny = [\"*Info*\"]   # скрыть\npriority = [\"*NL*\"]\n\n[xray]\npath = \"/x\"\n";
        let change = Change {
            target: Target::Subscription("main".to_owned()),
            key: "deny",
            value: None,
        };
        let out = apply(text, &[change]).unwrap();
        assert_eq!(
            out,
            "[routing]\nru_direct = true\n\n[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/x\"\n# маски\n# deny = [\"*Info*\"]   # скрыть\npriority = [\"*NL*\"]\n\n[xray]\npath = \"/x\"\n"
        );
    }

    #[test]
    fn an_emptied_multi_line_mask_is_commented_out_whole() {
        let text = "[[subscription]]\nname = \"main\"\ndeny = [\n  \"*Info*\",\n  \"*[NL]*\",\n]\npriority = [\"*NL*\"]\n";
        let change = Change {
            target: Target::Subscription("main".to_owned()),
            key: "deny",
            value: None,
        };
        let out = apply(text, &[change]).unwrap();
        assert_eq!(
            out,
            "[[subscription]]\nname = \"main\"\n# deny = [\n  # \"*Info*\",\n  # \"*[NL]*\",\n# ]\npriority = [\"*NL*\"]\n"
        );
    }

    #[test]
    fn an_emptied_mask_that_is_not_in_the_file_changes_nothing() {
        let text = "[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/x\"\n";
        let change = Change {
            target: Target::Subscription("main".to_owned()),
            key: "deny",
            value: None,
        };
        assert_eq!(apply(text, &[change]).unwrap(), text);
    }

    #[test]
    fn an_emptied_mask_of_an_unknown_subscription_is_refused() {
        let change = Change {
            target: Target::Subscription("nope".to_owned()),
            key: "deny",
            value: None,
        };
        assert!(matches!(
            apply(EXAMPLE, &[change]),
            Err(Error::NoSubscription(_))
        ));
    }

    #[test]
    fn subscriptions_can_be_added_edited_and_removed() {
        let text = "# файл\n[[subscription]]\nname = \"main\"\nurl = \"https://a.example.com/x\"\napp = \"happ\"\nplatform = \"windows\"\n";
        let added =
            add_subscription(text, "backup", "https://b.example.com/y", "incy", "android").unwrap();
        assert!(added.contains("# файл"));
        assert!(added.contains("name = \"backup\""));
        assert!(added.contains("url = \"https://b.example.com/y\""));
        assert!(matches!(
            add_subscription(text, "main", "https://c.example.com/z", "happ", "windows"),
            Err(Error::SubscriptionExists(name)) if name == "main"
        ));
        let edited = edit_subscription(
            &added,
            "main",
            Some("https://new.example.com/q"),
            Some("incy"),
            Some("android"),
        )
        .unwrap();
        assert!(edited.contains("url = \"https://new.example.com/q\""));
        assert!(edited.contains("app = \"incy\""));
        assert!(edited.contains("# файл"));
        let removed = remove_subscription(&edited, "backup").unwrap();
        assert!(!removed.contains("name = \"backup\""));
        assert!(matches!(
            remove_subscription(&removed, "nope"),
            Err(Error::NoSubscription(_))
        ));
        let empty = remove_subscription(&removed, "main").unwrap();
        assert!(!empty.contains("[[subscription]]"));
    }

    #[test]
    fn editing_a_url_file_subscription_replaces_the_file_source() {
        let text = "[[subscription]]\nname = \"main\"\nurl_file = \"/etc/link\"\napp = \"happ\"\nplatform = \"windows\"\n";
        let out =
            edit_subscription(text, "main", Some("https://a.example.com/x"), None, None).unwrap();
        assert!(out.contains("url = \"https://a.example.com/x\""));
        assert!(!out.contains("url_file"));
    }

    #[test]
    fn routing_rules_are_replaced_keeping_unchanged_blocks() {
        let text = "[routing]\nru_direct = true\n\n# первое правило\n[[routing.rule]]\ndomains = [\"example.com\"]\naction = \"direct\"\n\n# второе правило\n[[routing.rule]]\nips = [\"10.0.0.0/8\"]\naction = \"block\"\n";
        let rules = vec![
            RuleEdit {
                action: "direct".to_owned(),
                domains: vec!["example.com".to_owned()],
                ips: Vec::new(),
            },
            RuleEdit {
                action: "proxy".to_owned(),
                domains: vec!["*.example.org".to_owned()],
                ips: vec!["192.168.1.0/24".to_owned()],
            },
            RuleEdit {
                action: "block".to_owned(),
                domains: Vec::new(),
                ips: vec!["10.0.0.0/8".to_owned()],
            },
        ];
        let out = set_rules(text, &rules).unwrap();
        assert!(out.contains("# первое правило"));
        assert!(out.contains("domains = [\"example.com\"]"));
        assert!(out.contains("# второе правило"));
        assert!(out.contains("domains = [\"*.example.org\"]"));
        assert!(out.contains("ips = [\"192.168.1.0/24\"]"));
        assert!(out.contains("action = \"proxy\""));
        let parsed: toml_edit::DocumentMut = out.parse().unwrap();
        let tables = parsed["routing"]["rule"].as_array_of_tables().unwrap();
        assert_eq!(tables.len(), 3);
        assert_eq!(tables.get(0).unwrap()["action"].as_str(), Some("direct"));
        assert_eq!(tables.get(2).unwrap()["ips"].as_array().unwrap().len(), 1);
    }
}
