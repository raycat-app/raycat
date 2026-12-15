//! Разрешение имён мимо kill switch шлюза.
//!
//! Kill switch выпускает наружу только помеченные пакеты (`SO_MARK`), поэтому DNS-запросы
//! приложений не могут уйти открытым текстом. Но найти адрес сервера клиенту всё равно
//! нужно, и он спрашивает upstream-серверы сам, через помеченные сокеты: обычный DNS,
//! записи A и AAAA, UDP с повтором по TCP для усечённых ответов. Имена без точки
//! (контейнеры, сервисы compose) остаются системному резолверу: Docker отвечает на них
//! сам, никого снаружи не спрашивая. Локальные записи `/etc/hosts` (в том числе имена
//! с точкой) проверяются до внешнего DNS: они не требуют сети и не должны теряться
//! из-за kill switch.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Once;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};

use crate::client::remaining;
use crate::socket;

const RESOLV_CONF: &str = "/etc/resolv.conf";
const HOSTS_FILE: &str = "/etc/hosts";
const MAX_HOSTS_BYTES: u64 = 1024 * 1024;
/// Явный список DNS-серверов: заменяет `/etc/resolv.conf` для служебных запросов.
const DNS_ENV: &str = "RAYCAT_DNS";
/// Используется, если в настройках резолвера нет ни одного доступного отсюда сервера.
const FALLBACK: [IpAddr; 2] = [
    IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
    IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
];
const PER_SERVER: Duration = Duration::from_secs(3);
const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const MAX_TCP_ANSWER: usize = 64 * 1024;

/// Нужно ли искать `host` в обход системного резолвера. Имена без точки (контейнеры,
/// сервисы compose) остаются системному резолверу: Docker отвечает на них сам.
/// Локальные записи `/etc/hosts` проверяются внутри [`resolve`] до внешнего DNS.
pub(crate) fn needs_marked_lookup(host: &str) -> bool {
    host.contains('.') && host.parse::<IpAddr>().is_err()
}

/// Адреса `host`, полученные от upstream-серверов через сокеты с меткой `mark`:
/// IPv4, а если их нет — IPv6.
pub(crate) fn resolve(
    host: &str,
    port: u16,
    mark: u32,
    deadline: Instant,
) -> Result<Vec<SocketAddr>> {
    let hosts = read_hosts();
    resolve_with_hosts(host, port, mark, deadline, &hosts)
}

fn read_hosts() -> String {
    let mut text = String::new();
    if let Ok(file) = std::fs::File::open(HOSTS_FILE) {
        let _ = file.take(MAX_HOSTS_BYTES).read_to_string(&mut text);
    }
    text
}

/// Записи `/etc/hosts` для `host`: адреса с портом. Сравнение имён без учёта регистра
/// и конечной точки; закомментированные строки и мусор пропускаются.
fn hosts_lookup(text: &str, host: &str, port: u16) -> Vec<SocketAddr> {
    let wanted = host.trim_end_matches('.');
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default();
        let mut tokens = line.split_whitespace();
        let Some(address) = tokens.next() else {
            continue;
        };
        let Ok(ip) = address.parse::<IpAddr>() else {
            continue;
        };
        if tokens.any(|name| name.trim_end_matches('.').eq_ignore_ascii_case(wanted)) {
            found.push(SocketAddr::new(ip, port));
        }
    }
    found
}

