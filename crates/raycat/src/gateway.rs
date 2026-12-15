//! Режим шлюза: проверки при старте, правила перехвата и слежение за ними.

use std::fs;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use raycat_config::Config;
use raycat_netfilter::Rules;

use crate::log::{Latch, Level, debug, error, info, warn};
use crate::plan;

/// Как часто проверяется, что таблица и правило маршрутизации на месте.
pub(crate) const GUARD_INTERVAL: Duration = Duration::from_secs(30);
/// Как часто пересчитывается автоматически выбранная локальная сеть: адрес
/// интерфейса и подсети могут смениться (DHCP, новая сеть), а правила должны
/// соответствовать. Чаще, чем раз в это время, `ip addr` не дёргаем.
pub(crate) const LAN_REFRESH_INTERVAL: Duration = Duration::from_secs(300);

const CAP_NET_ADMIN: u32 = 12;
const IP_FORWARD: &str = "/proc/sys/net/ipv4/ip_forward";

/// Проверки, после которых правила можно ставить: нужная привилегия и отсутствие
/// утечки DNS встроенного резолвера Docker.
pub(crate) fn preflight() -> Result<()> {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    if has_capability(&status, CAP_NET_ADMIN) == Some(false) {
        bail!(
            "режиму шлюза нужна привилегия CAP_NET_ADMIN (Docker compose: `cap_add: [NET_ADMIN]`, \
             docker run: `--cap-add NET_ADMIN`, systemd: `AmbientCapabilities=CAP_NET_ADMIN`)"
        );
    }
    if let Some(message) = raycat_netfilter::dns_leak() {
        bail!("{message}");
    }
    Ok(())
}

/// Есть ли привилегия `bit` среди действующих (`CapEff` в `/proc/self/status`);
/// `None`, если строку разобрать не удалось.
fn has_capability(status: &str, bit: u32) -> Option<bool> {
    let caps = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())?;
    Some(caps & (1 << bit) != 0)
}

pub(crate) fn install(rules: &Rules, deadline: Instant) -> Result<()> {
    raycat_netfilter::install_until(rules, deadline)
        .context("не удалось поставить правила перехвата")?;
    info!(
        "правила перехвата установлены, kill switch {}",
        if rules.kill_switch {
            "включён"
        } else {
            "выключен"
        }
    );
    if let Some(lan) = &rules.lan {
        info!("{}", plan::describe_lan(lan));
        if raycat_netfilter::has_default_route(&lan.interface) {
            warn!(
                "интерфейс локальной сети {} несёт маршрут по умолчанию: на хосте с несколькими \
                 сетями задайте lan_interface явно, иначе устройства могут остаться без перехвата",
                lan.interface
            );
        }
        let forwarding = fs::read_to_string(IP_FORWARD).unwrap_or_default();
        if !rules.kill_switch && forwarding_enabled(&forwarding) {
            warn!(
                "на хосте включена пересылка пакетов (ip_forward), а kill switch выключен: \
                 ICMP и другие не tcp/udp пакеты устройств уходят наружу напрямую"
            );
        }
    }
    Ok(())
}

/// Заменяет действующие правила новыми без окна, в котором трафик идёт мимо kill switch.
/// Если новые не встали, старые остаются, и это ошибка.
pub(crate) fn replace(old: &Rules, new: &Rules, deadline: Instant) -> Result<()> {
    let warnings = raycat_netfilter::replace_until(old, new, deadline)
        .context("правила перехвата не заменены, прежние остаются")?;
    for text in warnings {
        warn!("старые маршруты перехвата не сняты: {text}");
    }
    info!("правила перехвата обновлены");
    Ok(())
}

fn forwarding_enabled(text: &str) -> bool {
    text.trim() == "1"
}

/// Пересчитывает автоматическую локальную сеть и заменяет правила, если интерфейс
/// или подсети изменились. Явно заданные `lan_interface`/`lan_subnets` не меняются:
/// результат совпадает с текущими правилами. Ошибка не отменяет проверку правил.
pub(crate) fn refresh_lan(
    config: &Config,
    current: &Rules,
    deadline: Instant,
) -> Result<Option<Rules>> {
    let next = refresh_rules(
        current,
        || plan::gateway_rules_until(config, deadline),
        |before, after| replace(before, after, deadline),
    )?;
    if let Some(lan) = next.as_ref().and_then(|rules| rules.lan.as_ref()) {
        info!("локальная сеть изменилась: {}", plan::describe_lan(lan));
    }
    Ok(next)
}

