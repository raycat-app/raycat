//! Маскировка ссылок подписки: ссылка — это пароль пользователя.

const TAIL: usize = 4;

/// Оставляет схему, хост и последние 4 символа пути: `https://host/…abcd`.
pub fn redact(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return format!("…{}", tail(url));
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, target) = rest.split_at(end);
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let path = target.split(['?', '#']).next().unwrap_or("");
    format!("{scheme}://{host}/…{}", tail(path.trim_matches('/')))
}

/// Маскирует в тексте секретные части ссылок подписки: панели повторяют ссылку в
/// `profile-web-page-url`, `fallback-url` и объявлениях.
pub fn redact_in(text: &str, urls: &[&str]) -> String {
    let mut found: Vec<String> = urls.iter().copied().flat_map(secrets).collect();
    // Сначала длинные: короткий секрет может входить в длинный.
    found.sort_by(|left, right| {
        right
            .chars()
            .count()
            .cmp(&left.chars().count())
            .then_with(|| left.cmp(right))
    });
    found.retain(|secret| !secret.is_empty());
    found.dedup();
    // Один проход по исходному тексту: вставленная маска не должна заменяться повторно.
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        if let Some(secret) = found
            .iter()
            .find(|secret| rest.starts_with(secret.as_str()))
        {
            out.push_str(&mask_secret(secret));
            index += secret.len();
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            index += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Короткий секрет не оставляет даже четырёх символов: иначе он попал бы в маску целиком.
fn mask_secret(secret: &str) -> String {
    if secret.chars().count() <= TAIL {
        "…".to_owned()
    } else {
        format!("…{}", tail(secret))
    }
}

fn tail(text: &str) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(TAIL)).collect()
}

/// Части пути и запроса, похожие на токен: не короче 8 символов, с цифрой или
/// заглавными и строчными буквами сразу (не слова вроде `subscription`), а также
/// последний сегмент пути. Значения параметров `token`, `key`, `access`, `sub`
/// секретны независимо от вида; для них собираются и исходное, и percent-decoded
/// значение, чтобы панель не могла обойти маскировку другой формой записи.
fn secrets(url: &str) -> Vec<String> {
    let mut found = Vec::new();
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let target = rest.find(['/', '?']).map_or("", |index| &rest[index..]);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = path.split('#').next().unwrap_or(path);

    for part in target.split(['/', '?', '&', '=', '#']) {
        push_raw_and_decoded(&mut found, part);
    }
    for segment in path.split('/') {
        let decoded = percent_decode(segment);
        let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        let is_last_secret = segment == last && decoded.chars().count() >= 8;
        if is_last_secret || looks_like_token(&decoded) {
            if !segment.is_empty() {
                found.push(segment.to_owned());
            }
            if !decoded.is_empty() {
                found.push(decoded);
            }
        }
    }
    for pair in query.split('#').next().unwrap_or("").split('&') {
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(raw_key).to_ascii_lowercase();
        let decoded_value = percent_decode(raw_value);
        let sensitive = matches!(key.as_str(), "token" | "key" | "access" | "sub")
            || key.ends_with("_token")
            || key.ends_with("_key")
            || key.starts_with("access_");
        if (sensitive || looks_like_token(raw_value) || looks_like_token(&decoded_value))
            && !raw_value.is_empty()
        {
            found.push(raw_value.to_owned());
            if !decoded_value.is_empty() {
                found.push(decoded_value);
            }
        }
    }
    found
}

fn push_raw_and_decoded(found: &mut Vec<String>, part: &str) {
    if !looks_like_token(part) {
        return;
    }
    found.push(part.to_owned());
    let decoded = percent_decode(part);
    if !decoded.is_empty() {
        found.push(decoded);
    }
}

