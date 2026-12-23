use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use serde_json::{Map, Value};

use crate::Node;

const SERVICE_PROTOCOLS: [&str; 4] = ["freedom", "blackhole", "dns", "loopback"];

/// Поля outbound'а, которые подписка вправе задавать. Всё остальное, включая
/// `sendThrough`, отбрасывается: адрес источника, интерфейс и произвольные
/// `setsockopt` обходят маршрутизацию демона и kill switch.
const OUTBOUND_FIELDS: [&str; 6] = [
    "tag",
    "protocol",
    "settings",
    "streamSettings",
    "proxySettings",
    "mux",
];

/// Поля `sockopt`, которые подписка вправе задавать: только настройки сокета без
/// доступа к привилегиям. `mark` и `domainStrategy` ставит демон, а `tproxy`,
/// `interface`, `customSockopt`, `acceptProxyProtocol` и `penetrate` запрещены.
const SOCKOPT_FIELDS: [&str; 12] = [
    "dialerProxy",
    "tcpFastOpen",
    "tcpCongestion",
    "tcpKeepAliveIdle",
    "tcpKeepAliveInterval",
    "tcpUserTimeout",
    "tcpMptcp",
    "tcpMaxSeg",
    "tcpWindowClamp",
    "windowClamp",
    "v6only",
    "V6Only",
];

/// Убирает из outbound'а подписки поля, которые задаёт только демон или которые
/// меняют маршрутизацию в обход него. Возвращает имена удалённых полей: вызывающий
/// может показать их в предупреждении, не раскрывая содержимое подписки.
pub fn sanitize_outbound(outbound: &mut Value) -> Vec<String> {
    let Some(source) = outbound.as_object() else {
        return Vec::new();
    };
    let (clean, removed) = sanitize_map(source);
    *outbound = Value::Object(clean);
    removed
}

fn sanitize_map(source: &Map<String, Value>) -> (Map<String, Value>, Vec<String>) {
    let mut clean = Map::new();
    let mut removed = Vec::new();
    let mut chosen: HashMap<&'static str, &String> = HashMap::new();
    for key in source.keys() {
        let Some(canonical) = canonical_field(key, &OUTBOUND_FIELDS) else {
            removed.push(key.clone());
            continue;
        };
        match chosen.get(canonical).copied() {
            None => {
                chosen.insert(canonical, key);
            }
            Some(existing) if existing != canonical && key == canonical => {
                removed.push(existing.clone());
                chosen.insert(canonical, key);
            }
            Some(_) => removed.push(key.clone()),
        }
    }
    for (canonical, key) in chosen {
        if let Some(value) = source.get(key) {
            clean.insert(canonical.to_owned(), value.clone());
        }
    }
    strip_sockopt(&mut clean, &mut removed);
    normalize_legacy_settings(&mut clean);
    removed.sort();
    removed.dedup();
    (clean, removed)
}

/// Xray 26.12.22 убрал вложенные формы настроек прокси-outbound'ов: вместо
/// `settings.vnext` (VLESS, `VMess`) и `settings.servers` (Trojan, Shadowsocks)
/// адрес, порт и учётные данные лежат прямо в `settings`. Подписки xray-json
/// могут присылать старый вид; разворачиваем его, чтобы конфиг запускался.
fn normalize_legacy_settings(outbound: &mut Map<String, Value>) {
    let protocol = outbound
        .get("protocol")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);
    let Some(protocol) = protocol else {
        return;
    };
    let Some(Value::Object(settings)) = outbound.get_mut("settings") else {
        return;
    };
    match protocol.as_str() {
        "vless" | "vmess" => flatten_vnext(settings),
        "trojan" | "shadowsocks" | "http" | "socks" => flatten_servers(settings),
        _ => {}
    }
}

fn single_object(value: &Value) -> Option<&Map<String, Value>> {
    let items = value.as_array()?;
    if items.len() != 1 {
        return None;
    }
    items[0].as_object()
}

fn has_flat_address(settings: &Map<String, Value>) -> bool {
    settings
        .get("address")
        .is_some_and(|value| !value.is_null())
}

