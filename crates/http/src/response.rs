//! Чтение ответа HTTP/1.1: строка статуса, заголовки, способ передачи тела
//! (`Content-Length`, chunked с трейлерами, до закрытия соединения) и распаковка.
//!
//! Сервер недоверенный: каждая строка, блок заголовков, чанк, трейлеры и распакованное
//! тело ограничены по размеру.

use std::io::{self, BufRead, BufReader, Read};
use std::net::IpAddr;

use anyhow::{Context, Result, anyhow, bail};

pub(crate) const MAX_HEAD_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 16 * 1024;
const MAX_TRAILERS: usize = 64;
const MAX_INTERIM_RESPONSES: usize = 8;
/// Больше четырёх слоёв сжатия подряд — уже не практика, а попытка занять CPU.
const MAX_ENCODINGS: usize = 4;
/// Суммарный объём вывода всех слоёв распаковки (с запасом на заголовки вложенных
/// архивов), чтобы цепочка кодировок не давала кратный `max_body` расход памяти.
const MAX_INFLATE_FACTOR: usize = 2;

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub reason: String,
    /// Заголовки в порядке получения, с исходным регистром.
    pub headers: Vec<(String, String)>,
    /// Тело с уже снятым `Content-Encoding`.
    pub body: Vec<u8>,
    /// Адрес ответившего сервера; только при прямом подключении, через прокси
    /// `None`.
    pub peer: Option<IpAddr>,
}

impl Response {
    /// Первый заголовок с таким именем (без учёта регистра).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Заменяет управляющие символы в тексте от сервера (escape-последовательности
/// терминала, поддельные строки лога), прежде чем он попадёт в сообщение или лог.
pub(crate) fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Читает строку (вместе с терминатором) не длиннее `limit` байт; на конце потока
/// возвращает пустую.
fn read_line(reader: &mut impl BufRead, limit: usize) -> Result<Vec<u8>> {
    let mut line = Vec::new();
    reader
        .by_ref()
        .take(limit as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if line.len() > limit {
        bail!("строка ответа длиннее {limit} байт");
    }
    Ok(line)
}

fn trim_line(line: &[u8]) -> String {
    String::from_utf8_lossy(line)
        .trim_end_matches(['\r', '\n'])
        .to_owned()
}

struct Head {
    status: u16,
    reason: String,
    headers: Vec<(String, String)>,
}

fn read_head(reader: &mut impl BufRead) -> Result<Head> {
    let mut head_bytes = 0usize;
    let mut next_line = |reader: &mut _| -> Result<String> {
        let line = read_line(reader, MAX_LINE_BYTES)?;
        if line.is_empty() {
            bail!("соединение закрыто до конца заголовков ответа");
        }
        head_bytes += line.len();
        if head_bytes > MAX_HEAD_BYTES {
            bail!("заголовки ответа длиннее {MAX_HEAD_BYTES} байт");
        }
        Ok(trim_line(&line))
    };

    let status_line = next_line(reader)?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    let status = parts.next().and_then(|s| s.parse::<u16>().ok());
    let (true, Some(status @ 100..=999)) = (version.starts_with("HTTP/1."), status) else {
        bail!("ответ не похож на HTTP/1.x");
    };
    let reason = sanitize(parts.next().unwrap_or_default());

    let mut headers = Vec::new();
    loop {
        let line = next_line(reader)?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    Ok(Head {
        status,
        reason,
        headers,
    })
}

pub(crate) fn read_response(
    stream: &mut impl Read,
    method: &str,
    max_body: usize,
) -> Result<Response> {
    let mut reader = BufReader::new(stream);
    let head = final_head(&mut reader)?;
    let header = |name: &str| {
        head.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };

    let body = if !has_body(method, head.status) {
        Vec::new()
    } else if header("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        read_chunked(&mut reader, max_body)?
    } else if let Some(len) = header("content-length") {
        let len: usize = len
            .parse()
            .map_err(|_| anyhow!("неверный Content-Length"))?;
        if len > max_body {
            bail!("тело ответа ({len} байт) больше лимита в {max_body} байт");
        }
        let mut body = vec![0; len];
        reader.read_exact(&mut body).context("чтение тела ответа")?;
        body
    } else {
        read_to_close(&mut reader, max_body)?
    };

    let body = match header("content-encoding") {
        Some(encoding) if !body.is_empty() => decode(body, encoding, max_body)?,
        _ => body,
    };
    Ok(Response {
        status: head.status,
        reason: head.reason,
        headers: head.headers,
        body,
        peer: None,
    })
}

fn read_chunked(reader: &mut impl BufRead, max_body: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line = read_line(reader, MAX_LINE_BYTES)?;
        if line.is_empty() {
            bail!("соединение закрыто посреди chunked-тела");
        }
        let line = trim_line(&line);
        let size = line.split(';').next().unwrap_or_default().trim();
        if size.is_empty() || size.len() > 16 || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("неверный размер чанка");
        }
        let size = u64::from_str_radix(size, 16)?;
        if size == 0 {
            // Секция трейлеров заканчивается пустой строкой (или концом потока у
            // неряшливых серверов).
            for _ in 0..=MAX_TRAILERS {
                let line = read_line(reader, MAX_LINE_BYTES)?;
                if line.is_empty() || trim_line(&line).is_empty() {
                    return Ok(body);
                }
            }
            bail!("больше {MAX_TRAILERS} полей трейлера");
        }
        let end = usize::try_from(size)
            .ok()
            .and_then(|size| body.len().checked_add(size))
            .filter(|&end| end <= max_body)
            .ok_or_else(|| anyhow!("тело ответа больше лимита в {max_body} байт"))?;
        let start = body.len();
        body.resize(end, 0);
        reader
            .read_exact(&mut body[start..])
            .context("чтение чанка")?;
        read_line(reader, MAX_LINE_BYTES)?;
    }
}

fn read_to_close(reader: &mut impl Read, max_body: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(body),
            Ok(n) => {
                if body.len() + n > max_body {
                    bail!("тело ответа больше лимита в {max_body} байт");
                }
                body.extend_from_slice(&buf[..n]);
            }
            // Многие серверы закрывают TLS без `close_notify`, тело при этом полное.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(body),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e).context("чтение тела ответа"),
        }
    }
}