/// Декодирует `%XX` в байты и собирает строку; нужно для сравнения с тем, как токен
/// может быть записан в ответе панели.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn looks_like_token(part: &str) -> bool {
    let has_digit = part.chars().any(|c| c.is_ascii_digit());
    let has_upper = part.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = part.chars().any(|c| c.is_ascii_lowercase());
    part.chars().count() >= 8 && (has_digit || (has_upper && has_lower))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_the_link_itself() {
        assert_eq!(
            redact("https://sub.example.com/api/sub/AbCdEfGh1234?x=1"),
            "https://sub.example.com/…1234"
        );
        assert_eq!(
            redact("https://user:pass@sub.example.com:8443/token/abcd/#frag"),
            "https://sub.example.com:8443/…abcd"
        );
        assert_eq!(
            redact("https://sub.example.com"),
            "https://sub.example.com/…"
        );
        assert_eq!(
            redact("https://sub.example.com/"),
            "https://sub.example.com/…"
        );
        assert_eq!(
            redact("https://sub.example.com/ab"),
            "https://sub.example.com/…ab"
        );
        assert_eq!(redact("no scheme at all 1234"), "…1234");
        assert_eq!(redact(""), "…");
    }

    #[test]
    fn redacts_tokens_echoed_by_the_panel() {
        let urls = [
            "https://a.example.shop/cart/r2TReK2sLtYvCzk0",
            "https://moved.example.com/sub/4/00000000-0000-0000-0000-000000000000?key=Secret99",
        ];
        assert_eq!(
            redact_in("https://a.example.shop/cart/r2TReK2sLtYvCzk0", &urls),
            "https://a.example.shop/cart/…Czk0"
        );
        assert_eq!(
            redact_in(
                "https://mirror.example.net/sub/00000000-0000-0000-0000-000000000000?key=Secret99",
                &urls
            ),
            "https://mirror.example.net/sub/…0000?key=…et99"
        );
    }

    #[test]
    fn words_and_short_segments_stay_readable() {
        let urls = ["https://a.example.shop/cart/r2TReK2sLtYvCzk0"];
        let plain = "Продлить: https://example.com/subscription/cart/4";
        assert_eq!(redact_in(plain, &urls), plain);
        assert_eq!(redact_in("текст без ссылок", &urls), "текст без ссылок");
        assert_eq!(redact_in("текст", &[]), "текст");
    }

    #[test]
    fn last_path_segment_is_always_secret() {
        let urls = ["https://sub.example.com/abcdefghijkl"];
        assert_eq!(
            redact_in("см. https://sub.example.com/abcdefghijkl", &urls),
            "см. https://sub.example.com/…ijkl"
        );
    }

    #[test]
    fn lowercase_query_parameters_and_percent_encoded_secrets_are_redacted() {
        let urls = [
            "https://sub.example.com/api/sub/abcd?token=abcdefghijklmnop",
            "https://sub.example.com/api/sub/abcd?Token=SuperSecret1234&access=short",
        ];
        assert_eq!(redact_in("token: abcdefghijklmnop", &urls), "token: …mnop");
        assert_eq!(
            redact_in("Token=SuperSecret1234 access=short", &urls),
            "Token=…1234 access=…hort"
        );
        let encoded = "https://sub.example.com/api/sub/abcd?token=ab%63d%65fghijk";
        assert_eq!(
            redact_in("raw ab%63d%65fghijk dec abcdefghijk", &[encoded]),
            "raw …hijk dec …hijk"
        );
    }

    #[test]
    fn short_secrets_are_fully_masked_and_replacements_are_not_rescanned() {
        let urls = ["https://sub.example.com/sub/x?token=abc"];
        assert_eq!(redact_in("token=abc и abcdef", &urls), "token=… и …def");
        assert_eq!(redact_in("abcabc", &urls), "……");
        let nested = ["https://sub.example.com/sub/abcd?token=abcd"];
        assert_eq!(
            redact_in("abcd; https://sub.example.com/sub/abcd?token=abcd", &nested),
            "…; https://sub.example.com/sub/…?token=…"
        );
    }
}
