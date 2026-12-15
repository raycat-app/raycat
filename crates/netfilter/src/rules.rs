use anyhow::{Result, bail};

use crate::cidr::Cidr;

/// Метка собственных сокетов xray и демона. Единственная метка, которую правила
/// пропускают мимо перехвата и kill switch. Старшие 16 бит заняты, младшие нулевые:
/// биты 0x4000 и 0x8000 использует kube-proxy, младшие — swarm и Cilium, а
/// Tailscale сравнивает только байт 0xff0000 с другим значением.
pub const DEFAULT_OWN_MARK: u32 = 0x5243_0000;
/// Метка перехваченных пакетов: по ней политика маршрутизации отправляет пакет
/// на loopback, а правило `prerouting` отдаёт его прозрачному сокету xray.
pub const DEFAULT_INTERCEPT_MARK: u32 = 0x5254_0000;
pub const DEFAULT_TPROXY_PORT: u16 = 12345;
/// Номер таблицы маршрутизации: вне зарезервированных (0, 253–255) и вне
/// обычных для Tailscale (52) и wg-quick (51820).
pub const DEFAULT_ROUTE_TABLE: u32 = 7263;
/// Приоритет правила перехвата. Должен быть ниже запасного blackhole-правила
/// [`DEFAULT_BLACKHOLE_PRIORITY`]: тогда пакет сначала ищет таблицу перехвата
/// и только потом попадает под отбрасывание. Диапазон до Tailscale (5200) и
/// wg-quick, которые занимают 5200+ и 32764/32765.
pub const DEFAULT_RULE_PRIORITY: u32 = 5100;
/// Запасное правило: помеченный пакет, для которого пропало правило перехвата или
/// маршрут в его таблице, отбрасывается, а не уходит напрямую. Стоит сразу после
/// правила перехвата (`priority + 1`) и раньше Tailscale (5200) и `main` (32766).
pub const DEFAULT_BLACKHOLE_PRIORITY: u32 = DEFAULT_RULE_PRIORITY + 1;

/// Сети, к которым трафик идёт напрямую: приватные, link-local, CGNAT.
pub const DEFAULT_BYPASS: [Cidr; 7] = [
    Cidr::v4(10, 0, 0, 0, 8),
    Cidr::v4(172, 16, 0, 0, 12),
    Cidr::v4(192, 168, 0, 0, 16),
    Cidr::v4(169, 254, 0, 0, 16),
    Cidr::v4(100, 64, 0, 0, 10),
    Cidr::v6(0xfc00, 7),
    Cidr::v6(0xfe80, 10),
];

const MAX_BYPASS: usize = 1024;
const RESERVED_TABLES: [u32; 4] = [0, 253, 254, 255];
/// Первый приоритет Tailscale; оба правила raycat должны быть раньше него.
const TAILSCALE_RULE_PRIORITY: u32 = 5200;
const MAX_RULE_PRIORITY: u32 = TAILSCALE_RULE_PRIORITY - 2;
const MAX_INTERFACE_BYTES: usize = 15;
pub const MAX_LAN_SUBNETS: usize = 32;
const LAN_PREFIXES: std::ops::RangeInclusive<u8> = 8..=31;

/// Устройства локальной сети, трафик которых проходит через хост: перехватывается
/// всё, что они отправляют, кроме адресов самого хоста и их собственных подсетей.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lan {
    /// Интерфейс, на который приходят пакеты устройств.
    pub interface: String,
    /// Подсети устройств (только IPv4); пакеты из других адресов не перехватываются.
    pub subnets: Vec<Cidr>,
}

/// Почему имя нельзя подставлять в правила nftables; `None` — имя годится.
pub fn interface_name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("имя интерфейса не может быть пустым");
    }
    if name.len() > MAX_INTERFACE_BYTES {
        return Some("имя интерфейса длиннее 15 знаков");
    }
    if name == "." || name == ".." {
        return Some("недопустимое имя интерфейса");
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Some("в имени интерфейса допустимы латинские буквы, цифры и знаки «-», «_», «.»");
    }
    None
}