/// Заголовки настоящего ответа: промежуточные 1xx, кроме 101, пропускаются (RFC 9110, п. 15.2).
fn final_head(reader: &mut impl BufRead) -> Result<Head> {
    let mut interim = 0;
    loop {
        let head = read_head(reader)?;
        if !((100..200).contains(&head.status) && head.status != 101) {
            return Ok(head);
        }
        interim += 1;
        if interim > MAX_INTERIM_RESPONSES {
            bail!("слишком много промежуточных ответов (1xx)");
        }
    }
}

/// Есть ли у ответа тело: у ответов на HEAD, 101, 204 и 304 его нет.
fn has_body(method: &str, status: u16) -> bool {
    !(method.eq_ignore_ascii_case("HEAD") || status == 101 || status == 204 || status == 304)
}

const COPY_BYTES: usize = 16 * 1024;

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Ответ без накопления тела: `sink` получает куски по мере чтения и возвращает `false`,
/// чтобы остановить загрузку. В `Response::body` тела нет.
pub(crate) fn stream_response(
    stream: &mut impl Read,
    method: &str,
    sink: &mut dyn FnMut(&[u8]) -> bool,
) -> Result<Response> {
    let mut reader = BufReader::new(stream);
    let head = final_head(&mut reader)?;
    if has_body(method, head.status) {
        let encoding = header_value(&head.headers, "content-encoding")
            .map(|value| value.trim().to_ascii_lowercase());
        if let Some(encoding) = encoding
            && !matches!(encoding.as_str(), "" | "identity")
        {
            bail!(
                "сервер прислал сжатое тело ({}): тест скорости читает только несжатое",
                sanitize(&encoding)
            );
        }
        let chunked = header_value(&head.headers, "transfer-encoding")
            .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
        if chunked {
            stream_chunked(&mut reader, sink)?;
        } else if let Some(len) = header_value(&head.headers, "content-length") {
            let len: u64 = len
                .parse()
                .map_err(|_| anyhow!("неверный Content-Length"))?;
            pump(&mut reader, len, sink)?;
        } else {
            pump_to_close(&mut reader, sink)?;
        }
    }
    Ok(Response {
        status: head.status,
        reason: head.reason,
        headers: head.headers,
        body: Vec::new(),
        peer: None,
    })
}