fn flatten_vnext(settings: &mut Map<String, Value>) {
    let Some(value) = settings.remove("vnext") else {
        return;
    };
    if value.is_null() {
        return;
    }
    // Старый xray при заданном плоском address игнорировал vnext; новая форма и
    // есть плоская, поэтому вложенную часть просто убираем.
    if has_flat_address(settings) {
        return;
    }
    let Some(entry) = single_object(&value) else {
        settings.insert("vnext".to_owned(), value);
        return;
    };
    let Some(user) = entry.get("users").and_then(single_object) else {
        settings.insert("vnext".to_owned(), value);
        return;
    };
    for (key, value) in entry {
        if key != "users" {
            settings.insert(key.clone(), value.clone());
        }
    }
    for (key, value) in user {
        settings.insert(key.clone(), value.clone());
    }
}

fn flatten_servers(settings: &mut Map<String, Value>) {
    let Some(value) = settings.remove("servers") else {
        return;
    };
    if value.is_null() {
        return;
    }
    if has_flat_address(settings) {
        return;
    }
    let Some(entry) = single_object(&value) else {
        settings.insert("servers".to_owned(), value);
        return;
    };
    let mut user = None;
    if let Some(users) = entry.get("users") {
        let Some(found) = single_object(users) else {
            settings.insert("servers".to_owned(), value);
            return;
        };
        user = Some(found);
    }
    for (key, value) in entry {
        if key != "users" {
            settings.insert(key.clone(), value.clone());
        }
    }
    if let Some(user) = user {
        for (key, value) in user {
            settings.insert(key.clone(), value.clone());
        }
    }
}

