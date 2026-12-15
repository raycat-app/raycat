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

/// Операции с правилами перехвата; подменяются в тестах, чтобы проверять
/// восстановление и замену без `nft`/`ip` и без root.
trait Ops {
    fn install(&self, rules: &Rules, deadline: Instant) -> Result<()>;
    fn replace(&self, old: &Rules, new: &Rules, deadline: Instant) -> Result<Vec<String>>;
    fn remove(&self, rules: &Rules, deadline: Instant) -> Result<()>;
    fn is_installed(&self, rules: &Rules, deadline: Instant) -> bool;
}

struct SystemOps;

impl Ops for SystemOps {
    fn install(&self, rules: &Rules, deadline: Instant) -> Result<()> {
        raycat_netfilter::install_until(rules, deadline)
    }

    fn replace(&self, old: &Rules, new: &Rules, deadline: Instant) -> Result<Vec<String>> {
        raycat_netfilter::replace_until(old, new, deadline)
    }

    fn remove(&self, rules: &Rules, deadline: Instant) -> Result<()> {
        raycat_netfilter::remove_until(rules, deadline)
    }

    fn is_installed(&self, rules: &Rules, deadline: Instant) -> bool {
        raycat_netfilter::is_installed_until(rules, deadline)
    }
}

pub(crate) fn install(rules: &Rules, deadline: Instant) -> Result<()> {
    install_ops(&SystemOps, rules, deadline)
}

fn install_ops(ops: &impl Ops, rules: &Rules, deadline: Instant) -> Result<()> {
    ops.install(rules, deadline)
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
    replace_ops(&SystemOps, old, new, deadline)
}

fn replace_ops(ops: &impl Ops, old: &Rules, new: &Rules, deadline: Instant) -> Result<()> {
    let warnings = ops
        .replace(old, new, deadline)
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
    refresh_lan_ops(&SystemOps, current, deadline, || {
        plan::gateway_rules_until(config, deadline)
    })
}

fn refresh_lan_ops(
    ops: &impl Ops,
    current: &Rules,
    deadline: Instant,
    detect: impl FnOnce() -> Result<Option<Rules>>,
) -> Result<Option<Rules>> {
    let next = refresh_rules(current, detect, |before, after| {
        replace_ops(ops, before, after, deadline)
    })?;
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
    remove_ops(&SystemOps, rules, deadline)
}