/// Передаёт `left` байт тела в `sink`; `false` — `sink` попросил остановиться.
fn pump(
    reader: &mut impl Read,
    mut left: u64,
    sink: &mut dyn FnMut(&[u8]) -> bool,
) -> Result<bool> {
    let mut buf = [0u8; COPY_BYTES];
    while left > 0 {
        let want = usize::try_from(left).map_or(COPY_BYTES, |n| n.min(COPY_BYTES));
        let read = reader
            .read(&mut buf[..want])
            .context("чтение тела ответа")?;
        if read == 0 {
            bail!("соединение закрыто посреди тела ответа");
        }
        left -= u64::try_from(read).unwrap_or_default();
        if !sink(&buf[..read]) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn stream_chunked(reader: &mut impl BufRead, sink: &mut dyn FnMut(&[u8]) -> bool) -> Result<()> {
    loop {
        let line = read_line(reader, MAX_LINE_BYTES)?;
        if line.is_empty() {
            bail!("соединение закрыто посреди chunked-тела");
        }
        let line = trim_line(&line);
        let size = line.split(';').next().unwrap_or_default().trim();
        if size.is_empty() || size.len() > 16 || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("неверный размер чанка");
        }
        let size = u64::from_str_radix(size, 16)?;
        // Трейлеры после последнего чанка не нужны: соединение закрывается сразу.
        if size == 0 || !pump(reader, size, sink)? {
            return Ok(());
        }
        read_line(reader, MAX_LINE_BYTES)?;
    }
}

fn pump_to_close(reader: &mut impl Read, sink: &mut dyn FnMut(&[u8]) -> bool) -> Result<()> {
    let mut buf = [0u8; COPY_BYTES];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(()),
            // Многие серверы закрывают TLS без `close_notify`, тело при этом полное.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e).context("чтение тела ответа"),
            Ok(n) => {
                if !sink(&buf[..n]) {
                    return Ok(());
                }
            }
        }
    }
}

/// Снимает `Content-Encoding`: кодировки перечислены в порядке применения, поэтому
/// снимаются в обратном. Число слоёв и суммарный распакованный объём ограничены.
fn decode(mut body: Vec<u8>, encodings: &str, max_body: usize) -> Result<Vec<u8>> {
    let encodings: Vec<String> = encodings
        .split(',')
        .map(|encoding| encoding.trim().to_ascii_lowercase())
        .filter(|encoding| !encoding.is_empty())
        .collect();
    if encodings.len() > MAX_ENCODINGS {
        bail!(
            "слишком много Content-Encoding: {} слоёв, допустимо не больше {MAX_ENCODINGS}",
            encodings.len()
        );
    }
    let mut inflated_total = 0usize;
    for encoding in encodings.iter().rev() {
        body = match encoding.as_str() {
            "" | "identity" => body,
            "gzip" | "x-gzip" => inflate(flate2::read::MultiGzDecoder::new(&body[..]), max_body)?,
            "deflate" => {
                // По RFC это zlib, но часть серверов шлёт «сырой» deflate.
                inflate(flate2::read::ZlibDecoder::new(&body[..]), max_body)
                    .or_else(|_| inflate(flate2::read::DeflateDecoder::new(&body[..]), max_body))?
            }
            "br" => inflate(
                brotli_decompressor::Decompressor::new(&body[..], 4096),
                max_body,
            )?,
            "zstd" => inflate(
                ruzstd::decoding::StreamingDecoder::new(&body[..])
                    .map_err(|e| anyhow!("zstd: {e}"))?,
                max_body,
            )?,
            _ => bail!("неподдерживаемый Content-Encoding"),
        };
        if encoding.as_str() != "identity" {
            inflated_total = inflated_total.saturating_add(body.len());
            let limit = max_body.saturating_mul(MAX_INFLATE_FACTOR);
            if inflated_total > limit {
                bail!("суммарный распакованный объём больше лимита в {limit} байт");
            }
        }
    }
    Ok(body)
}