/// Go-декодер JSON в xray сравнивает имена полей без учёта ASCII-регистра, поэтому
/// allowlist должен срабатывать на любой регистр, а итоговый ключ приводится к
/// каноническому имени из списка.
fn canonical_field(key: &str, allowed: &[&'static str]) -> Option<&'static str> {
    allowed
        .iter()
        .copied()
        .find(|field| *field == key)
        .or_else(|| {
            allowed
                .iter()
                .copied()
                .find(|field| field.eq_ignore_ascii_case(key))
        })
}

/// Рекурсивно чистит `sockopt` в любом месте outbound'а: XHTTP `extra` умеет нести
/// `downloadSettings` со своими настройками сокета.
fn strip_sockopt(map: &mut Map<String, Value>, removed: &mut Vec<String>) {
    for forbidden in ["acceptProxyProtocol", "allowInsecure"] {
        let keys: Vec<String> = map
            .keys()
            .filter(|key| key.eq_ignore_ascii_case(forbidden))
            .cloned()
            .collect();
        for key in keys {
            map.remove(&key);
            removed.push(if forbidden == "allowInsecure" {
                "allowInsecure".to_owned()
            } else {
                key
            });
        }
    }

    let variants: Vec<String> = map
        .keys()
        .filter(|key| key.eq_ignore_ascii_case("sockopt"))
        .cloned()
        .collect();
    if !variants.is_empty() {
        let exact = variants.iter().find(|key| key.as_str() == "sockopt");
        let chosen = exact.or_else(|| variants.first()).cloned();
        for key in &variants {
            if Some(key) != chosen.as_ref() {
                map.remove(key);
                removed.push(key.clone());
            }
        }
        if let Some(chosen) = chosen {
            match map.remove(&chosen) {
                Some(Value::Object(sockopt)) => {
                    let (clean, dropped) = sanitize_sockopt(&sockopt);
                    removed.extend(dropped.into_iter().map(|key| format!("sockopt.{key}")));
                    map.insert("sockopt".to_owned(), Value::Object(clean));
                }
                Some(_) => removed.push("sockopt".to_owned()),
                None => {}
            }
        }
    }

    for value in map.values_mut() {
        strip_value(value, removed);
    }
}

fn sanitize_sockopt(source: &Map<String, Value>) -> (Map<String, Value>, Vec<String>) {
    let mut clean = Map::new();
    let mut removed = Vec::new();
    let mut chosen: HashMap<&'static str, &String> = HashMap::new();
    for key in source.keys() {
        let Some(canonical) = canonical_field(key, &SOCKOPT_FIELDS) else {
            removed.push(key.clone());
            continue;
        };
        match chosen.get(canonical).copied() {
            None => {
                chosen.insert(canonical, key);
            }
            Some(existing) if existing != canonical && key == canonical => {
                removed.push(existing.clone());
                chosen.insert(canonical, key);
            }
            Some(_) => removed.push(key.clone()),
        }
    }
    for (canonical, key) in chosen {
        if let Some(value) = source.get(key) {
            clean.insert(canonical.to_owned(), value.clone());
        }
    }
    (clean, removed)
}

fn strip_value(value: &mut Value, removed: &mut Vec<String>) {
    match value {
        Value::Object(inner) => strip_sockopt(inner, removed),
        Value::Array(items) => {
            for item in items {
                strip_value(item, removed);
            }
        }
        _ => {}
    }
}

pub(crate) struct CompiledNode {
    pub(crate) main_tag: String,
    pub(crate) outbounds: Vec<Value>,
    pub(crate) hosts: Vec<String>,
}

/// Переименовывает теги узла, правит ссылки цепочки и добавляет `sockopt`.
///
/// Служебный outbound (`freedom`, `blackhole`, `dns`, `loopback`) остаётся в узле,
/// только если на него ссылается цепочка (так провайдеры делают фрагментацию), иначе
/// выбрасывается.
///
/// `None` — узел непригоден: первый outbound служебный или не объект либо ссылка
/// цепочки указывает на отсутствующий тег. Половина цепочки хуже её отсутствия:
/// трафик пошёл бы в обход промежуточного сервера.
pub(crate) fn compile_node(number: usize, node: &Node, mark: Option<u32>) -> Option<CompiledNode> {
    let prefix = format!("node-{number:03}");
    let main_tag = format!("{prefix}-main");

    let first = node.outbounds.first()?.as_object()?;
    if protocol(first).is_none() || is_service(first) {
        return None;
    }
    let objects: Vec<&Map<String, Value>> =
        node.outbounds.iter().filter_map(Value::as_object).collect();
    let referenced = referenced_tags(&objects);
    let wanted = |outbound: &Map<String, Value>| {
        protocol(outbound).is_some()
            && (!is_service(outbound)
                || outbound
                    .get("tag")
                    .and_then(Value::as_str)
                    .is_some_and(|tag| referenced.contains(tag)))
    };

    let mut renames: HashMap<&str, String> = HashMap::new();
    let mut kept: Vec<(String, &Map<String, Value>)> = Vec::new();
    for (index, value) in node.outbounds.iter().enumerate() {
        let Some(outbound) = value.as_object().filter(|o| wanted(o)) else {
            continue;
        };
        let old_tag = outbound.get("tag").and_then(Value::as_str);
        let new_tag = if index == 0 {
            main_tag.clone()
        } else {
            match old_tag {
                Some(tag) if !tag.is_empty() && !renames.contains_key(tag) => {
                    format!("{prefix}-x-{tag}")
                }
                _ => continue,
            }
        };
        if let Some(tag) = old_tag {
            renames.insert(tag, new_tag.clone());
        }
        kept.push((new_tag, outbound));
    }

    let mut outbounds = Vec::with_capacity(kept.len());
    let mut hosts = Vec::new();
    for (tag, outbound) in kept {
        collect_hosts(outbound, &mut hosts);
        outbounds.push(rewrite(outbound, tag, &renames, mark)?);
    }
    Some(CompiledNode {
        main_tag,
        outbounds,
        hosts,
    })
}

fn protocol(outbound: &Map<String, Value>) -> Option<&str> {
    outbound.get("protocol").and_then(Value::as_str)
}

fn is_service(outbound: &Map<String, Value>) -> bool {
    protocol(outbound).is_some_and(|name| SERVICE_PROTOCOLS.contains(&name))
}

/// Тег, на который outbound ссылается как на предыдущий шаг цепочки.
fn chain_ref(outbound: &Map<String, Value>) -> Option<&str> {
    outbound
        .get("streamSettings")
        .and_then(|stream| stream.get("sockopt"))
        .and_then(|sockopt| sockopt.get("dialerProxy"))
        .or_else(|| outbound.get("proxySettings").and_then(|p| p.get("tag")))
        .and_then(Value::as_str)
}

/// Теги, достижимые по цепочке от неслужебных outbound'ов (и от служебных,
/// которые сами оказались в цепочке).
fn referenced_tags<'a>(outbounds: &[&'a Map<String, Value>]) -> HashSet<&'a str> {
    let mut referenced: HashSet<&str> = HashSet::new();
    loop {
        let before = referenced.len();
        for &outbound in outbounds {
            let in_chain = outbound
                .get("tag")
                .and_then(Value::as_str)
                .is_some_and(|tag| referenced.contains(tag));
            if !is_service(outbound) || in_chain {
                referenced.extend(chain_ref(outbound));
            }
        }
        if referenced.len() == before {
            return referenced;
        }
    }
}

