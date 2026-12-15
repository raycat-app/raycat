use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Instant;

use anyhow::{Result, anyhow, bail};

use crate::cidr::{Cidr, normalize};
use crate::exec::{Executor, OPERATION_TIMEOUT, System, Until};
use crate::rules::{Lan, interface_name_problem, lan_subnet_problem};

const ROUTES: &str = "/proc/net/route";
const DEVICES: &str = "/proc/net/dev";
const MAX_PROC_FILE: u64 = 256 * 1024;
const RTF_UP: u32 = 1;

/// Частные сети, по которым узнаётся интерфейс локальной сети. CGNAT тоже считается:
/// домашние и офисные сети иногда живут за операторским NAT.
const PRIVATE: [Cidr; 4] = [
    Cidr::v4(10, 0, 0, 0, 8),
    Cidr::v4(100, 64, 0, 0, 10),
    Cidr::v4(172, 16, 0, 0, 12),
    Cidr::v4(192, 168, 0, 0, 16),
];

/// Интерфейс и подсети устройств локальной сети. Что не задано, определяется по
/// системе: интерфейс — среди частных адресов без маршрута по умолчанию, подсети —
/// по адресам интерфейса.
pub fn resolve_lan(interface: Option<&str>, subnets: &[Cidr]) -> Result<Lan> {
    resolve_lan_until(interface, subnets, Instant::now() + OPERATION_TIMEOUT)
}

/// [`resolve_lan`] с общим дедлайном операции: `ip` не переживёт срок.
pub fn resolve_lan_until(
    interface: Option<&str>,
    subnets: &[Cidr],
    deadline: Instant,
) -> Result<Lan> {
    let exec = Until::new(&System, deadline);
    resolve_with(
        &exec,
        interface,
        subnets,
        &read_proc(ROUTES),
        &read_proc(DEVICES),
    )
}

/// Несёт ли интерфейс маршрут IPv4 по умолчанию. Если да, `lan = true` без явного
/// `lan_interface` на многопортовом хосте может отдать WAN вместо локальной сети.
pub fn has_default_route(interface: &str) -> bool {
    default_interfaces(&read_proc(ROUTES))
        .iter()
        .any(|name| name == interface)
}

fn read_proc(path: &str) -> String {
    let mut text = String::new();
    if let Ok(file) = File::open(path) {
        let _ = file.take(MAX_PROC_FILE).read_to_string(&mut text);
    }
    text
}

fn resolve_with(
    exec: &dyn Executor,
    interface: Option<&str>,
    subnets: &[Cidr],
    routes: &str,
    devices: &str,
) -> Result<Lan> {
    let (interface, detected) = if let Some(name) = interface {
        (name.to_owned(), None)
    } else {
        let (name, detected) = auto_interface(exec, routes, devices)?;
        (name, Some(detected))
    };
    if let Some(problem) = interface_name_problem(&interface) {
        bail!("интерфейс «{interface}»: {problem}");
    }
    if !device_names(devices).any(|name| name == interface) {
        bail!("сетевого интерфейса «{interface}» нет в системе (список: `ip link`)");
    }
    let subnets = if subnets.is_empty() {
        match detected {
            Some(detected) => detected,
            None => interface_subnets(exec, &interface)?,
        }
    } else {
        subnets.to_vec()
    };
    Ok(Lan { interface, subnets })
}

/// Автоматический интерфейс локальной сети: ровно один интерфейс с частным IPv4.
/// Если частных интерфейсов несколько (например, LAN и Docker, даже когда один
/// из них несёт маршрут по умолчанию), выбор не молчит, а требует `lan_interface`:
/// иначе устройства легко отправить не через тот интерфейс.
fn auto_interface(exec: &dyn Executor, routes: &str, devices: &str) -> Result<(String, Vec<Cidr>)> {
    let output = exec.run("ip", &["-4", "-o", "addr", "show"], None)?;
    if !output.success {
        bail!(
            "не удалось определить интерфейс локальной сети: `ip -4 -o addr show`: {}",
            output.stderr
        );
    }
    let known: Vec<&str> = device_names(devices).collect();
    let candidates: Vec<(String, Vec<Cidr>)> = interface_listing(&output.stdout)
        .into_iter()
        .filter(|(name, _)| name != "lo" && known.contains(&name.as_str()))
        .filter(|(_, nets)| nets.iter().any(is_private))
        .collect();
    let defaults = default_interfaces(routes);
    let chosen = match candidates.as_slice() {
        [] => None,
        [only] => Some(only),
        _ => return Err(several_interfaces(&candidates, &defaults)),
    };
    let Some((interface, nets)) = chosen else {
        bail!(
            "не удалось определить интерфейс локальной сети: нет интерфейса с частным \
             адресом IPv4. Задайте lan_interface"
        );
    };
    Ok((interface.clone(), nets.clone()))
}