fn resolve_with_hosts(
    host: &str,
    port: u16,
    mark: u32,
    deadline: Instant,
    hosts: &str,
) -> Result<Vec<SocketAddr>> {
    let local = hosts_lookup(hosts, host, port);
    if !local.is_empty() {
        return Ok(local);
    }
    let text = std::fs::read_to_string(RESOLV_CONF).unwrap_or_default();
    let explicit = std::env::var(DNS_ENV).ok();
    let selected = select_upstreams(&text, explicit.as_deref())?;
    if selected.fallback {
        warn_fallback(&selected.servers);
    }
    let servers = selected.servers;
    let mut found = Vec::new();
    let mut last_err = None;
    for qtype in [TYPE_A, TYPE_AAAA] {
        if !found.is_empty() {
            break;
        }
        for &server in &servers {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match lookup(
                SocketAddr::new(server, 53),
                host,
                qtype,
                Some(mark),
                PER_SERVER.min(left),
            ) {
                Ok(ips) => {
                    found.extend(ips.into_iter().map(|ip| SocketAddr::new(ip, port)));
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
    }
    if found.is_empty() {
        return Err(match last_err {
            Some(e) => anyhow!(e).context(format!("разрешение имени {host} (серверы {servers:?})")),
            None => anyhow!("у {host} нет адресов"),
        });
    }
    Ok(found)
}

/// Upstream-серверы, доступные из этого сетевого пространства имён, из resolv.conf.
/// Встроенный резолвер Docker (`127.0.0.11`) перечисляет свои upstream в комментарии:
/// `# ExtServers: [1.1.1.1 host(192.168.0.1)]`. Loopback-серверы пропускаются: они
/// пересылают запрос откуда-то ещё и уже без метки.
fn from_resolv_conf(resolv_conf: &str) -> Vec<IpAddr> {
    let docker = resolv_conf
        .lines()
        .find_map(|line| line.strip_prefix("# ExtServers:"))
        .map(|list| {
            list.trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .split_whitespace()
                .map(|s| s.trim_start_matches("host(").trim_end_matches(')'))
                .collect::<Vec<_>>()
        });
    let listed = docker.unwrap_or_else(|| {
        resolv_conf
            .lines()
            .filter_map(|line| line.trim().strip_prefix("nameserver"))
            .map(str::trim)
            .collect()
    });
    listed
        .into_iter()
        .filter_map(|s| {
            s.parse::<IpAddr>()
                .or_else(|_| s.parse::<SocketAddr>().map(|a| a.ip()))
                .ok()
        })
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        .collect()
}

struct Upstreams {
    servers: Vec<IpAddr>,
    /// Серверы из `FALLBACK`, а не из настроек: об этом нужно предупредить.
    fallback: bool,
}

/// Выбирает серверы: явная настройка важнее resolv.conf, а если пригодных адресов
/// нет — публичный резерв. Молча подменять резолвер нельзя: это утечка DNS и обход
/// локальной политики.
fn select_upstreams(resolv_conf: &str, explicit: Option<&str>) -> Result<Upstreams> {
    if let Some(text) = explicit.filter(|text| !text.trim().is_empty()) {
        return Ok(Upstreams {
            servers: parse_explicit(text)?,
            fallback: false,
        });
    }
    let servers = from_resolv_conf(resolv_conf);
    if servers.is_empty() {
        Ok(Upstreams {
            servers: FALLBACK.to_vec(),
            fallback: true,
        })
    } else {
        Ok(Upstreams {
            servers,
            fallback: false,
        })
    }
}

fn parse_explicit(text: &str) -> Result<Vec<IpAddr>> {
    let mut servers = Vec::new();
    for item in text.split(|c: char| c == ',' || c.is_whitespace()) {
        if item.is_empty() {
            continue;
        }
        let ip = item
            .parse::<IpAddr>()
            .map_err(|_| anyhow!("{DNS_ENV}: элемент не является IP-адресом"))?;
        if ip.is_loopback() || ip.is_unspecified() {
            bail!("{DNS_ENV}: loopback-сервер не подходит для запросов с меткой");
        }
        servers.push(ip);
    }
    if servers.is_empty() {
        bail!("{DNS_ENV}: не задан ни один IP-адрес");
    }
    Ok(servers)
}

fn fallback_warning(servers: &[IpAddr]) -> String {
    let names: Vec<String> = servers.iter().map(ToString::to_string).collect();
    format!(
        "в /etc/resolv.conf нет пригодного DNS-сервера, служебные запросы пойдут через {}; \
         задайте свой: {DNS_ENV}=адрес[,адрес]",
        names.join(", ")
    )
}

/// Предупреждение пишется один раз на процесс, чтобы цикл обновления не залил журнал.
fn warn_fallback(servers: &[IpAddr]) {
    static WARNED: Once = Once::new();
    WARNED.call_once(|| {
        let _ = writeln!(
            io::stderr(),
            "raycat: предупреждение: {}",
            fallback_warning(servers)
        );
    });
}

/// Один запрос типа `qtype` об имени `host` к `server`; для NXDOMAIN — пустой список.
fn lookup(
    server: SocketAddr,
    host: &str,
    qtype: u16,
    mark: Option<u32>,
    timeout: Duration,
) -> io::Result<Vec<IpAddr>> {
    let deadline = Instant::now() + timeout;
    let mut id = [0u8; 2];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut id)
        .map_err(|_| io::Error::other("нет случайных данных для идентификатора DNS-запроса"))?;
    let query = encode_query(u16::from_be_bytes(id), host, qtype)?;

    let udp = match mark {
        Some(mark) => UdpSocket::from(socket::marked_socket(&server, libc::SOCK_DGRAM, mark)?),
        None => UdpSocket::bind(if server.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })?,
    };
    udp.connect(server)?;
    udp.send(&query)?;
    let mut buf = [0u8; 1500];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "тайм-аут DNS-запроса",
            ));
        }
        udp.set_read_timeout(Some(left))?;
        let n = udp.recv(&mut buf)?;
        match parse_answer(&buf[..n], &query, qtype) {
            Err(Answer::Truncated) => return lookup_tcp(server, &query, qtype, mark, deadline),
            Err(Answer::Bad(e)) => return Err(io::Error::other(e)),
            Ok(ips) => return Ok(ips),
            // Не ответ на наш запрос: ждём дальше.
            Err(Answer::Mismatch) => {}
        }
    }
}