fn rewrite(
    source: &Map<String, Value>,
    tag: String,
    renames: &HashMap<&str, String>,
    mark: Option<u32>,
) -> Option<Value> {
    let mut outbound = sanitize_map(source).0;
    // `proxySettings` удалён из xray: конфиг с ним не собирается, поэтому старую
    // ссылку переносим в `dialerProxy`.
    let legacy = outbound.remove("proxySettings");
    outbound.insert("tag".to_owned(), Value::String(tag));

    with_object(&mut outbound, "streamSettings", |stream| {
        with_object(stream, "sockopt", |sockopt| {
            if let Some(hop) = legacy.as_ref().and_then(|l| l.get("tag")) {
                sockopt.entry("dialerProxy").or_insert_with(|| hop.clone());
            }
            let dialer = match sockopt.get("dialerProxy") {
                None => None,
                Some(Value::String(old)) => Some(old.clone()),
                Some(_) => return None,
            };
            if let Some(old) = dialer.filter(|old| !old.is_empty()) {
                let new = renames.get(old.as_str())?.clone();
                sockopt.insert("dialerProxy".to_owned(), Value::String(new));
            }
            // Без этого xray резолвит адреса серверов системным резолвером,
            // а при перехвате DNS тот отвечает fake-IP.
            sockopt.insert(
                "domainStrategy".to_owned(),
                Value::String("UseIPv4".to_owned()),
            );
            if let Some(mark) = mark {
                sockopt.insert("mark".to_owned(), Value::from(mark));
            }
            Some(())
        })
    })?;
    Some(Value::Object(outbound))
}

/// Выполняет `f` над объектом `map[key]`; отсутствующее или не объект значение
/// заменяется пустым объектом (данные подписки недоверенные).
pub(crate) fn with_object<R>(
    map: &mut Map<String, Value>,
    key: &str,
    f: impl FnOnce(&mut Map<String, Value>) -> R,
) -> R {
    let slot = map.entry(key).or_insert(Value::Null);
    if let Value::Object(inner) = slot {
        return f(inner);
    }
    let mut inner = Map::new();
    let result = f(&mut inner);
    *slot = Value::Object(inner);
    result
}

fn collect_hosts(outbound: &Map<String, Value>, hosts: &mut Vec<String>) {
    let Some(settings) = outbound.get("settings").and_then(Value::as_object) else {
        return;
    };
    hosts.extend(
        settings
            .get("address")
            .and_then(Value::as_str)
            .and_then(domain_host),
    );
    for key in ["vnext", "servers"] {
        let Some(items) = settings.get(key).and_then(Value::as_array) else {
            continue;
        };
        hosts.extend(
            items
                .iter()
                .filter_map(|item| item.get("address")?.as_str())
                .filter_map(domain_host),
        );
    }
}