/// Чистая часть [`refresh_lan`]: определить новые правила, сравнить и применить.
/// Вынесена, чтобы проверять замену без `nft`/`ip`.
fn refresh_rules<D, A>(current: &Rules, detect: D, apply: A) -> Result<Option<Rules>>
where
    D: FnOnce() -> Result<Option<Rules>>,
    A: FnOnce(&Rules, &Rules) -> Result<()>,
{
    let Some(next) = detect()? else {
        return Ok(None);
    };
    if next == *current {
        return Ok(None);
    }
    apply(current, &next)?;
    Ok(Some(next))
}

/// Снимает правила при штатной остановке.
pub(crate) fn remove(rules: &Rules, deadline: Instant) -> Result<()> {
    match raycat_netfilter::remove_until(rules, deadline) {
        Ok(()) => {
            info!("правила перехвата сняты");
            Ok(())
        }
        Err(error) => {
            error!("{error:#}");
            Err(error)
        }
    }
}

/// Возвращает правила, если их кто-то сбросил: kill switch держится на правиле
/// маршрутизации и содержимом таблицы nftables, а `docker restart` и сторонние
/// инструменты сбрасывают их. Пока восстановить не получается, о потере пишется
/// один раз, а не при каждой проверке.
pub(crate) fn guard(rules: &Rules, lost: &mut Latch, deadline: Instant) {
    if raycat_netfilter::is_installed_until(rules, deadline) {
        lost.clear();
        return;
    }
    let first = lost.level("правила перехвата пропали") == Level::Warn;
    if first {
        warn!(
            "правила перехвата пропали (таблица nftables, её правила или маршрутизация), ставлю заново"
        );
    }
    match raycat_netfilter::install_until(rules, deadline) {
        Ok(()) => {
            lost.clear();
            info!("правила перехвата восстановлены");
        }
        Err(error) if first => error!("не удалось восстановить правила перехвата: {error:#}"),
        Err(error) => debug!("не удалось восстановить правила перехвата: {error:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = "Name:\traycat\nCapInh:\t0000000000000000\nCapPrm:\t00000000a80425fb\nCapEff:\t00000000a80425fb\nCapBnd:\t00000000a80425fb\n";

    #[test]
    fn docker_default_capabilities_lack_net_admin() {
        assert_eq!(has_capability(STATUS, CAP_NET_ADMIN), Some(false));
        // CAP_NET_RAW (13) в наборе Docker по умолчанию есть.
        assert_eq!(has_capability(STATUS, 13), Some(true));
    }

    #[test]
    fn net_admin_is_found_when_granted() {
        let granted = "CapEff:\t00000000a80435fb\n";
        assert_eq!(has_capability(granted, CAP_NET_ADMIN), Some(true));
        let root = "CapEff:\t000001ffffffffff\n";
        assert_eq!(has_capability(root, CAP_NET_ADMIN), Some(true));
    }

    #[test]
    fn forwarding_is_read_from_the_sysctl_value() {
        assert!(forwarding_enabled("1\n"));
        assert!(!forwarding_enabled("0\n"));
        assert!(!forwarding_enabled(""));
    }

    #[test]
    fn unreadable_status_is_not_a_verdict() {
        assert_eq!(has_capability("", CAP_NET_ADMIN), None);
        assert_eq!(has_capability("CapEff:\tzzz\n", CAP_NET_ADMIN), None);
    }

    fn lan_rules(subnet: &str) -> Rules {
        Rules {
            lan: Some(raycat_netfilter::Lan {
                interface: "eth1".to_owned(),
                subnets: vec![subnet.parse().expect("подсеть")],
            }),
            ..Rules::default()
        }
    }

    #[test]
    fn a_changed_auto_lan_replaces_the_rules() {
        let old = lan_rules("10.77.0.0/24");
        let new = lan_rules("10.78.0.0/24");
        let mut replaced = false;
        let next = refresh_rules(
            &old,
            || Ok(Some(new.clone())),
            |before, after| {
                assert_eq!(before, &old);
                assert_eq!(after, &new);
                replaced = true;
                Ok(())
            },
        )
        .expect("замена правил");
        assert!(replaced);
        assert_eq!(next, Some(new));
    }

    #[test]
    fn an_unchanged_lan_does_not_touch_the_rules() {
        let rules = lan_rules("10.77.0.0/24");
        let next = refresh_rules(
            &rules,
            || Ok(Some(rules.clone())),
            |_, _| panic!("замена не должна вызываться"),
        )
        .expect("сравнение правил");
        assert_eq!(next, None);
    }

    #[test]
    fn a_failed_detection_keeps_the_current_rules() {
        let rules = lan_rules("10.77.0.0/24");
        let error = refresh_rules(
            &rules,
            || Err(anyhow::anyhow!("интерфейс пропал")),
            |_, _| panic!("замена не должна вызываться"),
        )
        .expect_err("ошибка определения");
        assert!(error.to_string().contains("интерфейс пропал"));
    }
}
