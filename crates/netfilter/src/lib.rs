//! Что демон делает с сетевым стеком Linux в режиме шлюза.
//!
//! Схема (подробнее — в [`ruleset`]): исходящие tcp и udp помечаются в `output`,
//! ядро заново выбирает маршрут и по политике `fwmark → таблица` отправляет пакет
//! на loopback, где правило `prerouting` отдаёт его прозрачному сокету xray
//! (TPROXY). Собственные сокеты xray и демона несут другую метку и идут мимо.
//! Если xray не слушает, помеченный пакет всё равно попадает на loopback и получает
//! отказ от локального стека: наружу он не выходит. Запасное blackhole-правило
//! отбрасывает помеченный пакет, если пропало правило перехвата или маршрут в его
//! таблице, поэтому перехват не открывается сам. Kill switch дополнительно не
//! выпускает то, что перехват не затрагивает (ICMP, другие протоколы, IPv6), и
//! пересылаемый трафик: контейнеры в bridge-сети, ВМ и чужие netns. Исключения —
//! ответы на входящие соединения и назначения из приватных сетей.
//!
//! Шлюз для локальной сети ([`Lan`]) работает так же: пакеты устройств помечаются
//! в `prerouting` и там же достаются прозрачному сокету. Они доставляются локально,
//! поэтому пересылка (`ip_forward`) не нужна; при kill switch то, что всё же дошло
//! до `forward`, отбрасывается.
//!
//! TPROXY для пересылаемого трафика не ставится. В Docker правила действуют только
//! в пространстве имён контейнера raycat: обычный bridge-контейнер нужно запускать
//! с `network_mode: service:raycat` или с отдельным VPN-sidecar.
//!
//! Не перехватывается ICMP: без kill switch `ping` идёт напрямую.

mod cidr;
mod dns;
mod exec;
mod install;
mod lan;
mod lock;
mod rules;
mod ruleset;

pub use cidr::{Cidr, CidrError};
pub use dns::{
    dns_leak, dns_leak_message, dns_leak_message_in, docker_dns_via_host, docker_dns_via_host_in,
};
pub use install::{
    install, install_until, is_installed, is_installed_until, remove, remove_until, replace,
    replace_until,
};
pub use lan::{has_default_route, resolve_lan, resolve_lan_until};
pub use lock::{NETFILTER_LOCK_PORT, NetfilterLock};
pub use rules::{
    DEFAULT_BLACKHOLE_PRIORITY, DEFAULT_BYPASS, DEFAULT_INTERCEPT_MARK, DEFAULT_OWN_MARK,
    DEFAULT_ROUTE_TABLE, DEFAULT_RULE_PRIORITY, DEFAULT_TPROXY_PORT, Lan, MAX_LAN_SUBNETS, Rules,
    interface_name_problem, lan_subnet_problem,
};
pub use ruleset::ruleset;