fn lookup_tcp(
    server: SocketAddr,
    query: &[u8],
    qtype: u16,
    mark: Option<u32>,
    deadline: Instant,
) -> io::Result<Vec<IpAddr>> {
    let left = remaining(deadline)?;
    let mut tcp = match mark {
        Some(mark) => socket::connect_marked(&server, left, mark)?,
        None => std::net::TcpStream::connect_timeout(&server, left)?,
    };
    tcp.set_read_timeout(Some(remaining(deadline)?))?;
    tcp.set_write_timeout(Some(remaining(deadline)?))?;
    let len = u16::try_from(query.len()).map_err(io::Error::other)?;
    let mut framed = len.to_be_bytes().to_vec();
    framed.extend_from_slice(query);
    tcp.write_all(&framed)?;
    let mut len = [0u8; 2];
    tcp.read_exact(&mut len)?;
    let len = usize::from(u16::from_be_bytes(len)).min(MAX_TCP_ANSWER);
    let mut answer = vec![0u8; len];
    tcp.read_exact(&mut answer)?;
    parse_answer(&answer, query, qtype).map_err(|e| match e {
        Answer::Bad(e) => io::Error::other(e),
        Answer::Mismatch | Answer::Truncated => io::Error::other("неожиданный ответ DNS по TCP"),
    })
}

fn encode_query(id: u16, host: &str, qtype: u16) -> io::Result<Vec<u8>> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("недопустимое имя хоста {host:?}"),
        )
    };
    let name = host.strip_suffix('.').unwrap_or(host);
    if !name.is_ascii() || name.len() > 253 {
        return Err(invalid());
    }
    let mut out = Vec::with_capacity(18 + name.len());
    out.extend_from_slice(&id.to_be_bytes());
    // Нужна рекурсия; один вопрос.
    out.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        let len = u8::try_from(label.len()).map_err(|_| invalid())?;
        if label.is_empty() || len > 63 {
            return Err(invalid());
        }
        out.push(len);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    Ok(out)
}

enum Answer {
    /// Другой id или вопрос: посторонний или поддельный пакет.
    Mismatch,
    /// Сервер выставил TC: спросить ещё раз по TCP.
    Truncated,
    Bad(String),
}