/// Доменное имя в нижнем регистре; IP-адреса и всё, что на имя не похоже, отбрасывается.
fn domain_host(address: &str) -> Option<String> {
    let host = address.trim().to_ascii_lowercase();
    let valid = !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    (valid && host.parse::<IpAddr>().is_err()).then_some(host)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn node(outbounds: Vec<Value>) -> Node {
        Node {
            name: "тест".to_owned(),
            outbounds,
        }
    }

    fn tags(compiled: &CompiledNode) -> Vec<&str> {
        compiled
            .outbounds
            .iter()
            .filter_map(|o| o["tag"].as_str())
            .collect()
    }

    #[test]
    fn renames_tags_and_dialer_proxy() {
        let node = node(vec![
            json!({"tag": "proxy", "protocol": "vless",
                   "streamSettings": {"sockopt": {"dialerProxy": "hop"}}}),
            json!({"tag": "hop", "protocol": "vless"}),
            json!({"tag": "direct", "protocol": "freedom"}),
            json!({"tag": "block", "protocol": "blackhole"}),
            json!({"tag": "dns-out", "protocol": "dns"}),
            json!({"tag": "lo", "protocol": "loopback"}),
        ]);
        let compiled = compile_node(7, &node, None).unwrap();

        assert_eq!(compiled.main_tag, "node-007-main");
        assert_eq!(tags(&compiled), ["node-007-main", "node-007-x-hop"]);
        assert_eq!(
            compiled.outbounds[0]["streamSettings"]["sockopt"]["dialerProxy"],
            "node-007-x-hop"
        );
    }

    #[test]
    fn legacy_proxy_settings_become_dialer_proxy() {
        let node = node(vec![
            json!({"tag": "proxy", "protocol": "trojan", "proxySettings": {"tag": "relay"}}),
            json!({"tag": "relay", "protocol": "vless"}),
        ]);
        let compiled = compile_node(1, &node, None).unwrap();

        let main = &compiled.outbounds[0];
        assert!(main.get("proxySettings").is_none());
        assert_eq!(
            main["streamSettings"]["sockopt"]["dialerProxy"],
            "node-001-x-relay"
        );
    }

    #[test]
    fn dialer_proxy_wins_over_legacy_proxy_settings() {
        let node = node(vec![
            json!({"tag": "proxy", "protocol": "vless",
                   "proxySettings": {"tag": "b"},
                   "streamSettings": {"sockopt": {"dialerProxy": "a"}}}),
            json!({"tag": "a", "protocol": "vless"}),
            json!({"tag": "b", "protocol": "vless"}),
        ]);
        let compiled = compile_node(1, &node, None).unwrap();

        assert_eq!(
            compiled.outbounds[0]["streamSettings"]["sockopt"]["dialerProxy"],
            "node-001-x-a"
        );
    }

    #[test]
    fn dangling_chain_reference_drops_the_node() {
        let node = node(vec![json!({"tag": "proxy", "protocol": "vless",
                   "streamSettings": {"sockopt": {"dialerProxy": "gone"}}})]);
        assert!(compile_node(1, &node, None).is_none());
    }

    #[test]
    fn non_string_dialer_proxy_drops_the_node() {
        let node = node(vec![json!({"tag": "proxy", "protocol": "vless",
                   "streamSettings": {"sockopt": {"dialerProxy": 5}}})]);
        assert!(compile_node(1, &node, None).is_none());
    }

    #[test]
    fn service_or_invalid_first_outbound_drops_the_node() {
        for first in [
            json!({"tag": "direct", "protocol": "freedom"}),
            json!({"tag": "x"}),
            json!("garbage"),
        ] {
            let node = node(vec![first, json!({"tag": "b", "protocol": "vless"})]);
            assert!(compile_node(1, &node, None).is_none());
        }
        assert!(compile_node(1, &node(Vec::new()), None).is_none());
    }

    #[test]
    fn duplicate_and_untagged_chain_outbounds_are_skipped() {
        let node = node(vec![
            json!({"tag": "proxy", "protocol": "vless"}),
            json!({"tag": "proxy", "protocol": "vless"}),
            json!({"protocol": "vless"}),
            json!({"tag": "", "protocol": "vless"}),
            json!(42),
            json!({"tag": "ok", "protocol": "vless"}),
        ]);
        let compiled = compile_node(3, &node, None).unwrap();

        assert_eq!(tags(&compiled), ["node-003-main", "node-003-x-ok"]);
    }

    #[test]
    fn sockopt_gets_domain_strategy_and_optional_mark() {
        let node = node(vec![json!({
            "tag": "proxy",
            "protocol": "vless",
            "streamSettings": {"network": "tcp", "sockopt": {"tcpFastOpen": true, "domainStrategy": "AsIs"}}
        })]);

        let plain = compile_node(1, &node, None).unwrap();
        let sockopt = &plain.outbounds[0]["streamSettings"]["sockopt"];
        assert_eq!(sockopt["domainStrategy"], "UseIPv4");
        assert_eq!(sockopt["tcpFastOpen"], true);
        assert!(sockopt.get("mark").is_none());
        assert_eq!(plain.outbounds[0]["streamSettings"]["network"], "tcp");

        let marked = compile_node(1, &node, Some(255)).unwrap();
        assert_eq!(
            marked.outbounds[0]["streamSettings"]["sockopt"]["mark"],
            255
        );
    }

    #[test]
    fn privileged_outbound_fields_are_removed_and_safe_ones_stay() {
        let node = node(vec![
            json!({
                "tag": "proxy",
                "protocol": "vless",
                "sendThrough": "192.0.2.10",
                "streamSettings": {
                    "network": "tcp",
                    "acceptProxyProtocol": true,
                    "sockopt": {
                        "tproxy": "tproxy",
                        "interface": "eth0",
                        "customSockopt": [{"system": "linux", "level": "6", "opt": "1", "value": "1"}],
                        "acceptProxyProtocol": true,
                        "mark": 1234,
                        "domainStrategy": "AsIs",
                        "dialerProxy": "fragment",
                        "tcpFastOpen": true,
                        "tcpCongestion": "cubic",
                        "tcpKeepAliveIdle": 60,
                        "tcpKeepAliveInterval": 10,
                        "tcpUserTimeout": 5000,
                        "tcpMptcp": true,
                        "tcpMaxSeg": 1440,
                        "tcpWindowClamp": 600,
                        "v6only": true
                    },
                    "xhttpSettings": {"extra": {"downloadSettings": {
                        "sockopt": {"tproxy": "tproxy", "tcpFastOpen": true}
                    }}}
                }
            }),
            json!({"tag": "fragment", "protocol": "freedom"}),
        ]);
        let compiled = compile_node(1, &node, None).unwrap();
        let main = &compiled.outbounds[0];

        assert!(main.get("sendThrough").is_none());
        let stream = &main["streamSettings"];
        assert!(stream.get("acceptProxyProtocol").is_none());
        let sockopt = &stream["sockopt"];
        for key in [
            "tproxy",
            "interface",
            "customSockopt",
            "acceptProxyProtocol",
            "mark",
        ] {
            assert!(sockopt.get(key).is_none(), "{key}");
        }
        assert_eq!(sockopt["domainStrategy"], "UseIPv4");
        assert_eq!(sockopt["dialerProxy"], "node-001-x-fragment");
        assert_eq!(sockopt["tcpFastOpen"], true);
        assert_eq!(sockopt["tcpCongestion"], "cubic");
        assert_eq!(sockopt["tcpKeepAliveIdle"], 60);
        assert_eq!(sockopt["tcpKeepAliveInterval"], 10);
        assert_eq!(sockopt["tcpUserTimeout"], 5000);
        assert_eq!(sockopt["tcpMptcp"], true);
        assert_eq!(sockopt["tcpMaxSeg"], 1440);
        assert_eq!(sockopt["tcpWindowClamp"], 600);
        assert_eq!(sockopt["v6only"], true);

        let download = &stream["xhttpSettings"]["extra"]["downloadSettings"]["sockopt"];
        assert!(download.get("tproxy").is_none());
        assert_eq!(download["tcpFastOpen"], true);

        let marked = compile_node(1, &node, Some(255)).unwrap();
        assert_eq!(
            marked.outbounds[0]["streamSettings"]["sockopt"]["mark"],
            255
        );
    }

    #[test]
    fn case_variants_of_privileged_fields_are_removed() {
        let node = node(vec![json!({
            "tag": "proxy",
            "protocol": "vless",
            "StreamSettings": {
                "network": "xhttp",
                "AcceptProxyProtocol": true,
                "SockOpt": {
                    "TPROXY": "tproxy",
                    "Interface": "eth0",
                    "CustomSockopt": [],
                    "AcceptProxyProtocol": true,
                    "MARK": 1234,
                    "DomainStrategy": "AsIs",
                    "TcpFastOpen": true,
                    "TCPCONGESTION": "cubic"
                },
                "xhttpSettings": {"extra": {"downloadSettings": {
                    "SockOpt": {"tproxy": "tproxy", "interface": "eth0", "TCPFASTOPEN": true}
                }}}
            }
        })]);
        let compiled = compile_node(1, &node, None).unwrap();
        let main = &compiled.outbounds[0];
        assert!(main.get("StreamSettings").is_none());
        let stream = &main["streamSettings"];
        assert!(stream.get("AcceptProxyProtocol").is_none());
        assert!(stream.get("SockOpt").is_none());
        let sockopt = &stream["sockopt"];
        assert!(sockopt.get("TPROXY").is_none());
        assert!(sockopt.get("Interface").is_none());
        assert!(sockopt.get("CustomSockopt").is_none());
        assert!(sockopt.get("AcceptProxyProtocol").is_none());
        assert!(sockopt.get("MARK").is_none());
        assert_eq!(sockopt["domainStrategy"], "UseIPv4");
        assert_eq!(sockopt["tcpFastOpen"], true);
        assert_eq!(sockopt["tcpCongestion"], "cubic");

        let extra = &stream["xhttpSettings"]["extra"];
        let download = &extra["downloadSettings"]["sockopt"];
        assert!(download.get("tproxy").is_none());
        assert!(download.get("interface").is_none());
        assert_eq!(download["tcpFastOpen"], true);
        let text = serde_json::to_string(&compiled.outbounds).unwrap();
        for needle in [
            "SockOpt",
            "SOCKOPT",
            "AcceptProxyProtocol",
            "TPROXY",
            "CustomSockopt",
        ] {
            assert!(!text.contains(needle), "{needle} остался в {text}");
        }
    }

    #[test]
    fn duplicate_case_variants_cannot_smuggle_sockopt() {
        let node = node(vec![json!({
            "tag": "proxy",
            "protocol": "vless",
            "streamSettings": {
                "sockopt": {"mark": 1},
                "SOCKOPT": {"tproxy": "tproxy", "tcpFastOpen": true}
            }
        })]);
        let compiled = compile_node(1, &node, None).unwrap();
        let sockopt = &compiled.outbounds[0]["streamSettings"]["sockopt"];
        assert!(sockopt.get("tproxy").is_none());
        assert!(sockopt.get("mark").is_none());
        assert!(sockopt.get("tcpFastOpen").is_none());
    }

    #[test]
    fn garbage_stream_settings_are_replaced() {
        let node = node(vec![
            json!({"tag": "a", "protocol": "vless", "streamSettings": "x"}),
        ]);
        let compiled = compile_node(1, &node, None).unwrap();

        assert_eq!(
            compiled.outbounds[0]["streamSettings"]["sockopt"]["domainStrategy"],
            "UseIPv4"
        );
    }

    #[test]
    fn referenced_freedom_is_part_of_the_chain_and_unused_one_is_dropped() {
        let node = node(vec![
            json!({"tag": "proxy", "protocol": "vless",
                   "streamSettings": {"sockopt": {"dialerProxy": "fragment"}}}),
            json!({"tag": "fragment", "protocol": "freedom",
                   "settings": {"fragment": {"packets": "tlshello", "length": "100-200"}}}),
            json!({"tag": "direct", "protocol": "freedom"}),
        ]);
        let compiled = compile_node(2, &node, Some(255)).unwrap();

        assert_eq!(tags(&compiled), ["node-002-main", "node-002-x-fragment"]);
        assert_eq!(
            compiled.outbounds[0]["streamSettings"]["sockopt"]["dialerProxy"],
            "node-002-x-fragment"
        );
        let fragment = &compiled.outbounds[1];
        assert_eq!(fragment["protocol"], "freedom");
        assert_eq!(fragment["settings"]["fragment"]["packets"], "tlshello");
        assert_eq!(fragment["streamSettings"]["sockopt"]["mark"], 255);
        assert_eq!(
            fragment["streamSettings"]["sockopt"]["domainStrategy"],
            "UseIPv4"
        );
    }

    #[test]
    fn service_outbound_referenced_through_a_chain_hop_is_kept() {
        let node = node(vec![
            json!({"tag": "proxy", "protocol": "vless",
                   "streamSettings": {"sockopt": {"dialerProxy": "hop"}}}),
            json!({"tag": "hop", "protocol": "vless",
                   "proxySettings": {"tag": "noise"}}),
            json!({"tag": "noise", "protocol": "freedom"}),
            json!({"tag": "unused", "protocol": "blackhole"}),
        ]);
        let compiled = compile_node(1, &node, None).unwrap();

        assert_eq!(
            tags(&compiled),
            ["node-001-main", "node-001-x-hop", "node-001-x-noise"]
        );
    }

    #[test]
    fn service_outbound_referenced_only_by_an_unused_one_is_dropped() {
        let node = node(vec![
            json!({"tag": "proxy", "protocol": "vless"}),
            json!({"tag": "a", "protocol": "freedom",
                   "streamSettings": {"sockopt": {"dialerProxy": "b"}}}),
            json!({"tag": "b", "protocol": "freedom"}),
        ]);
        let compiled = compile_node(1, &node, None).unwrap();

        assert_eq!(tags(&compiled), ["node-001-main"]);
    }

    #[test]
    fn legacy_nested_outbounds_become_flat() {
        let cases = [
            (
                json!({"tag": "vless", "protocol": "vless", "settings": {"vnext": [{
                    "address": "a.example.com",
                    "port": 443,
                    "users": [{"id": "u", "encryption": "none", "flow": "xtls-rprx-vision", "level": 1, "email": "e"}]
                }]}}),
                json!({"address": "a.example.com", "port": 443, "id": "u",
                       "encryption": "none", "flow": "xtls-rprx-vision", "level": 1, "email": "e"}),
            ),
            (
                json!({"tag": "vmess", "protocol": "vmess", "settings": {"vnext": [{
                    "address": "v.example.com",
                    "port": 8443,
                    "users": [{"id": "u", "security": "auto", "level": 2}]
                }]}}),
                json!({"address": "v.example.com", "port": 8443, "id": "u", "security": "auto", "level": 2}),
            ),
            (
                json!({"tag": "trojan", "protocol": "trojan", "settings": {"servers": [{
                    "address": "t.example.com", "port": 443, "password": "pw", "level": 1
                }]}}),
                json!({"address": "t.example.com", "port": 443, "password": "pw", "level": 1}),
            ),
            (
                json!({"tag": "ss", "protocol": "shadowsocks", "settings": {"servers": [{
                    "address": "s.example.com", "port": 8388, "method": "aes-128-gcm", "password": "pw"
                }]}}),
                json!({"address": "s.example.com", "port": 8388, "method": "aes-128-gcm", "password": "pw"}),
            ),
            (
                json!({"tag": "http", "protocol": "http", "settings": {"servers": [{
                    "address": "p.example.com", "port": 3128,
                    "users": [{"user": "u", "pass": "p", "level": 1}]
                }]}}),
                json!({"address": "p.example.com", "port": 3128, "user": "u", "pass": "p", "level": 1}),
            ),
            (
                json!({"tag": "socks", "protocol": "socks", "settings": {"servers": [{
                    "address": "socks.example.com", "port": 1080,
                    "users": [{"user": "u", "pass": "p"}]
                }]}}),
                json!({"address": "socks.example.com", "port": 1080, "user": "u", "pass": "p"}),
            ),
        ];
        for (mut input, expected) in cases {
            sanitize_outbound(&mut input);
            assert_eq!(input["settings"], expected, "{input}");
        }
    }

    #[test]
    fn malformed_legacy_lists_are_left_for_xray_to_reject() {
        let mut many = json!({"protocol": "vless", "settings": {"vnext": [
            {"address": "a.example.com", "port": 443, "users": [{"id": "u"}]},
            {"address": "b.example.com", "port": 443, "users": [{"id": "u"}]}
        ]}});
        sanitize_outbound(&mut many);
        assert_eq!(many["settings"]["vnext"].as_array().unwrap().len(), 2);
        let mut flat = json!({"protocol": "vless",
            "settings": {"address": "flat.example.com", "port": 443, "id": "u", "encryption": "none",
                         "vnext": [{"address": "old.example.com"}]}});
        sanitize_outbound(&mut flat);
        assert_eq!(flat["settings"]["address"], "flat.example.com");
        assert!(flat["settings"].get("vnext").is_none());
    }

    #[test]
    fn allow_insecure_is_removed_from_nested_security() {
        let mut outbound = json!({
            "protocol": "vless",
            "settings": {"address": "a.example.com", "port": 443, "id": "u", "encryption": "none"},
            "streamSettings": {
                "security": "tls",
                "tlsSettings": {"AllowInsecure": true, "serverName": "a.example.com"},
                "xhttpSettings": {"extra": {"downloadSettings": {"tlsSettings": {"allowInsecure": true}}}}
            }
        });
        let removed = sanitize_outbound(&mut outbound);
        assert!(
            removed.iter().any(|field| field == "allowInsecure"),
            "{removed:?}"
        );
        assert!(
            outbound
                .pointer("/streamSettings/tlsSettings/AllowInsecure")
                .is_none()
        );
        assert!(
            outbound
                .pointer(
                    "/streamSettings/xhttpSettings/extra/downloadSettings/tlsSettings/allowInsecure"
                )
                .is_none()
        );
        assert_eq!(
            outbound["streamSettings"]["tlsSettings"]["serverName"],
            "a.example.com"
        );
    }

    #[test]
    fn collects_only_domain_hosts_from_all_settings_shapes() {
        let node = node(vec![
            json!({"tag": "a", "protocol": "vless", "settings": {"vnext": [
                {"address": "Vnext.Example.com"},
                {"address": "203.0.113.5"},
                {"address": ""},
                {"address": "2001:db8::1"},
                {"port": 1}
            ]}}),
            json!({"tag": "b", "protocol": "trojan", "settings": {"servers": [
                {"address": "servers.example.com"}
            ]}}),
            json!({"tag": "c", "protocol": "hysteria", "settings": {"address": "flat.example.com"}}),
            json!({"tag": "d", "protocol": "vless", "settings": {"address": "bad host\"", "vnext": 5}}),
        ]);
        let compiled = compile_node(1, &node, None).unwrap();

        assert_eq!(
            compiled.hosts,
            [
                "vnext.example.com",
                "servers.example.com",
                "flat.example.com"
            ]
        );
    }
}