/// Почему подсеть нельзя считать подсетью устройств; `None` — подсеть годится.
pub fn lan_subnet_problem(net: &Cidr) -> Option<String> {
    if !net.is_ipv4() {
        return Some(format!("{net}: поддерживается только IPv4"));
    }
    if !LAN_PREFIXES.contains(&net.prefix()) {
        return Some(format!(
            "{net}: длина префикса подсети устройств должна быть от {} до {}",
            LAN_PREFIXES.start(),
            LAN_PREFIXES.end()
        ));
    }
    None
}

impl Lan {
    fn validate(&self) -> Result<()> {
        if let Some(problem) = interface_name_problem(&self.interface) {
            bail!("{problem}");
        }
        if self.subnets.is_empty() {
            bail!("для локальной сети не задано ни одной подсети устройств");
        }
        if self.subnets.len() > MAX_LAN_SUBNETS {
            bail!("подсетей устройств больше {MAX_LAN_SUBNETS}");
        }
        if let Some(problem) = self.subnets.iter().find_map(lan_subnet_problem) {
            bail!("{problem}");
        }
        Ok(())
    }
}

/// Всё, что нужно правилам перехвата. Значения по умолчанию — константы крейта.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    /// Порт прозрачного inbound xray.
    pub tproxy_port: u16,
    /// Метка сокетов xray и демона (`sockopt.mark` в xray, `SO_MARK` в демоне).
    pub own_mark: u32,
    pub intercept_mark: u32,
    pub route_table: u32,
    pub rule_priority: u32,
    /// Назначения, которые идут мимо перехвата и которые kill switch выпускает.
    pub bypass: Vec<Cidr>,
    pub kill_switch: bool,
    /// Перехватывать и IPv6. Если выключено, исходящий IPv6 запрещён.
    pub intercept_ipv6: bool,
    /// Перехватывать ещё и трафик устройств локальной сети, который идёт через хост.
    pub lan: Option<Lan>,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            tproxy_port: DEFAULT_TPROXY_PORT,
            own_mark: DEFAULT_OWN_MARK,
            intercept_mark: DEFAULT_INTERCEPT_MARK,
            route_table: DEFAULT_ROUTE_TABLE,
            rule_priority: DEFAULT_RULE_PRIORITY,
            bypass: DEFAULT_BYPASS.to_vec(),
            kill_switch: false,
            intercept_ipv6: false,
            lan: None,
        }
    }
}

impl Rules {
    /// Приоритет запасного blackhole-правила: сразу после правила перехвата.
    pub fn blackhole_priority(&self) -> u32 {
        self.rule_priority.saturating_add(1)
    }