/// Адреса типа `qtype` из секции ответов на `query` (записи CNAME пропускаются:
/// рекурсивный сервер сам включает их цели).
fn parse_answer(msg: &[u8], query: &[u8], qtype: u16) -> Result<Vec<IpAddr>, Answer> {
    let question = &query[12..];
    if msg.len() < 12 || msg[..2] != query[..2] || msg[2] & 0x80 == 0 {
        return Err(Answer::Mismatch);
    }
    // Вопрос должен быть повторён в ответе (имена сравниваются без учёта регистра).
    let echoed = msg.get(12..12 + question.len()).ok_or(Answer::Mismatch)?;
    if !echoed.eq_ignore_ascii_case(question) || u16::from_be_bytes([msg[4], msg[5]]) != 1 {
        return Err(Answer::Mismatch);
    }
    if msg[2] & 0x02 != 0 {
        return Err(Answer::Truncated);
    }
    match msg[3] & 0x0f {
        0 => {}
        3 => return Ok(Vec::new()),
        rcode => return Err(Answer::Bad(format!("DNS-сервер ответил с кодом {rcode}"))),
    }
    let answers = u16::from_be_bytes([msg[6], msg[7]]);
    let bad = || Answer::Bad("некорректный ответ DNS".into());
    let mut pos = 12 + question.len();
    let mut ips = Vec::new();
    for _ in 0..answers {
        pos = skip_name(msg, pos).ok_or_else(bad)?;
        let fixed = msg.get(pos..pos + 10).ok_or_else(bad)?;
        let rtype = u16::from_be_bytes([fixed[0], fixed[1]]);
        let class = u16::from_be_bytes([fixed[2], fixed[3]]);
        let len = usize::from(u16::from_be_bytes([fixed[8], fixed[9]]));
        let data = msg.get(pos + 10..pos + 10 + len).ok_or_else(bad)?;
        pos += 10 + len;
        if class != 1 || rtype != qtype {
            continue;
        }
        match (rtype, <[u8; 4]>::try_from(data), <[u8; 16]>::try_from(data)) {
            (TYPE_A, Ok(v4), _) => ips.push(IpAddr::V4(Ipv4Addr::from(v4))),
            (TYPE_AAAA, _, Ok(v6)) => ips.push(IpAddr::V6(Ipv6Addr::from(v6))),
            _ => return Err(bad()),
        }
    }
    Ok(ips)
}

