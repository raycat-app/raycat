#![cfg(feature = "schema")]
#![allow(clippy::unwrap_used)]

use serde_json::Value;

const EXAMPLE: &str = include_str!("../../../deploy/config.example.toml");
const OK_SUB: &str = "[[subscription]]\nurl = \"https://example.com/sub/abcd\"\napp = \"happ\"\nplatform = \"windows\"\n";

fn schema() -> Value {
    let schema = serde_json::to_value(raycat_config::settings_schema()).unwrap();
    validate_schema(&schema);
    schema
}

/// Проверяет саму схему на структурные ошибки: ссылки и ожидаемые ключи.
fn validate_schema(schema: &Value) {
    assert!(schema["$defs"].is_object(), "нет $defs");
    for name in ["RawSubscription", "RawRule", "RawExit", "RawDns", "RawXray"] {
        assert!(schema["$defs"][name].is_object(), "нет $defs/{name}");
    }
}

fn instance(text: &str) -> Value {
    let parsed: toml::Value = toml::from_str(text).unwrap();
    serde_json::to_value(parsed).unwrap()
}

fn accepts(schema: &Value, root: &Value, value: &Value) -> bool {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let name = reference.strip_prefix("#/$defs/").unwrap();
        return accepts(&root["$defs"][name], root, value);
    }
    if !type_matches(schema.get("type"), value) {
        return false;
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        return false;
    }
    if let Some(pattern) = schema.get("pattern").and_then(Value::as_str)
        && let Some(text) = value.as_str()
        && pattern == "^/"
        && !text.starts_with('/')
    {
        return false;
    }
    if let Some(object) = value.as_object() {
        if !has_required(schema, object) || !has_dependencies(schema, object) {
            return false;
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        for (key, child) in object {
            match properties.and_then(|map| map.get(key)) {
                Some(property) => {
                    if !accepts(property, root, child) {
                        return false;
                    }
                }
                None if schema.get("additionalProperties") == Some(&Value::Bool(false)) => {
                    return false;
                }
                None => {}
            }
        }
    }
    if let Some(array) = value.as_array() {
        let length = u64::try_from(array.len()).unwrap_or(u64::MAX);
        if schema
            .get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|min| length < min)
        {
            return false;
        }
        if schema
            .get("maxItems")
            .and_then(Value::as_u64)
            .is_some_and(|max| length > max)
        {
            return false;
        }
        if let Some(items) = schema.get("items")
            && !array.iter().all(|item| accepts(items, root, item))
        {
            return false;
        }
    }
    if let Some(one_of) = schema.get("oneOf").and_then(Value::as_array) {
        let matches = one_of
            .iter()
            .filter(|variant| accepts(variant, root, value))
            .count();
        if matches != 1 {
            return false;
        }
    }
    if let Some(any_of) = schema.get("anyOf").and_then(Value::as_array)
        && !any_of.iter().any(|variant| accepts(variant, root, value))
    {
        return false;
    }
    true
}

fn type_matches(kind: Option<&Value>, value: &Value) -> bool {
    let Some(kind) = kind else {
        return true;
    };
    let matches_one = |name: &str| match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => false,
    };
    match kind {
        Value::String(name) => matches_one(name),
        Value::Array(names) => names.iter().filter_map(Value::as_str).any(matches_one),
        _ => true,
    }
}

fn has_required(schema: &Value, object: &serde_json::Map<String, Value>) -> bool {
    schema
        .get("required")
        .and_then(Value::as_array)
        .is_none_or(|required| {
            required
                .iter()
                .all(|key| key.as_str().is_some_and(|key| object.contains_key(key)))
        })
}

fn has_dependencies(schema: &Value, object: &serde_json::Map<String, Value>) -> bool {
    let Some(dependencies) = schema.get("dependentRequired").and_then(Value::as_object) else {
        return true;
    };
    dependencies.iter().all(|(key, needed)| {
        !object.contains_key(key)
            || needed.as_array().is_none_or(|needed| {
                needed
                    .iter()
                    .all(|key| key.as_str().is_some_and(|key| object.contains_key(key)))
            })
    })
}