    pub fn validate(&self) -> Result<()> {
        if self.tproxy_port == 0 {
            bail!("порт прозрачного inbound xray не может быть нулём");
        }
        if self.own_mark == 0 || self.intercept_mark == 0 {
            bail!("метки не могут быть нулевыми: нулевая метка у любого непомеченного пакета");
        }
        if self.own_mark == self.intercept_mark {
            bail!("метка собственного трафика и метка перехвата должны различаться");
        }
        if RESERVED_TABLES.contains(&self.route_table) {
            bail!(
                "таблица маршрутизации {} зарезервирована системой",
                self.route_table
            );
        }
        if !(1..=MAX_RULE_PRIORITY).contains(&self.rule_priority) {
            bail!(
                "приоритет правила маршрутизации должен быть от 1 до {MAX_RULE_PRIORITY}: \
                 правило перехвата и следующее за ним blackhole-правило должны стоять раньше \
                 Tailscale ({TAILSCALE_RULE_PRIORITY}) и main (32766)"
            );
        }
        if self.bypass.len() > MAX_BYPASS {
            bail!("в списке сетей мимо перехвата больше {MAX_BYPASS} записей");
        }
        if let Some(net) = self.bypass.iter().find(|net| net.prefix() == 0) {
            bail!("сеть {net} отключила бы перехват целиком");
        }
        if let Some(lan) = &self.lan {
            if self.intercept_ipv6 {
                bail!("перехват IPv6 устройств локальной сети не поддерживается");
            }
            lan.validate()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_do_not_collide() {
        let rules = Rules::default();
        rules.validate().unwrap();
        assert_ne!(rules.own_mark, rules.intercept_mark);
        let fallback = DEFAULT_BLACKHOLE_PRIORITY;
        assert_eq!(fallback, rules.rule_priority + 1);
        assert_eq!(rules.blackhole_priority(), fallback);
        assert!(rules.rule_priority < fallback);
        assert!(
            fallback < 5200,
            "оба правила должны быть раньше Tailscale (5200)"
        );
        assert!(fallback < 32766, "blackhole должен быть выше main");
        assert_ne!(fallback, 32765, "32765 занимает wg-quick");
        assert_eq!(rules.bypass.len(), 7);
        assert!(!rules.kill_switch);
        assert!(!rules.intercept_ipv6);
        for mark in [rules.own_mark, rules.intercept_mark] {
            assert_eq!(
                mark & 0xffff,
                0,
                "младшие 16 бит заняты другими программами"
            );
        }
    }

    #[test]
    fn rejects_dangerous_values() {
        let broken = |change: fn(&mut Rules)| {
            let mut rules = Rules::default();
            change(&mut rules);
            rules.validate().unwrap_err().to_string()
        };
        assert!(broken(|r| r.tproxy_port = 0).contains("порт"));
        assert!(broken(|r| r.own_mark = 0).contains("метки"));
        assert!(broken(|r| r.intercept_mark = 0).contains("метки"));
        assert!(broken(|r| r.intercept_mark = r.own_mark).contains("различаться"));
        assert!(broken(|r| r.route_table = 254).contains("зарезервирована"));
        assert!(broken(|r| r.route_table = 0).contains("зарезервирована"));
        assert!(broken(|r| r.rule_priority = 0).contains("приоритет"));
        assert!(broken(|r| r.rule_priority = 5199).contains("приоритет"));
        assert!(broken(|r| r.rule_priority = 5200).contains("приоритет"));
        assert!(broken(|r| r.rule_priority = 32766).contains("приоритет"));
        let max = Rules {
            rule_priority: MAX_RULE_PRIORITY,
            ..Rules::default()
        };
        max.validate().unwrap();
        assert_eq!(max.blackhole_priority(), 5199);
        assert!(broken(|r| r.bypass = vec![Cidr::v4(0, 0, 0, 0, 0)]).contains("целиком"));
        assert!(broken(|r| r.bypass = vec![Cidr::v4(10, 0, 0, 0, 8); 1025]).contains("больше"));
    }

    fn lan(interface: &str, subnets: &[&str]) -> Lan {
        Lan {
            interface: interface.to_owned(),
            subnets: subnets.iter().map(|net| net.parse().unwrap()).collect(),
        }
    }

    #[test]
    fn a_sensible_lan_is_accepted() {
        let rules = Rules {
            lan: Some(lan("br-lan.10", &["192.168.1.0/24", "10.8.0.0/16"])),
            ..Rules::default()
        };
        rules.validate().unwrap();
    }

    #[test]
    fn dangerous_lan_settings_are_refused() {
        let broken = |lan: Lan| {
            Rules {
                lan: Some(lan),
                ..Rules::default()
            }
            .validate()
            .unwrap_err()
            .to_string()
        };
        assert!(broken(lan("", &["10.0.0.0/24"])).contains("пустым"));
        assert!(broken(lan("abcdefghijklmnop", &["10.0.0.0/24"])).contains("15"));
        assert!(broken(lan("eth0\" drop; #", &["10.0.0.0/24"])).contains("допустимы"));
        assert!(broken(lan("eth 0", &["10.0.0.0/24"])).contains("допустимы"));
        assert!(broken(lan("..", &["10.0.0.0/24"])).contains("недопустимое"));
        assert!(broken(lan("eth0", &[])).contains("ни одной"));
        assert!(broken(lan("eth0", &["fd00::/64"])).contains("IPv4"));
        assert!(broken(lan("eth0", &["0.0.0.0/0"])).contains("от 8 до 31"));
        assert!(broken(lan("eth0", &["10.0.0.5/32"])).contains("от 8 до 31"));
        assert!(broken(lan("eth0", &["64.0.0.0/4"])).contains("от 8 до 31"));

        let too_many = vec!["10.0.0.0/24"; MAX_LAN_SUBNETS + 1];
        assert!(broken(lan("eth0", &too_many)).contains("больше"));

        let both = Rules {
            lan: Some(lan("eth0", &["10.0.0.0/24"])),
            intercept_ipv6: true,
            ..Rules::default()
        };
        assert!(both.validate().unwrap_err().to_string().contains("IPv6"));
    }
}
