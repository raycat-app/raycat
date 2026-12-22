<div align="center">

<picture>
  <source media="(prefers-color-scheme: light)" srcset="assets/logo-light.svg">
  <img src="assets/logo.svg" alt="raycat" width="200">
</picture>

# raycat

**VPN subscription manager for Linux servers**<br>
For selected containers, a whole server, or a home network.

[![Version](https://img.shields.io/github/v/release/raycat-app/raycat?include_prereleases&style=flat-square&label=version&color=2d333b)](https://github.com/raycat-app/raycat/releases)
[![Rust](https://img.shields.io/badge/Rust-1.88%2B-2d333b?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/Linux-x86__64%20·%20arm64%20·%20armv7-2d333b?style=flat-square&logo=linux&logoColor=white)](https://github.com/raycat-app/raycat/releases)
[![Docker](https://img.shields.io/badge/Docker-ghcr.io-2d333b?style=flat-square&logo=docker&logoColor=white)](https://github.com/raycat-app/raycat/pkgs/container/raycat)
[![License](https://img.shields.io/badge/license-MIT-2d333b?style=flat-square)](../LICENSE)

[Install](#install) · [Modes](#modes) · [Managing it](#managing-it) · [Settings](#settings) · [Support](#support) · [Русский](README.md)

[Report a bug](https://github.com/raycat-app/raycat/issues/new?template=bug.yml) · [Suggest an improvement](https://github.com/raycat-app/raycat/issues/new?template=feature.yml)

<br>

<img src="assets/tui.png" alt="raycat tui: overview" width="100%">

</div>

<br>

raycat gets a VPN subscription from a provider and keeps a tunnel running on a Linux server. Traffic from selected containers, the whole server, or home network devices goes through the VPN without configuring individual apps.

The subscription is fetched the same way Happ (Windows and Android) and INCY (Android and Desktop) do it, so raycat works with providers that only serve their own apps. The tunnel uses [Xray-core](https://github.com/XTLS/Xray-core). It supports backup subscriptions, automatic node selection on failure, speed-aware node selection, node masks, and direct access to Russian resources. If no nodes are available, the killswitch blocks traffic outside the VPN.

## Install

### Docker

Only containers connected to raycat go through the VPN. Other containers and the server itself keep working as before.

`raycat/config.toml`:

```toml
[[subscription]]
url = "https://…"       # subscription link
app = "happ"            # the app your provider accepts: happ or incy
platform = "windows"    # windows or android (for incy: android or desktop)

[mode]
type = "gateway"
```

> [!CAUTION]
> A subscription link is equivalent to a password. Do not publish it or store it in public repositories.

`compose.yml` next to the `raycat` directory, where `app` is your application:

```yaml
services:
  raycat:
    image: ghcr.io/raycat-app/raycat
    restart: unless-stopped
    cap_add: [NET_ADMIN, NET_BIND_SERVICE]
    sysctls:
      net.ipv4.ip_unprivileged_port_start: 1024
    dns: [1.1.1.1]
    environment:
      XDG_CONFIG_HOME: /root/.config   # where the TUI stores tui.toml
    volumes:
      - ./raycat:/etc/raycat
      - raycat-state:/var/lib/raycat
      - raycat-tui:/root/.config/raycat   # TUI appearance: icons and hidden nodes

  app:
    image: your-app
    network_mode: service:raycat   # sends the container's traffic through the VPN
    depends_on:
      raycat:
        condition: service_healthy
        restart: true

volumes:
  raycat-state:
  raycat-tui:
```

Containers without `network_mode: service:raycat` in a bridge network do not go through the VPN. With the killswitch enabled, the host service blocks their forwarded traffic instead of routing it through the VPN.

```sh
chmod 600 raycat/config.toml   # the file contains the subscription link
docker compose up -d
docker compose exec raycat raycat tui
```

### Server service

```sh
curl -fsSL https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/install.sh | sudo sh
sudo raycat init --force      # the link is hidden; the wizard asks for app, platform and mode
sudo systemctl start raycat
sudo raycat tui
```

For non-interactive setup, use `init --force` with `--subscription-file` (a path or `-` for stdin) and the `--app`, `--platform` and `--mode` flags. The installer always verifies the archive checksum; when `gh` is installed and authenticated, it also verifies provenance with `gh attestation verify`, and without `gh` or a login it skips that check with a warning. Use `--no-attestation` to disable provenance verification or `--require-attestation` to require it.

<p align="right"><a href="#raycat">back to top</a></p>

## Modes

<table>
<tr><th width="260">Through the VPN</th><th width="470">How to run</th><th width="270">Settings</th></tr>
<tr><td><b>Selected containers</b></td><td>raycat in Docker, containers with <code>network_mode: service:raycat</code></td><td><code>type = "gateway"</code></td></tr>
<tr><td><b>The whole server</b></td><td>raycat as a systemd service</td><td><code>type = "gateway"</code></td></tr>
<tr><td><b>Individual programs</b></td><td>an HTTP and SOCKS5 proxy on <code>127.0.0.1:7890</code></td><td><code>type = "proxy"</code></td></tr>
<tr><td><b>Home network</b></td><td>raycat in the host network, the server set as the gateway on devices</td><td><code>type = "gateway"</code>, <code>lan = true</code></td></tr>
</table>

> [!IMPORTANT]
> The killswitch applies in `gateway` mode: without the tunnel, traffic and DNS queries do not leave. The daemon restores missing interception rules on its next check, and the fallback blackhole rule drops marked packets until then. In `proxy` mode, programs that do not use the proxy connect directly.

Builds are available for x86_64, arm64 and armv7, including Raspberry Pi. Docker images are available for amd64 and arm64.

<p align="right"><a href="#raycat">back to top</a></p>

## Managing it

`raycat tui` shows the status, nodes, subscriptions, log and settings on one screen and supports a mouse. The main settings can be changed directly in the interface.

<p align="center">
  <img src="assets/tui-nodes.png" alt="raycat tui: nodes" width="49%">
  <img src="assets/tui-settings.png" alt="raycat tui: settings" width="49%">
</p>

The main actions are available both in the interface and from the command line. Commands in the table run on a server with `sudo` (in Docker with `docker compose exec raycat …`).

<table>
<tr><th width="360">Action</th><th width="340">In <code>raycat tui</code></th><th width="320">Command</th></tr>
<tr><td>Tunnel and subscription status</td><td>tab <kbd>1</kbd> "Overview"</td><td><code>raycat status</code></td></tr>
<tr><td>List of nodes</td><td>tab <kbd>2</kbd> "Nodes"</td><td><code>raycat nodes</code></td></tr>
<tr><td>Pin a node</td><td>tab <kbd>2</kbd> "Nodes", <kbd>p</kbd></td><td><code>raycat use &lt;node&gt;</code></td></tr>
<tr><td>Return to automatic selection</td><td><kbd>a</kbd> from any tab</td><td><code>raycat use auto</code></td></tr>
<tr><td>Update subscriptions</td><td><kbd>u</kbd> from any tab; on the Subscriptions tab, the selected one</td><td><code>raycat update</code></td></tr>
<tr><td>Speed test</td><td>tab <kbd>1</kbd>, <kbd>s</kbd>; for the selected node tab <kbd>2</kbd>, <kbd>t</kbd></td><td><code>raycat speedtest</code></td></tr>
<tr><td>Filter nodes by subscription</td><td>tab <kbd>2</kbd> "Nodes", <kbd>s</kbd></td><td><code>raycat nodes --subscription &lt;name&gt;</code></td></tr>
<tr><td>Exclude a node from automatic selection</td><td>tab <kbd>2</kbd> "Nodes", <kbd>x</kbd></td><td>a <code>deny</code> mask in the subscription settings</td></tr>
<tr><td>Change subscription masks</td><td>tab <kbd>3</kbd> "Subscriptions", <kbd>m</kbd></td><td><code>allow</code>, <code>deny</code> and <code>priority</code> in the settings file</td></tr>
<tr><td>Change settings</td><td>tab <kbd>5</kbd></td><td>the settings file and <code>raycat reload</code></td></tr>
<tr><td>Check the settings file</td><td>—</td><td><code>sudo raycat check</code></td></tr>
<tr><td>Diagnose settings, state, daemon, xray and gateway</td><td>—</td><td><code>sudo raycat doctor</code></td></tr>
<tr><td>Explain where a domain or IP is routed</td><td>—</td><td><code>sudo raycat route &lt;domain|IP&gt;</code></td></tr>
<tr><td>Remove rules after a crash</td><td>—</td><td><code>sudo systemctl stop raycat; sudo raycat netfilter cleanup</code></td></tr>
</table>

Press <kbd>?</kbd> in the interface for the other keys, and run `raycat --help` for the other commands.

<p align="right"><a href="#raycat">back to top</a></p>

## Settings

Settings are stored in one file: `/etc/raycat/config.toml` on a server or `raycat/config.toml` in the Docker example. Every parameter is explained in the [example settings](../deploy/config.example.toml). If a parameter name has a typo, raycat suggests the correct one. The schema checks that `app` and `platform` are compatible: `happ` supports `windows` and `android`, `incy` supports `android` and `desktop`.

> [!TIP]
> After changing the file, run `sudo raycat reload`. Parameters that can be applied without a restart take effect immediately; for the rest, raycat reports that a restart is required.

<details>
<summary><b>Routing rules</b></summary>

<br>

By default all traffic is routed through the VPN. Rules define exceptions: for example, a bank's site opens directly, while a particular Russian site goes through the VPN.

```toml
[routing]
ru_direct = true

[[routing.rule]]
domains = ["mybank.example"]
action = "direct"             # direct: bypass the VPN

[[routing.rule]]
domains = ["*.example.ru"]    # *.example.ru: the site and its subdomains
action = "proxy"              # proxy: through the VPN, block: block it
```

Rules are checked from top to bottom, and the first match applies. They take priority over `ru_direct`. Instead of `domains`, or together with them, you can set `ips`: subnets or single addresses.

</details>

<details>
<summary><b>Node selection</b></summary>

<br>

Nodes are chosen by subscription order and `priority` masks, then by fresh speed measurements, then by latency. A measurement is fresh for `selection.speed_ttl` (6 hours by default); `prefer_speed = false` disables speed-aware selection. `sudo raycat speedtest --all` measures live nodes one by one. The settings are available on the Settings tab.

</details>

<details>
<summary><b>Additional exits</b></summary>

<br>

An `[[exit]]` block creates a separate loopback proxy port and, in `gateway` mode, also routes traffic from selected addresses through one subscription or one node.

```toml
[[exit]]
name = "media"
listen = "127.0.0.1:7891"
sources = ["192.168.1.50/32"]   # gateway mode only
subscription = "main"            # all nodes of the subscription

[[exit]]
name = "work"
listen = "127.0.0.1:7892"
node = "main/NL-1"               # one node: "subscription/node name"
```

`listen` accepts loopback addresses only, and exit ports do not repeat. `subscription` and `node` are mutually exclusive. In `gateway` mode, `sources` accepts IPv4 subnets only, and they must not overlap. You can configure up to 32 exits. If an exit has no available nodes, its traffic uses the normal automatic selection.

</details>

<details>
<summary><b>Home network</b></summary>

<br>

raycat must run in the host's network namespace: as a service or in Docker with `network_mode: host`.

```toml
[mode]
type = "gateway"
lan = true
lan_interface = "eth1"     # the interface facing the local network
```

On a host with several interfaces, set `lan_interface` explicitly. On the device or in your router's DHCP, set the server's address as the gateway and DNS server. Enabling `ip_forward` is not required, and SSH and other host services keep working. `sudo raycat check` shows the intercepted interface and subnets.

</details>

<details>
<summary><b>Environment variables</b></summary>

<br>

These override values from the settings file, which is convenient in Docker.

<table>
<tr><th width="560">Variable</th><th width="440">Parameter</th></tr>
<tr><td><code>RAYCAT_SUBSCRIPTION</code>, <code>RAYCAT_SUBSCRIPTION_FILE</code></td><td>the link of the first subscription, or a file with it</td></tr>
<tr><td><code>RAYCAT_APP</code>, <code>RAYCAT_PLATFORM</code></td><td>the app and platform of the first subscription</td></tr>
<tr><td><code>RAYCAT_MODE</code>, <code>RAYCAT_KILL_SWITCH</code>, <code>RAYCAT_LAN</code>, <code>RAYCAT_LISTEN</code></td><td>the operating mode</td></tr>
<tr><td><code>RAYCAT_PROXY_AUTH</code>, <code>RAYCAT_PROXY_AUTH_FILE</code></td><td>the proxy login and password</td></tr>
<tr><td><code>RAYCAT_SEED</code>, <code>RAYCAT_LOG</code></td><td>the device and the log level</td></tr>
<tr><td><code>RAYCAT_DNS</code></td><td>DNS servers for raycat's service requests, format <code>ip[,ip]</code></td></tr>
<tr><td><code>RAYCAT_CONFIG</code>, <code>RAYCAT_STATE_DIR</code>, <code>RAYCAT_SOCKET</code></td><td>paths</td></tr>
</table>

</details>

<details>
<summary><b>Troubleshooting</b></summary>

<br>

**The provider returns no nodes.** Run `sudo raycat fetch <subscription>` to see the provider's response. Errors 403 and 404 usually mean a different app or platform is required. The device limit may also be exhausted, or the subscription may have expired.

**`raycat status` reports that the daemon is not running.** Check `sudo systemctl status raycat` and `journalctl -u raycat -n 100`.

**Need to find out what is broken.** `sudo raycat doctor` checks settings, permissions, the state directory, the daemon, xray, interception rules and performance. It changes nothing and does not print secrets; `--json` returns a report for scripts.

**Where will a domain or address go?** `sudo raycat route example.ru` shows the matched rule, including `[[exit]]` and the provider profile. Use `--source IP` to select an exit by source address and `--json` for machine-readable output.

**Interception rules remain after a crash.** Stop the service and clean up the rules:

```sh
sudo systemctl stop raycat
sudo raycat netfilter cleanup
```

**A second instance does not start.** Only one raycat daemon owns interception rules in a network namespace.

**The gateway does not start in Docker.** It requires `cap_add: [NET_ADMIN, NET_BIND_SERVICE]`, the `sysctls` from the example and `dns: [1.1.1.1]`.

**Settings from the interface are not saved in Docker.** Mount the directory, not a single file, as in the example.

**Low speed on Raspberry Pi 3 and 4.** These processors have no hardware AES acceleration. The installer selects a `-noaes` build automatically. Docker images exist for amd64 and arm64; the `-noaes` tag is available for arm64.

</details>

<details>
<summary><b>Updates and verifying builds</b></summary>

<br>

Releases are published on two channels. `dev` is built from every change, and `stable` is released automatically after a build has spent its holding period on dev. Xray-core updates and vulnerability fixes are released without a holding period. To update a server installation, run the install command again; settings are kept. Before restarting, the installer checks that the new raycat reads the settings and rolls back the files on error. To uninstall: `curl -fsSL https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/install.sh | sudo sh -s -- --uninstall`.

Archives and images are signed with GitHub attestations. Verify an archive:

```sh
gh attestation verify raycat-X.Y.Z-x86_64-linux-musl.tar.gz --repo raycat-app/raycat
```

</details>

<p align="right"><a href="#raycat">back to top</a></p>

## Support

Questions are discussed in [Discussions](https://github.com/raycat-app/raycat/discussions); report bugs in [Issues](https://github.com/raycat-app/raycat/issues). Do not publish your subscription link or the output of `raycat identity`. Report vulnerabilities [privately](https://github.com/raycat-app/raycat/security/advisories/new).

Distributed under the [MIT](../LICENSE) license.

## Built with

[![Rust](https://img.shields.io/badge/Rust-2d333b?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/) [![Xray-core](https://img.shields.io/badge/Xray--core-2d333b?style=flat-square)](https://github.com/XTLS/Xray-core) [![Ratatui](https://img.shields.io/badge/Ratatui-2d333b?style=flat-square)](https://ratatui.rs/)