fn several_interfaces(candidates: &[(String, Vec<Cidr>)], defaults: &[String]) -> anyhow::Error {
    let names: Vec<&str> = candidates.iter().map(|(name, _)| name.as_str()).collect();
    let with_default: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| defaults.iter().any(|default| default == name))
        .collect();
    let note = if with_default.is_empty() {
        String::new()
    } else {
        format!(
            "; маршрут по умолчанию несут: {} — автоматически выбирать из них нельзя",
            with_default.join(", ")
        )
    };
    anyhow!(
        "несколько интерфейсов с частным адресом IPv4 ({}): задайте lan_interface явно, \
         иначе устройства могут уйти не через тот интерфейс{note}",
        names.join(", ")
    )
}

fn is_private(net: &Cidr) -> bool {
    PRIVATE.iter().any(|private| private.contains(net))
}

/// Интерфейсы с активными маршрутами IPv4 по умолчанию (любая метрика).
fn default_interfaces(routes: &str) -> Vec<String> {
    let mut names: Vec<String> = routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [name, destination, _, flags, _, _, _, mask, ..] = fields.as_slice() else {
                return None;
            };
            let up = u32::from_str_radix(flags, 16).ok()? & RTF_UP != 0;
            let default = *destination == "00000000" && *mask == "00000000";
            (up && default).then(|| (*name).to_owned())
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

fn device_names(devices: &str) -> impl Iterator<Item = &str> {
    devices
        .lines()
        .skip(2)
        .filter_map(|line| line.split_once(':').map(|(name, _)| name.trim()))
}

fn interface_subnets(exec: &dyn Executor, interface: &str) -> Result<Vec<Cidr>> {
    let output = exec.run("ip", &["-4", "-o", "addr", "show", "dev", interface], None)?;
    if !output.success {
        bail!(
            "не удалось узнать адреса интерфейса «{interface}»: {}",
            output.stderr
        );
    }
    let subnets = parse_subnets(&output.stdout);
    if subnets.is_empty() {
        bail!(
            "у интерфейса «{interface}» нет подходящего адреса IPv4: задайте подсети \
             устройств (lan_subnets)"
        );
    }
    Ok(subnets)
}

/// Подсети из вывода `ip -4 -o addr show`: глобальные адреса, кроме одиночных
/// (`/32`, точка-точка) и слишком крупных сетей.
fn parse_subnets(listing: &str) -> Vec<Cidr> {
    normalize(
        interface_listing(listing)
            .into_iter()
            .flat_map(|(_, nets)| nets),
    )
}

/// Интерфейсы и их подсети из `ip -4 -o addr show`. Порядок — как в выводе `ip`;
/// повторы адресов одного интерфейса схлопываются.
fn interface_listing(listing: &str) -> Vec<(String, Vec<Cidr>)> {
    let mut interfaces: Vec<(String, Vec<Cidr>)> = Vec::new();
    for line in listing.lines() {
        let mut words = line.split_whitespace();
        let Some(first) = words.next() else {
            continue;
        };
        // `ip -o` печатает «2: eth0 …»; без индекса имя идёт первым.
        let name = match first.strip_suffix(':') {
            Some(index) if index.parse::<u32>().is_ok() => words.next(),
            _ => Some(first),
        };
        let Some(name) = name else {
            continue;
        };
        let nets = subnets_in_line(line);
        if nets.is_empty() {
            continue;
        }
        if let Some((_, known)) = interfaces.iter_mut().find(|(known, _)| known == name) {
            known.extend(nets);
        } else {
            interfaces.push((name.to_owned(), nets));
        }
    }
    for (_, nets) in &mut interfaces {
        *nets = normalize(nets.iter().copied());
    }
    interfaces
}

fn subnets_in_line(line: &str) -> Vec<Cidr> {
    let mut tokens = line.split_whitespace();
    let mut address = None;
    let mut scope = None;
    while let Some(token) = tokens.next() {
        match token {
            "inet" => address = tokens.next(),
            "scope" => scope = tokens.next(),
            _ => {}
        }
    }
    if scope != Some("global") {
        return Vec::new();
    }
    let Some((addr, prefix)) = address.and_then(|text| text.split_once('/')) else {
        return Vec::new();
    };
    let (Ok(addr), Ok(prefix)) = (addr.parse::<Ipv4Addr>(), prefix.parse::<u8>()) else {
        return Vec::new();
    };
    match Cidr::containing(IpAddr::V4(addr), prefix) {
        Ok(net) if lan_subnet_problem(&net).is_none() => vec![net],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Output;

    const ROUTES: &str = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
        wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
        eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
        eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
        docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n";

    const DEVICES: &str = "Inter-|   Receive                                                |  Transmit\n \
         face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    \
         lo: 1000 10 0 0 0 0 0 0 1000 10 0 0 0 0 0 0\n  \
         eth0: 5000 50 0 0 0 0 0 0 5000 50 0 0 0 0 0 0\n\
         br-lan.10: 5000 50 0 0 0 0 0 0 5000 50 0 0 0 0 0 0\n";

    const ADDRESSES: &str = "2: eth0    inet 192.168.1.10/24 brd 192.168.1.255 scope global dynamic eth0\\       valid_lft 86000sec preferred_lft 86000sec\n\
        2: eth0    inet 10.20.30.4/16 brd 10.20.255.255 scope global secondary eth0\\       valid_lft forever preferred_lft forever\n\
        2: eth0    inet 169.254.3.4/16 brd 169.254.255.255 scope link eth0\\       valid_lft forever preferred_lft forever\n\
        2: eth0    inet 10.99.0.9/32 scope global eth0\\       valid_lft forever preferred_lft forever\n";

    const MULTI_DEVICES: &str = "Inter-|   Receive                                                |  Transmit\n \
         face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    \
         lo: 1000 10 0 0 0 0 0 0 1000 10 0 0 0 0 0 0\n  \
         wan0: 5000 50 0 0 0 0 0 0 5000 50 0 0 0 0 0 0\n  \
         lan0: 5000 50 0 0 0 0 0 0 5000 50 0 0 0 0 0 0\n  \
         docker0: 5000 50 0 0 0 0 0 0 5000 50 0 0 0 0 0 0\n";

    const MULTI_ROUTES: &str = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
        wan0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
        wan0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
        lan0\t0002A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n";

    const MULTI_ADDRESSES: &str = "2: wan0    inet 198.51.100.2/24 brd 198.51.100.255 scope global wan0\\       valid_lft forever preferred_lft forever\n\
        3: lan0    inet 192.168.10.1/24 brd 192.168.10.255 scope global lan0\\       valid_lft forever preferred_lft forever\n";

    struct Fake(Output);

    impl Executor for Fake {
        fn run(&self, _: &str, _: &[&str], _: Option<&str>) -> Result<Output> {
            Ok(self.0.clone())
        }
    }

    fn listing(stdout: &str) -> Fake {
        Fake(Output {
            success: true,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    #[test]
    fn default_routes_are_collected_for_every_interface() {
        assert_eq!(default_interfaces(ROUTES), ["eth0", "wlan0"]);
    }

    #[test]
    fn no_or_down_default_route_is_not_a_default_interface() {
        let only_local = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
            eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
        assert_eq!(default_interfaces(only_local), Vec::<String>::new());
        assert_eq!(default_interfaces(""), Vec::<String>::new());
        let down = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
            eth0\t00000000\t0101A8C0\t0002\t0\t0\t100\t00000000\t0\t0\t0\n";
        assert_eq!(default_interfaces(down), Vec::<String>::new());
    }

    #[test]
    fn device_names_come_from_the_second_header_line_on() {
        let names: Vec<&str> = device_names(DEVICES).collect();
        assert_eq!(names, ["lo", "eth0", "br-lan.10"]);
    }

    #[test]
    fn subnets_come_from_global_addresses_only() {
        let nets = parse_subnets(ADDRESSES);
        let text: Vec<String> = nets.iter().map(ToString::to_string).collect();
        assert_eq!(text, ["10.20.0.0/16", "192.168.1.0/24"]);
    }

    #[test]
    fn everything_is_detected_when_nothing_is_given() {
        let fake = listing(ADDRESSES);
        let lan = resolve_with(&fake, None, &[], ROUTES, DEVICES).unwrap();
        assert_eq!(lan.interface, "eth0");
        assert_eq!(lan.subnets.len(), 2);
    }

    #[test]
    fn a_private_interface_without_default_route_wins_over_wan() {
        let fake = listing(MULTI_ADDRESSES);
        let lan = resolve_with(&fake, None, &[], MULTI_ROUTES, MULTI_DEVICES).unwrap();
        assert_eq!(lan.interface, "lan0");
        assert_eq!(
            lan.subnets,
            vec!["192.168.10.0/24".parse::<Cidr>().unwrap()]
        );
    }

    #[test]
    fn several_private_candidates_require_an_explicit_interface() {
        let addresses = format!(
            "{MULTI_ADDRESSES}4: docker0    inet 172.17.0.1/16 brd 172.17.255.255 scope global docker0\n"
        );
        let error = resolve_with(
            &listing(addresses.as_str()),
            None,
            &[],
            MULTI_ROUTES,
            MULTI_DEVICES,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("lan_interface"), "{error}");
        assert!(
            error.contains("lan0") && error.contains("docker0"),
            "{error}"
        );
    }

    #[test]
    fn a_default_route_private_interface_is_not_silently_replaced_by_docker() {
        let addresses = "2: eth0    inet 192.168.1.10/24 brd 192.168.1.255 scope global eth0\n\
             3: docker0 inet 172.17.0.1/16 brd 172.17.255.255 scope global docker0\n";
        let devices = "Inter-|   Receive |  Transmit\n \
             face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n \
             lo: 1 1 0 0 0 0 0 0 1 1 0 0 0 0 0 0\n \
             eth0: 1 1 0 0 0 0 0 0 1 1 0 0 0 0 0 0\n \
             docker0: 1 1 0 0 0 0 0 0 1 1 0 0 0 0 0 0\n";
        let error = resolve_with(&listing(addresses), None, &[], ROUTES, devices)
            .unwrap_err()
            .to_string();
        assert!(error.contains("lan_interface"), "{error}");
        assert!(
            error.contains("eth0") && error.contains("docker0"),
            "{error}"
        );
        assert!(error.contains("маршрут по умолчанию"), "{error}");
    }

    #[test]
    fn auto_detection_never_falls_back_to_a_public_wan_interface() {
        let only_wan = "2: wan0    inet 198.51.100.2/24 brd 198.51.100.255 scope global wan0\n";
        let error = resolve_with(&listing(only_wan), None, &[], MULTI_ROUTES, MULTI_DEVICES)
            .unwrap_err()
            .to_string();
        assert!(error.contains("lan_interface"), "{error}");
    }

    #[test]
    fn an_explicit_interface_still_works_on_a_multi_nic_host() {
        let fake = listing(MULTI_ADDRESSES);
        let given = vec!["198.51.100.0/24".parse::<Cidr>().unwrap()];
        let lan = resolve_with(&fake, Some("wan0"), &given, MULTI_ROUTES, MULTI_DEVICES).unwrap();
        assert_eq!(lan.interface, "wan0");
        assert_eq!(lan.subnets, given);
    }

    #[test]
    fn given_values_win_and_skip_the_address_lookup() {
        let fake = Fake(Output {
            success: false,
            stdout: String::new(),
            stderr: "не должно вызываться".to_owned(),
        });
        let given: Vec<Cidr> = vec!["10.77.0.0/24".parse().unwrap()];
        let lan = resolve_with(&fake, Some("br-lan.10"), &given, "", DEVICES).unwrap();
        assert_eq!(lan.interface, "br-lan.10");
        assert_eq!(lan.subnets, given);
    }

    #[test]
    fn problems_are_explained_in_russian() {
        let ok = listing(ADDRESSES);
        // Единственный частный интерфейс годится и без маршрута по умолчанию.
        let lan = resolve_with(&ok, None, &[], "", DEVICES).unwrap();
        assert_eq!(lan.interface, "eth0");

        let empty_routes = listing("");
        let error = resolve_with(&empty_routes, None, &[], "", DEVICES)
            .unwrap_err()
            .to_string();
        assert!(error.contains("lan_interface"), "{error}");

        let error = resolve_with(&ok, Some("eth9"), &[], ROUTES, DEVICES).unwrap_err();
        assert!(error.to_string().contains("нет в системе"), "{error}");

        let error = resolve_with(&ok, Some("eth0\" drop"), &[], ROUTES, DEVICES).unwrap_err();
        assert!(error.to_string().contains("допустимы"), "{error}");

        let empty = listing("");
        let error = resolve_with(&empty, Some("eth0"), &[], ROUTES, DEVICES).unwrap_err();
        assert!(error.to_string().contains("lan_subnets"), "{error}");

        let broken = Fake(Output {
            success: false,
            stdout: String::new(),
            stderr: "Device does not exist".to_owned(),
        });
        let error = resolve_with(&broken, Some("eth0"), &[], ROUTES, DEVICES).unwrap_err();
        assert!(
            error.to_string().contains("Device does not exist"),
            "{error}"
        );
    }
}