fn remove_ops(ops: &impl Ops, rules: &Rules, deadline: Instant) -> Result<()> {
    match ops.remove(rules, deadline) {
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
    guard_ops(&SystemOps, rules, lost, deadline);
}

fn guard_ops(ops: &impl Ops, rules: &Rules, lost: &mut Latch, deadline: Instant) {
    if ops.is_installed(rules, deadline) {
        lost.clear();
        return;
    }
    let first = lost.level("правила перехвата пропали") == Level::Warn;
    if first {
        warn!(
            "правила перехвата пропали (таблица nftables, её правила или маршрутизация), ставлю заново"
        );
    }
    match ops.install(rules, deadline) {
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
    use raycat_config::Env;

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

    #[derive(Default)]
    struct FakeOps {
        calls: std::cell::RefCell<Vec<&'static str>>,
        installed: bool,
        install_error: Option<&'static str>,
        replace_error: Option<&'static str>,
        remove_error: Option<&'static str>,
        warnings: Vec<String>,
        replaced: std::cell::RefCell<Option<(Rules, Rules)>>,
    }

    impl FakeOps {
        fn calls(&self) -> Vec<&'static str> {
            self.calls.borrow().clone()
        }
    }

    impl Ops for FakeOps {
        fn install(&self, _rules: &Rules, _deadline: Instant) -> Result<()> {
            self.calls.borrow_mut().push("install");
            match self.install_error {
                Some(error) => Err(anyhow::anyhow!(error)),
                None => Ok(()),
            }
        }

        fn replace(&self, old: &Rules, new: &Rules, _deadline: Instant) -> Result<Vec<String>> {
            self.calls.borrow_mut().push("replace");
            *self.replaced.borrow_mut() = Some((old.clone(), new.clone()));
            match self.replace_error {
                Some(error) => Err(anyhow::anyhow!(error)),
                None => Ok(self.warnings.clone()),
            }
        }

        fn remove(&self, _rules: &Rules, _deadline: Instant) -> Result<()> {
            self.calls.borrow_mut().push("remove");
            match self.remove_error {
                Some(error) => Err(anyhow::anyhow!(error)),
                None => Ok(()),
            }
        }

        fn is_installed(&self, _rules: &Rules, _deadline: Instant) -> bool {
            self.calls.borrow_mut().push("is_installed");
            self.installed
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(1)
    }

    #[test]
    fn a_lost_nft_table_is_reinstalled_and_clears_the_latch() {
        let ops = FakeOps::default();
        let rules = lan_rules("10.77.0.0/24");
        let mut lost = Latch::default();
        assert_eq!(lost.level("правила перехвата пропали"), Level::Warn);

        guard_ops(&ops, &rules, &mut lost, deadline());

        assert_eq!(ops.calls(), ["is_installed", "install"]);
        // Успешное восстановление сбрасывает проблему: следующая потеря снова
        // станет предупреждением, а не молчаливым debug.
        assert_eq!(lost.level("правила перехвата пропали"), Level::Warn);
    }

    #[test]
    fn an_installed_table_is_not_reinstalled_and_clears_the_latch() {
        let ops = FakeOps {
            installed: true,
            ..FakeOps::default()
        };
        let mut lost = Latch::default();
        assert_eq!(lost.level("правила перехвата пропали"), Level::Warn);

        guard_ops(&ops, &Rules::default(), &mut lost, deadline());

        assert_eq!(ops.calls(), ["is_installed"]);
        assert_eq!(lost.level("правила перехвата пропали"), Level::Warn);
    }

    #[test]
    fn a_failed_restore_keeps_the_latch_and_is_retried_on_the_next_guard() {
        let ops = FakeOps {
            install_error: Some("nft: operation failed"),
            ..FakeOps::default()
        };
        let mut lost = Latch::default();
        guard_ops(&ops, &Rules::default(), &mut lost, deadline());
        let mut after_failure = lost.clone();
        assert_eq!(
            after_failure.level("правила перехвата пропали"),
            Level::Debug
        );
        guard_ops(&ops, &Rules::default(), &mut lost, deadline());
        assert_eq!(
            ops.calls(),
            ["is_installed", "install", "is_installed", "install"]
        );

        let recovered = FakeOps::default();
        guard_ops(&recovered, &Rules::default(), &mut lost, deadline());
        assert_eq!(lost.level("правила перехвата пропали"), Level::Warn);
    }

    #[test]
    fn installing_rules_reports_failures() {
        let broken = FakeOps {
            install_error: Some("нет прав"),
            ..FakeOps::default()
        };
        let error =
            install_ops(&broken, &Rules::default(), deadline()).expect_err("ошибка установки");
        let error = format!("{error:#}");
        assert!(error.contains("не удалось поставить"), "{error}");
        assert!(error.contains("нет прав"), "{error}");
        assert_eq!(broken.calls(), ["install"]);

        let ok = FakeOps::default();
        install_ops(&ok, &Rules::default(), deadline()).expect("установка");
        assert_eq!(ok.calls(), ["install"]);
    }

    #[test]
    fn replacing_rules_warns_about_leftover_routes_and_reports_failures() {
        let ok = FakeOps {
            warnings: vec!["старый маршрут".to_owned()],
            ..FakeOps::default()
        };
        replace_ops(
            &ok,
            &lan_rules("10.77.0.0/24"),
            &lan_rules("10.78.0.0/24"),
            deadline(),
        )
        .expect("замена");
        assert_eq!(ok.calls(), ["replace"]);

        let broken = FakeOps {
            replace_error: Some("nft не принял правила"),
            ..FakeOps::default()
        };
        let error = replace_ops(
            &broken,
            &lan_rules("10.77.0.0/24"),
            &lan_rules("10.78.0.0/24"),
            deadline(),
        )
        .expect_err("ошибка замены");
        assert!(
            error
                .to_string()
                .contains("правила перехвата не заменены, прежние остаются"),
            "{error}"
        );
    }

    #[test]
    fn removing_rules_propagates_failures() {
        let ok = FakeOps::default();
        remove_ops(&ok, &Rules::default(), deadline()).expect("снятие");
        assert_eq!(ok.calls(), ["remove"]);

        let broken = FakeOps {
            remove_error: Some("nft: permission denied"),
            ..FakeOps::default()
        };
        let error = remove_ops(&broken, &Rules::default(), deadline()).expect_err("ошибка снятия");
        assert!(
            format!("{error:#}").contains("permission denied"),
            "{error:#}"
        );
    }

    #[test]
    fn refresh_lan_replaces_rules_when_the_interface_or_subnet_changes() {
        let ops = FakeOps::default();
        let old = lan_rules("10.77.0.0/24");
        let mut new = lan_rules("10.78.0.0/24");
        if let Some(lan) = new.lan.as_mut() {
            lan.interface = "eth2".to_owned();
        }

        let next = refresh_lan_ops(&ops, &old, deadline(), || Ok(Some(new.clone())))
            .expect("пересчёт локальной сети");

        assert_eq!(next, Some(new.clone()));
        assert_eq!(ops.calls(), ["replace"]);
        let (before, after) = ops.replaced.borrow().clone().expect("замена вызвана");
        assert_eq!(before, old);
        assert_eq!(after, new);
    }

    #[test]
    fn refresh_lan_skips_replacement_when_detection_is_missing_or_unchanged() {
        let ops = FakeOps::default();
        let rules = lan_rules("10.77.0.0/24");
        assert_eq!(
            refresh_lan_ops(&ops, &rules, deadline(), || Ok(None)).unwrap(),
            None
        );
        assert_eq!(
            refresh_lan_ops(&ops, &rules, deadline(), || Ok(Some(rules.clone()))).unwrap(),
            None
        );
        assert_eq!(ops.calls(), Vec::<&str>::new());
    }

    #[test]
    fn refresh_lan_errors_from_ip_or_nft_keep_the_old_rules() {
        let ops = FakeOps::default();
        let rules = lan_rules("10.77.0.0/24");
        let detect_error = refresh_lan_ops(&ops, &rules, deadline(), || {
            Err(anyhow::anyhow!("ip: нет адреса"))
        })
        .expect_err("ошибка определения");
        assert!(detect_error.to_string().contains("ip: нет адреса"));
        assert_eq!(ops.calls(), Vec::<&str>::new());

        let broken = FakeOps {
            replace_error: Some("nft: syntax error"),
            ..FakeOps::default()
        };
        let replace_error = refresh_lan_ops(&broken, &rules, deadline(), || {
            Ok(Some(lan_rules("10.78.0.0/24")))
        })
        .expect_err("ошибка замены");
        assert!(format!("{replace_error:#}").contains("nft: syntax error"));
        assert_eq!(broken.calls(), ["replace"]);
    }

    fn gateway_config(extra: &str) -> Config {
        let text = format!(
            "[[subscription]]\nname = \"a\"\nurl = \"https://a.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\n\n[mode]\ntype = \"gateway\"\nkill_switch = true\nlan = true\n{extra}\n"
        );
        Config::from_toml_str(&text, &Env::new()).unwrap()
    }

    #[test]
    fn refresh_lan_with_real_rules_skips_nft_when_explicit_lan_did_not_change() {
        let config = gateway_config("lan_interface = \"lo\"\nlan_subnets = [\"10.77.0.0/24\"]\n");
        let current = plan::gateway_rules(&config)
            .expect("правила шлюза")
            .expect("режим шлюза");
        assert_eq!(
            current.lan.as_ref().map(|lan| lan.interface.as_str()),
            Some("lo")
        );

        let next = refresh_lan(&config, &current, deadline()).expect("пересчёт");
        assert_eq!(next, None);
    }

    #[test]
    fn refresh_lan_with_real_rules_reports_missing_interface_before_nft() {
        let config =
            gateway_config("lan_interface = \"rcnope0\"\nlan_subnets = [\"10.77.0.0/24\"]\n");
        let current = Rules::default();
        let error = refresh_lan(&config, &current, deadline()).expect_err("интерфейс пропал");
        let error = format!("{error:#}");
        assert!(error.contains("нет в системе"), "{error}");
    }
}