#[test]
fn schema_accepts_the_example_config() {
    let schema = schema();
    assert!(
        accepts(&schema, &schema, &instance(EXAMPLE)),
        "пример настроек не прошёл схему"
    );
}

#[test]
fn schema_accepts_either_matcher_and_either_link_source() {
    let schema = schema();
    for extra in [
        "[xray]\npath = \"/opt/xray/xray\"\n",
        "[[exit]]\nname = \"media\"\nlisten = \"127.0.0.1:7891\"\nsubscription = \"main\"\n",
        "[[exit]]\nname = \"work\"\nlisten = \"127.0.0.1:7892\"\nsources = [\"192.168.1.50/32\"]\nnode = \"main/NL-1\"\n",
        "[[routing.rule]]\nips = [\"203.0.113.0/24\"]\naction = \"proxy\"\n",
        "[[routing.rule]]\ndomains = []\nips = [\"203.0.113.0/24\"]\naction = \"direct\"\n",
        "[[routing.rule]]\ndomains = [\"example.ru\"]\nips = [\"203.0.113.0/24\"]\naction = \"block\"\n",
    ] {
        let text = format!("{OK_SUB}\n{extra}");
        assert!(
            accepts(&schema, &schema, &instance(&text)),
            "схема отклонила корректный пример:\n{text}"
        );
    }
    let file = "[[subscription]]\nurl_file = \"/run/secrets/raycat\"\napp = \"incy\"\nplatform = \"android\"\n";
    assert!(accepts(&schema, &schema, &instance(file)));
}

#[test]
fn schema_rejects_invalid_examples() {
    let schema = schema();
    let cases = [
        (
            "без подписки",
            "[mode]\ntype = \"proxy\"\n".to_owned(),
        ),
        ("пустой список подписок", "subscription = []\n".to_owned()),
        (
            "нет app",
            "[[subscription]]\nurl = \"https://example.com/sub/abcd\"\nplatform = \"windows\"\n"
                .to_owned(),
        ),
        (
            "нет platform",
            "[[subscription]]\nurl = \"https://example.com/sub/abcd\"\napp = \"happ\"\n"
                .to_owned(),
        ),
        (
            "нет url и url_file",
            "[[subscription]]\napp = \"happ\"\nplatform = \"windows\"\n".to_owned(),
        ),
        (
            "url и url_file вместе",
            "[[subscription]]\nurl = \"https://example.com/sub/abcd\"\nurl_file = \"/run/secrets/raycat\"\napp = \"happ\"\nplatform = \"windows\"\n"
                .to_owned(),
        ),
        (
            "правило без action",
            format!("{OK_SUB}[[routing.rule]]\ndomains = [\"example.ru\"]\n"),
        ),
        (
            "правило без domains и ips",
            format!("{OK_SUB}[[routing.rule]]\naction = \"direct\"\n"),
        ),
        (
            "правило с пустыми domains",
            format!("{OK_SUB}[[routing.rule]]\ndomains = []\naction = \"direct\"\n"),
        ),
        (
            "относительный xray.path",
            format!("{OK_SUB}[xray]\npath = \"bin/xray\"\n"),
        ),
        (
            "exit без цели",
            format!("{OK_SUB}[[exit]]\nname = \"a\"\nlisten = \"127.0.0.1:7891\"\n"),
        ),
        (
            "exit с двумя целями",
            format!("{OK_SUB}[[exit]]\nname = \"a\"\nlisten = \"127.0.0.1:7891\"\nsubscription = \"main\"\nnode = \"main/NL-1\"\n"),
        ),
        (
            "exit без listen",
            format!("{OK_SUB}[[exit]]\nname = \"a\"\nsubscription = \"main\"\n"),
        ),
        (
            "пустой dns.resolvers",
            format!("{OK_SUB}[dns]\nresolvers = []\n"),
        ),
    ];
    for (name, text) in cases {
        let value = instance(&text);
        assert!(
            !accepts(&schema, &schema, &value),
            "{name}: схема приняла невалидный пример:\n{text}"
        );
    }
}