/// Дочитывает распаковщик до конца, отказываясь от вывода больше `max` байт.
fn inflate(decoder: impl Read, max: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    decoder
        .take(max as u64 + 1)
        .read_to_end(&mut out)
        .context("распаковка")?;
    if out.len() > max {
        bail!("распакованные данные больше лимита в {max} байт");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::io::{Cursor, Write};

    use flate2::Compression;
    use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};

    use super::*;

    fn parse(raw: &[u8]) -> Response {
        read_response(&mut Cursor::new(raw.to_vec()), "GET", 1 << 20).unwrap()
    }

    fn parse_err(raw: &[u8], max: usize) -> String {
        format!(
            "{:#}",
            read_response(&mut Cursor::new(raw.to_vec()), "GET", max).unwrap_err()
        )
    }

    fn compress(mut encoder: impl Write, data: &[u8]) {
        encoder.write_all(data).unwrap();
        encoder.flush().unwrap();
    }

    /// Ответ ровно из `total` байт заголовков (включая пустую строку в конце).
    fn response_with_head_bytes(total: usize) -> Vec<u8> {
        let mut raw = b"HTTP/1.1 200 OK\r\n".to_vec();
        let mut remaining = total - raw.len() - 2;
        while remaining > 0 {
            let line_len = remaining.min(MAX_LINE_BYTES);
            assert!(line_len >= 5, "недостаточно места для строки заголовка");
            raw.extend_from_slice(b"X: ");
            raw.extend_from_slice("a".repeat(line_len - 5).as_bytes());
            raw.extend_from_slice(b"\r\n");
            remaining -= line_len;
        }
        raw.extend_from_slice(b"\r\n");
        assert_eq!(raw.len(), total);
        raw
    }

    #[test]
    fn reads_content_length_body() {
        let r = parse(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-A: b\r\n\r\nhelloEXTRA");
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
        assert_eq!(r.header("x-a"), Some("b"));
    }

    #[test]
    fn reads_chunked_body() {
        let r = parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;ext\r\nhello\r\n6\r\n world\r\n0\r\nX-T: 1\r\n\r\n");
        assert_eq!(r.body, b"hello world");
    }

    #[test]
    fn rejects_hostile_chunks() {
        let chunked =
            |rest: &str| format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{rest}");
        // Без checked-арифметики `len + size` переполнился бы.
        let e = parse_err(chunked("1\r\na\r\nffffffffffffffff\r\n").as_bytes(), 100);
        assert!(e.contains("лимита"), "{e}");
        assert!(
            parse_err(chunked("10000000000000000\r\n").as_bytes(), 100).contains("размер чанка")
        );
        assert!(parse_err(chunked("-1\r\n").as_bytes(), 100).contains("размер чанка"));
        assert!(parse_err(chunked("5\r\nhel").as_bytes(), 100).contains("чтение чанка"));
        let trailers = "X: 1\r\n".repeat(MAX_TRAILERS + 1);
        assert!(
            parse_err(chunked(&format!("0\r\n{trailers}\r\n")).as_bytes(), 100)
                .contains("трейлера")
        );
    }

    #[test]
    fn bounds_lines() {
        let long = format!(
            "HTTP/1.1 200 OK\r\nX: {}\r\n\r\n",
            "a".repeat(MAX_LINE_BYTES)
        );
        assert!(parse_err(long.as_bytes(), 100).contains("строка ответа"));
        let many = format!(
            "HTTP/1.1 200 OK\r\n{}\r\n",
            "X: aaaaaaaaaaaaaaaa\r\n".repeat(4000)
        );
        assert!(parse_err(many.as_bytes(), 100).contains("заголовки ответа"));
    }

    #[test]
    fn line_and_head_limits_are_exact() {
        let status_prefix = "HTTP/1.1 200 ";
        for extra in [0usize, 1] {
            let reason_len = MAX_LINE_BYTES - status_prefix.len() - 2 + extra;
            let raw = format!("{status_prefix}{}\r\n\r\n", "a".repeat(reason_len));
            if extra == 0 {
                let response = parse(raw.as_bytes());
                assert_eq!(response.status, 200);
                assert_eq!(response.reason.len(), reason_len);
            } else {
                let error = parse_err(raw.as_bytes(), 100);
                assert!(error.contains("строка ответа"), "{error}");
            }
        }

        let header_prefix = "X: ";
        for extra in [0usize, 1] {
            let value_len = MAX_LINE_BYTES - header_prefix.len() - 2 + extra;
            let raw = format!(
                "HTTP/1.1 200 OK\r\n{header_prefix}{}\r\n\r\n",
                "a".repeat(value_len)
            );
            if extra == 0 {
                let response = parse(raw.as_bytes());
                assert_eq!(response.header("x").unwrap().len(), value_len);
            } else {
                let error = parse_err(raw.as_bytes(), 100);
                assert!(error.contains("строка ответа"), "{error}");
            }
        }

        for total in [MAX_HEAD_BYTES - 1, MAX_HEAD_BYTES] {
            let response = parse(&response_with_head_bytes(total));
            assert!(response.headers.len() > 1);
            assert_eq!(
                response.header("x").unwrap().len(),
                MAX_LINE_BYTES - "X: ".len() - 2
            );
        }
        let error = parse_err(&response_with_head_bytes(MAX_HEAD_BYTES + 1), 100);
        assert!(error.contains("заголовки ответа"), "{error}");
    }

    #[test]
    fn trailer_and_chunk_boundaries_are_exact() {
        let chunked =
            |rest: &str| format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{rest}");
        let mut trailers = String::new();
        for index in 0..MAX_TRAILERS {
            let _ = write!(trailers, "X-{index}: 1\r\n");
        }
        assert_eq!(
            parse(chunked(&format!("0\r\n{trailers}\r\n")).as_bytes()).body,
            Vec::<u8>::new()
        );
        let mut too_many = String::new();
        for index in 0..=MAX_TRAILERS {
            let _ = write!(too_many, "X-{index}: 1\r\n");
        }
        let error = parse_err(chunked(&format!("0\r\n{too_many}\r\n")).as_bytes(), 100);
        assert!(error.contains("трейлера"), "{error}");

        let sixteen = "0000000000000001";
        assert_eq!(sixteen.len(), 16);
        assert_eq!(
            parse(chunked(&format!("{sixteen}\r\na\r\n0\r\n\r\n")).as_bytes()).body,
            b"a"
        );
        let seventeen = "00000000000000001";
        assert_eq!(seventeen.len(), 17);
        let error = parse_err(
            chunked(&format!("{seventeen}\r\na\r\n0\r\n\r\n")).as_bytes(),
            100,
        );
        assert!(error.contains("размер чанка"), "{error}");
    }

    #[test]
    fn body_limit_boundaries_are_exact() {
        let max = 10;
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {max}\r\n\r\n{}",
            "x".repeat(max)
        );
        let response = read_response(&mut Cursor::new(raw.into_bytes()), "GET", max).unwrap();
        assert_eq!(response.body.len(), max);
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            max + 1,
            "x".repeat(max + 1)
        );
        assert!(parse_err(raw.as_bytes(), max).contains("лимита"));

        let raw = format!("HTTP/1.0 200 OK\r\n\r\n{}", "x".repeat(max));
        let response = read_response(&mut Cursor::new(raw.into_bytes()), "GET", max).unwrap();
        assert_eq!(response.body.len(), max);
        let raw = format!("HTTP/1.0 200 OK\r\n\r\n{}", "x".repeat(max + 1));
        assert!(parse_err(raw.as_bytes(), max).contains("лимита"));

        let chunked = |len: usize| {
            format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{len:x}\r\n{}\r\n0\r\n\r\n",
                "x".repeat(len)
            )
        };
        let raw = chunked(max);
        let response = read_response(&mut Cursor::new(raw.into_bytes()), "GET", max).unwrap();
        assert_eq!(response.body.len(), max);
        let error = parse_err(chunked(max + 1).as_bytes(), max);
        assert!(error.contains("лимита"), "{error}");
    }

    #[test]
    fn skips_interim_responses() {
        let r = parse(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: x\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        assert_eq!((r.status, &r.body[..]), (200, &b"ok"[..]));
        let flood = "HTTP/1.1 100 Continue\r\n\r\n".repeat(MAX_INTERIM_RESPONSES + 1);
        assert!(parse_err(flood.as_bytes(), 100).contains("промежуточных"));
        let at_limit = format!(
            "{}HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 100 Continue\r\n\r\n".repeat(MAX_INTERIM_RESPONSES)
        );
        assert_eq!(parse(at_limit.as_bytes()).status, 200);
        let over_limit = format!(
            "{}HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 100 Continue\r\n\r\n".repeat(MAX_INTERIM_RESPONSES + 1)
        );
        assert!(parse_err(over_limit.as_bytes(), 100).contains("промежуточных"));
    }

    #[test]
    fn reads_until_close_and_head() {
        let r = parse(b"HTTP/1.0 404 Not Found\r\n\r\nnope");
        assert_eq!(
            (r.status, r.reason.as_str(), &r.body[..]),
            (404, "Not Found", &b"nope"[..])
        );
        let r = read_response(
            &mut Cursor::new(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n".to_vec()),
            "HEAD",
            100,
        )
        .unwrap();
        assert_eq!(r.body, Vec::<u8>::new());
        let r = parse(b"HTTP/1.1 204 No Content\r\nContent-Encoding: gzip\r\n\r\n");
        assert_eq!(r.body, Vec::<u8>::new());
    }

    #[test]
    fn keeps_header_order_and_case() {
        let r = parse(b"HTTP/1.1 200 OK\r\nX-Zed: 1\r\nAccept-Ranges: none\r\nx-Low: 2\r\nContent-Length: 0\r\n\r\n");
        let names: Vec<&str> = r.headers.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["X-Zed", "Accept-Ranges", "x-Low", "Content-Length"]);
    }

    #[test]
    fn reason_phrase_is_sanitized() {
        let r = parse(b"HTTP/1.1 200 O\x1b[31mK\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(r.reason, "O [31mK");
    }

    #[test]
    fn empty_encoded_body_is_not_decoded() {
        let r = parse(b"HTTP/1.1 200 OK\r\nContent-Encoding: br\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(r.body, Vec::<u8>::new());
    }

    #[test]
    fn decodes_gzip() {
        let mut gz = Vec::new();
        compress(
            GzEncoder::new(&mut gz, Compression::default()),
            b"proxies: []",
        );
        let mut raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            gz.len()
        )
        .into_bytes();
        raw.extend_from_slice(&gz);
        assert_eq!(parse(&raw).body, b"proxies: []");
    }

    #[test]
    fn decodes_deflate_zlib_and_raw() {
        let mut zlib = Vec::new();
        compress(
            ZlibEncoder::new(&mut zlib, Compression::default()),
            b"proxies: []",
        );
        assert_eq!(decode(zlib, "deflate", 1024).unwrap(), b"proxies: []");
        let mut raw = Vec::new();
        compress(
            DeflateEncoder::new(&mut raw, Compression::default()),
            b"proxies: []",
        );
        assert_eq!(decode(raw, "deflate", 1024).unwrap(), b"proxies: []");
    }

    #[test]
    fn decodes_brotli() {
        // Несжатый мета-блок с «hello» и завершающий пустой мета-блок.
        let mut packed = vec![0x40, 0x00, 0x10];
        packed.extend_from_slice(b"hello");
        packed.push(0x03);
        assert_eq!(decode(packed, "br", 1024).unwrap(), b"hello");
    }

    #[test]
    fn decodes_zstd() {
        let packed = ruzstd::encoding::compress_to_vec(
            &b"proxies: []"[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        assert_eq!(decode(packed, "zstd", 1024).unwrap(), b"proxies: []");
    }

    #[test]
    fn undoes_stacked_encodings_in_reverse() {
        let mut gz = Vec::new();
        compress(GzEncoder::new(&mut gz, Compression::default()), b"data");
        let mut zlib = Vec::new();
        compress(ZlibEncoder::new(&mut zlib, Compression::default()), &gz);
        assert_eq!(decode(zlib, "gzip, deflate", 1024).unwrap(), b"data");
        assert!(decode(b"x".to_vec(), "rot13", 1024).is_err());
    }

    #[test]
    fn decompression_is_bounded() {
        let mut gz = Vec::new();
        compress(
            GzEncoder::new(&mut gz, Compression::best()),
            &vec![0u8; 1 << 20],
        );
        assert!(gz.len() < 4096);
        let e = format!("{:#}", decode(gz, "gzip", 1000).unwrap_err());
        assert!(e.contains("лимита"), "{e}");
    }

    #[test]
    fn stacked_gzip_is_decoded_within_limits() {
        let mut body = b"data".to_vec();
        for _ in 0..3 {
            let mut gz = Vec::new();
            compress(GzEncoder::new(&mut gz, Compression::default()), &body);
            body = gz;
        }
        assert_eq!(decode(body, "gzip, gzip, gzip", 1024).unwrap(), b"data");

        let mut at_limit = b"data".to_vec();
        for _ in 0..MAX_ENCODINGS {
            let mut gz = Vec::new();
            compress(GzEncoder::new(&mut gz, Compression::default()), &at_limit);
            at_limit = gz;
        }
        let encodings = ["gzip"; MAX_ENCODINGS].join(", ");
        assert_eq!(decode(at_limit.clone(), &encodings, 1024).unwrap(), b"data");
        let over_limit = ["gzip"; MAX_ENCODINGS + 1].join(", ");
        let error = format!("{:#}", decode(at_limit, &over_limit, 1024).unwrap_err());
        assert!(error.contains("Content-Encoding"), "{error}");

        let mut too_many = b"data".to_vec();
        for _ in 0..5 {
            let mut gz = Vec::new();
            compress(GzEncoder::new(&mut gz, Compression::default()), &too_many);
            too_many = gz;
        }
        let e = format!(
            "{:#}",
            decode(too_many, "gzip, gzip, gzip, gzip, gzip", 1024).unwrap_err()
        );
        assert!(e.contains("Content-Encoding"), "{e}");
    }

    #[test]
    fn total_inflated_size_is_bounded_across_layers() {
        let raw: Vec<u8> = (0..800u32)
            .map(|index| u8::try_from((index * 37 + index / 7) % 256).unwrap_or(0))
            .collect();
        let mut body = raw;
        for _ in 0..4 {
            let mut gz = Vec::new();
            compress(GzEncoder::new(&mut gz, Compression::none()), &body);
            body = gz;
        }
        let e = format!(
            "{:#}",
            decode(body, "gzip, gzip, gzip, gzip", 1024).unwrap_err()
        );
        assert!(e.contains("суммарный") || e.contains("лимита"), "{e}");
    }

    #[test]
    fn enforces_body_limit() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n".to_vec();
        assert!(read_response(&mut Cursor::new(raw), "GET", 10).is_err());
        let raw = b"HTTP/1.0 200 OK\r\n\r\n0123456789ABCDEF".to_vec();
        assert!(read_response(&mut Cursor::new(raw), "GET", 10).is_err());
    }

    #[test]
    fn rejects_garbage() {
        assert!(read_response(&mut Cursor::new(b"SSH-2.0\r\n\r\n".to_vec()), "GET", 10).is_err());
        assert!(
            read_response(
                &mut Cursor::new(b"HTTP/1.1 20 OK\r\n\r\n".to_vec()),
                "GET",
                10
            )
            .is_err()
        );
        assert!(read_response(&mut Cursor::new(Vec::new()), "GET", 10).is_err());
    }

    /// Детерминированный обход случайных входов: недоверенный ответ не должен
    /// вызывать панику, а тело не должно превышать лимит.
    #[test]
    fn random_input_never_panics_or_exceeds_the_limit() {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for round in 0..4000 {
            let mut raw = Vec::new();
            if round % 2 == 0 {
                raw.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
            }
            let len = usize::try_from(next() % 1024).unwrap();
            for _ in 0..len {
                raw.push((next() & 0xff) as u8);
            }
            let method = if round % 3 == 0 { "HEAD" } else { "GET" };
            let max = 1 + usize::try_from(next() % 256).unwrap();
            if let Ok(response) = read_response(&mut Cursor::new(raw), method, max) {
                assert!(response.body.len() <= max);
            }
        }
    }

    /// Детерминированный xorshift64*: одинаковые входы на всех машинах и в CI.
    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Self {
            Self(seed.max(1))
        }

        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, max: usize) -> usize {
            usize::try_from(self.next() % u64::try_from(max).unwrap_or(1)).unwrap_or(0)
        }

        fn bytes(&mut self, max: usize) -> Vec<u8> {
            let len = self.below(max + 1);
            (0..len)
                .map(|_| u8::try_from(self.next() % 256).unwrap_or(0))
                .collect()
        }
    }

    const HEADS: [&str; 7] = [
        "HTTP/1.1 200 OK\r\n",
        "HTTP/1.1 204 No Content\r\n",
        "HTTP/1.0 404 Not Found\r\n",
        "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n",
        "HTTP/1.1 999 X\r\n",
        "HTTP/1.1 20 OK\r\n",
        "SSH-2.0\r\n",
    ];
    const HEADERS: [&str; 10] = [
        "Content-Length: 5",
        "Content-Length: 999999999999999999999",
        "Content-Length: 4096",
        "Transfer-Encoding: chunked",
        "Transfer-Encoding: gzip, chunked",
        "Content-Encoding: gzip",
        "Content-Encoding: deflate, br",
        "Content-Encoding: zstd",
        "Content-Encoding: identity",
        "X: \u{1b}[31m",
    ];
    const PIECES: [&str; 10] = [
        "5\r\nhello\r\n",
        "0\r\n\r\n",
        "0\r\nX-T: 1\r\n\r\n",
        "ffffffffffffffff\r\n",
        "10000000000000000\r\n",
        "-1\r\n",
        "5;ext=1\r\nhello\r\n",
        "\r\n",
        "zz\r\n",
        "5\r\nhel",
    ];

    fn sample(rng: &mut Rng) -> Vec<u8> {
        if rng.below(32) == 0 {
            let total = match rng.below(3) {
                0 => MAX_HEAD_BYTES - 1,
                1 => MAX_HEAD_BYTES,
                _ => MAX_HEAD_BYTES + 1,
            };
            return response_with_head_bytes(total);
        }
        if rng.below(4) == 0 {
            return rng.bytes(1024);
        }
        let mut raw = HEADS[rng.below(HEADS.len())].as_bytes().to_vec();
        for _ in 0..rng.below(5) {
            raw.extend_from_slice(HEADERS[rng.below(HEADERS.len())].as_bytes());
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"\r\n");
        if rng.below(2) == 0 {
            for _ in 0..rng.below(5) {
                raw.extend_from_slice(PIECES[rng.below(PIECES.len())].as_bytes());
            }
        } else {
            raw.extend(rng.bytes(512));
        }
        raw
    }

    #[test]
    fn random_responses_do_not_panic_and_stay_within_limits() {
        let mut rng = Rng::new(0x00ff_1234_abcd_5678);
        let methods = ["GET", "HEAD", "POST"];
        for _ in 0..3000 {
            let raw = sample(&mut rng);
            let max = [64, 256, 4096][rng.below(3)];
            let method = methods[rng.below(methods.len())];
            let result = read_response(&mut Cursor::new(raw), method, max);
            if let Ok(response) = result {
                assert!(
                    response.body.len() <= max,
                    "тело больше лимита: {} > {max}",
                    response.body.len()
                );
                assert!((100..=999).contains(&response.status));
            }
        }
    }
}