/// Позиция после имени (возможно, сжатого) в `pos`. Указатели не разворачиваются,
/// поэтому зацикливаться нечему.
fn skip_name(msg: &[u8], mut pos: usize) -> Option<usize> {
    loop {
        let len = *msg.get(pos)?;
        match len {
            0 => return Some(pos + 1),
            l if l & 0xc0 == 0xc0 => return msg.get(pos + 1).map(|_| pos + 2),
            l if l & 0xc0 == 0 => pos += 1 + usize::from(l),
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    const DOCKER: &str = "# Generated by Docker Engine.\nnameserver 127.0.0.11\noptions ndots:0\n\n\
                          # Based on host file: '/etc/resolv.conf' (internal resolver)\n";

    #[test]
    fn upstreams_come_from_docker_or_resolv_conf() {
        let explicit = format!("{DOCKER}# ExtServers: [9.9.9.9 1.0.0.1]\n# Overrides: []\n");
        let quad9 = IpAddr::from([9, 9, 9, 9]);
        assert_eq!(
            from_resolv_conf(&explicit),
            vec![quad9, IpAddr::from([1, 0, 0, 1])]
        );
        let router = format!("{DOCKER}# ExtServers: [host(192.168.0.1) host(127.0.0.53)]\n");
        assert_eq!(
            from_resolv_conf(&router),
            vec![IpAddr::from([192, 168, 0, 1])]
        );
        let plain = "nameserver 9.9.9.9\nnameserver 127.0.0.53\nnameserver 2606:4700::1111\n";
        assert_eq!(
            from_resolv_conf(plain),
            vec![
                IpAddr::from([9, 9, 9, 9]),
                "2606:4700::1111".parse().unwrap()
            ]
        );
        assert_eq!(
            from_resolv_conf("nameserver 127.0.0.53\n"),
            Vec::<IpAddr>::new()
        );
        assert_eq!(from_resolv_conf(""), Vec::<IpAddr>::new());
    }

    #[test]
    fn fallback_is_announced_and_raycat_dns_wins() {
        let selected = select_upstreams("nameserver 127.0.0.53\n", None).unwrap();
        assert_eq!(selected.servers, FALLBACK.to_vec());
        assert!(selected.fallback);
        let warning = fallback_warning(&selected.servers);
        assert!(warning.contains("1.1.1.1") && warning.contains("8.8.8.8"));
        assert!(warning.contains(DNS_ENV), "{warning}");

        let selected =
            select_upstreams("nameserver 127.0.0.53\n", Some("9.9.9.9, 149.112.112.112")).unwrap();
        assert_eq!(
            selected.servers,
            vec![
                IpAddr::from([9, 9, 9, 9]),
                IpAddr::from([149, 112, 112, 112])
            ]
        );
        assert!(!selected.fallback);

        let selected = select_upstreams("nameserver 9.9.9.9\n", Some("1.0.0.1")).unwrap();
        assert_eq!(selected.servers, vec![IpAddr::from([1, 0, 0, 1])]);
        assert!(!selected.fallback);

        assert!(select_upstreams("", Some("127.0.0.53")).is_err());
        assert!(select_upstreams("", Some("not-an-ip")).is_err());
        assert!(select_upstreams("", Some(" ")).unwrap().fallback);
    }

    #[test]
    fn only_dotted_names_bypass_the_system_resolver() {
        assert!(needs_marked_lookup("panel.example.com"));
        assert!(!needs_marked_lookup("squid"), "имена сервисов compose");
        assert!(!needs_marked_lookup("203.0.113.7"));
        assert!(!needs_marked_lookup("2001:db8::1"));
    }

    #[test]
    fn hosts_file_answers_dotted_names_before_external_dns() {
        let hosts = "127.0.0.1 localhost\n192.168.10.5 db.internal db # service\n::1 v6.internal\n";
        let expected = vec![SocketAddr::from(([192, 168, 10, 5], 5432))];
        assert_eq!(hosts_lookup(hosts, "db.internal", 5432), expected);
        assert_eq!(hosts_lookup(hosts, "DB.INTERNAL.", 5432), expected);
        assert_eq!(
            hosts_lookup(hosts, "v6.internal", 443),
            vec![SocketAddr::new(IpAddr::from([0, 0, 0, 0, 0, 0, 0, 1]), 443)]
        );
        assert_eq!(
            hosts_lookup(hosts, "other.internal", 80),
            Vec::<SocketAddr>::new()
        );
        assert_eq!(
            hosts_lookup("not-an-ip host.internal", "host.internal", 80),
            Vec::<SocketAddr>::new()
        );

        let resolved = resolve_with_hosts(
            "db.internal",
            5432,
            0x1111,
            Instant::now() + Duration::from_secs(1),
            hosts,
        )
        .unwrap();
        assert_eq!(resolved, expected);
    }

    #[test]
    fn rejects_bad_names() {
        assert!(encode_query(1, "a..b", TYPE_A).is_err());
        assert!(encode_query(1, &format!("{}.com", "x".repeat(64)), TYPE_A).is_err());
        assert!(encode_query(1, "пример.рф", TYPE_A).is_err());
        assert_eq!(
            encode_query(1, "a.b.", TYPE_A).unwrap(),
            encode_query(1, "a.b", TYPE_A).unwrap()
        );
    }

    /// Ответ на `query`: сначала CNAME, затем `ips`, имена сжаты.
    fn reply(query: &[u8], flags: [u8; 2], ips: &[IpAddr]) -> Vec<u8> {
        let mut out = query[..2].to_vec();
        out.extend_from_slice(&flags);
        out.extend_from_slice(&[0, 1]);
        out.extend_from_slice(&(u16::try_from(ips.len()).unwrap() + 1).to_be_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&query[12..]);
        // CNAME: указатель на имя из вопроса, цель — «c.» и указатель.
        out.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 4, 1, b'c', 0xc0, 12]);
        for ip in ips {
            let (rtype, data) = match ip {
                IpAddr::V4(v4) => (TYPE_A, v4.octets().to_vec()),
                IpAddr::V6(v6) => (TYPE_AAAA, v6.octets().to_vec()),
            };
            out.extend_from_slice(&[0xc0, 12]);
            out.extend_from_slice(&rtype.to_be_bytes());
            out.extend_from_slice(&[0, 1, 0, 0, 0, 60]);
            out.extend_from_slice(&u16::try_from(data.len()).unwrap().to_be_bytes());
            out.extend_from_slice(&data);
        }
        out
    }

    #[test]
    fn parses_answers_and_rejects_strays() {
        let query = encode_query(0x1234, "panel.example.com", TYPE_A).unwrap();
        let ips = [
            IpAddr::from([203, 0, 113, 7]),
            IpAddr::from([203, 0, 113, 8]),
        ];
        let ok = reply(&query, [0x81, 0x80], &ips);
        assert_eq!(parse_answer(&ok, &query, TYPE_A).ok(), Some(ips.to_vec()));

        let mut other_id = ok.clone();
        other_id[1] ^= 1;
        assert!(matches!(
            parse_answer(&other_id, &query, TYPE_A),
            Err(Answer::Mismatch)
        ));
        let other_name = reply(
            &encode_query(0x1234, "evil.example.com", TYPE_A).unwrap(),
            [0x81, 0x80],
            &ips,
        );
        assert!(matches!(
            parse_answer(&other_name, &query, TYPE_A),
            Err(Answer::Mismatch)
        ));
        let truncated = reply(&query, [0x83, 0x80], &[]);
        assert!(matches!(
            parse_answer(&truncated, &query, TYPE_A),
            Err(Answer::Truncated)
        ));
        let nxdomain = reply(&query, [0x81, 0x83], &[]);
        assert_eq!(parse_answer(&nxdomain, &query, TYPE_A).ok(), Some(vec![]));
        let servfail = reply(&query, [0x81, 0x82], &[]);
        assert!(matches!(
            parse_answer(&servfail, &query, TYPE_A),
            Err(Answer::Bad(_))
        ));
        assert!(matches!(
            parse_answer(&ok[..ok.len() - 2], &query, TYPE_A),
            Err(Answer::Bad(_))
        ));
    }

    #[test]
    fn asks_a_server_over_udp_and_tcp() {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tcp = std::net::TcpListener::bind(udp.local_addr().unwrap()).unwrap();
        let server = udp.local_addr().unwrap();
        let ip = IpAddr::from([203, 0, 113, 9]);
        let handle = thread::spawn(move || {
            let mut buf = [0u8; 512];
            // Сначала посторонний пакет с чужим id, потом усечённый ответ.
            let (n, peer) = udp.recv_from(&mut buf).unwrap();
            let mut stray = reply(&buf[..n], [0x81, 0x80], &[IpAddr::from([6, 6, 6, 6])]);
            stray[0] ^= 0xff;
            udp.send_to(&stray, peer).unwrap();
            udp.send_to(&reply(&buf[..n], [0x83, 0x80], &[]), peer)
                .unwrap();
            let (mut conn, _) = tcp.accept().unwrap();
            let mut len = [0u8; 2];
            conn.read_exact(&mut len).unwrap();
            let mut query = vec![0u8; usize::from(u16::from_be_bytes(len))];
            conn.read_exact(&mut query).unwrap();
            let answer = reply(&query, [0x81, 0x80], &[ip]);
            conn.write_all(&u16::try_from(answer.len()).unwrap().to_be_bytes())
                .unwrap();
            conn.write_all(&answer).unwrap();
        });
        let ips = lookup(
            server,
            "panel.example.com",
            TYPE_A,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(ips, vec![ip]);
        handle.join().unwrap();
    }
}
