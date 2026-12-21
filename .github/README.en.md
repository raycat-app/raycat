<div align="center">

<picture>
  <source media="(prefers-color-scheme: light)" srcset="assets/logo-light.svg">
  <img src="assets/logo.svg" alt="raycat" width="200">
</picture>

# raycat

**A VPN subscription manager for Linux servers**<br>
For chosen containers, the whole server or your home network.

[![Version](https://img.shields.io/github/v/release/raycat-app/raycat?include_prereleases&style=flat-square&label=version&color=2d333b)](https://github.com/raycat-app/raycat/releases)
[![Rust](https://img.shields.io/badge/Rust-1.88%2B-2d333b?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/Linux-x86__64%20·%20arm64%20·%20armv7-2d333b?style=flat-square&logo=linux&logoColor=white)](https://github.com/raycat-app/raycat/releases)
[![Docker](https://img.shields.io/badge/Docker-ghcr.io-2d333b?style=flat-square&logo=docker&logoColor=white)](https://github.com/raycat-app/raycat/pkgs/container/raycat)
[![License](https://img.shields.io/badge/license-MIT-2d333b?style=flat-square)](../LICENSE)

[Installation](#installation) · [Modes](#modes) · [Managing it](#managing-it) · [Settings](#settings) · [Support](#support) · [Русский](README.md)

[Report a bug](https://github.com/raycat-app/raycat/issues/new?template=bug.yml) · [Suggest an improvement](https://github.com/raycat-app/raycat/issues/new?template=feature.yml)

<br>

<img src="assets/tui.png" alt="raycat tui: overview" width="100%">

</div>

<br>

raycat obtains a VPN subscription from your provider and maintains a tunnel on a Linux server. Traffic from selected containers, the whole server or devices on your home network is routed through the VPN without configuring individual applications.

The subscription is requested the same way Happ (Windows and Android) and INCY (Android and Desktop) request it, so raycat also works with providers that only serve their own apps. The tunnel is built on [Xray-core](https://github.com/XTLS/Xray-core). raycat supports backup subscriptions, automatic node selection on failure, excluding nodes by mask and direct access to Russian resources. When no nodes are available, the killswitch blocks traffic outside the VPN.

## Installation

### Docker

Docker images are published only for amd64 and arm64; for a 32-bit Raspberry Pi (armv7), use the installer or archives.

Only containers attached to raycat are routed through the VPN. Other containers and the server itself are not affected.

`raycat/config.toml`:

```toml
[[subscription]]
url = "https://…"       # the subscription link
app = "happ"            # the app your provider accepts: happ or incy
platform = "windows"    # happ: windows or android; incy: android or desktop

[mode]
type = "gateway"
```

> [!CAUTION]
> A subscription link is equivalent to a password. Do not publish it or keep it in public repositories.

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
      XDG_CONFIG_HOME: /root/.config   # where the TUI writes tui.toml
    volumes:
      - ./raycat:/etc/raycat
      - raycat-state:/var/lib/raycat
      - raycat-tui:/root/.config/raycat   # TUI appearance: icons and hidden nodes

  app:
    image: your-application
    network_mode: service:raycat   # routes the container's traffic through the VPN
    depends_on:
      raycat:
        condition: service_healthy
        restart: true

volumes:
  raycat-state:
  raycat-tui:
```

> [!WARNING]
> A container on an ordinary bridge network (the default `network_mode`) does not go through the VPN: in Docker with the default networking shown above, raycat's rules do not see it. With `kill_switch = true`, the raycat service on the host blocks such forwarded traffic instead of routing it through the tunnel, so when run as a service, bridge containers lose internet access. This is deliberate: fail-closed is better than a leak. The supported path for containers is `network_mode: service:raycat` or a separate VPN sidecar.

```sh
chmod 600 raycat/config.toml   # the file contains the subscription link
docker compose up -d
docker compose exec raycat raycat tui
```

> [!NOTE]
> The daemon runs as root and reads the settings file only with mode `0600` (or stricter): a file readable or writable by the group or others (`644`, `640`, `664`, `666`, `777`) is rejected because it contains the subscription link and `xray.path`, and another user could replace it. A file owned by a host user is accepted with a warning — that is what the `./raycat:/etc/raycat` bind mount looks like. If the container runs with `cap_drop: [ALL]`, root without `CAP_DAC_OVERRIDE` can read only a file it owns: give the settings to root (`sudo chown -R 0:0 ./raycat`). The `raycat-state` state directory must also be owned by root; if the volume is mounted from the host, give it to root (`chown -R 0:0`).

### Service on a server

```sh
curl -fsSL https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/install.sh | sudo sh
sudo raycat init --force      # the link is entered hidden; the wizard asks for the app, platform and mode
sudo systemctl start raycat
sudo raycat tui
```

> [!TIP]
> In `sudo raycat init --force` the subscription link is entered hidden and is not kept in history. Do not pass it with `--subscription`: it is visible in `/proc/<pid>/cmdline` and shell history. For non-interactive automation: `printf '%s\n' "$URL" | sudo raycat init --subscription-file - --force --mode gateway --app happ --platform windows`; without a TTY unspecified flags get default values (happ/windows/proxy), and `init` prints the selected values and a hint. `--subscription-file PATH` reads the link from a `0600` file.

The installer verifies the archive provenance with `gh attestation verify` and the
`release-stable.yml` workflow (`release-dev.yml` for `--channel dev`). `gh` with a completed
`gh auth login` is required; without it the installer stops before changing anything. Disable
the check explicitly with `--no-attestation`, or pin another workflow with
`--signer-workflow owner/repo/.github/workflows/file.yml`.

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
> The killswitch applies in `gateway` mode: without the tunnel, traffic and DNS queries do not leave. If the routing rule or interception route disappears, the fallback blackhole rule drops marked packets, and the daemon restores the rules on its next check. Forwarded traffic from bridge containers, VMs and other network namespaces does not go through the VPN; when raycat runs as a host service, the killswitch blocks it. Containers need `network_mode: service:raycat` or a separate VPN sidecar. In `proxy` mode, programs that do not use the proxy connect directly.

Builds are available for x86_64, arm64 and armv7, including Raspberry Pi.

<p align="right"><a href="#raycat">back to top</a></p>

## Managing it

`raycat tui` shows the status, nodes, subscriptions, log and settings on one screen and supports a mouse. The main settings can be changed directly in the interface.

The interface appearance (country icons, hidden masks and the palette `colors = "auto|16|256|none"`) is stored separately from the daemon settings: `$XDG_CONFIG_HOME/raycat/tui.toml`, by default `~/.config/raycat/tui.toml`, or `/root/.config/raycat/tui.toml` when run via `sudo`. `auto` uses `TERM` and `COLORFGBG`; a non-empty `NO_COLOR` and `TERM=dumb` disable colour for any value. In Docker this file is lost without a separate volume; one is added to the `compose.yml` example.

<p align="center">
  <img src="assets/tui-nodes.png" alt="raycat tui: nodes" width="49%">
  <img src="assets/tui-settings.png" alt="raycat tui: settings" width="49%">
</p>

The main actions are available both in the interface and from the command line. The commands in the table are for a server: client commands talk to the root socket, so run them with `sudo`; in Docker use `docker compose exec raycat …`.

<table>
<tr><th width="360">Action</th><th width="340">In <code>raycat tui</code></th><th width="320">Command</th></tr>
<tr><td>Tunnel and subscription status</td><td>tab <kbd>1</kbd> "Overview"</td><td><code>raycat status</code></td></tr>
<tr><td>List of nodes</td><td>tab <kbd>2</kbd> "Nodes"</td><td><code>raycat nodes</code></td></tr>
<tr><td>Pin a node</td><td>tab <kbd>2</kbd> "Nodes", <kbd>p</kbd></td><td><code>raycat use &lt;node&gt;</code></td></tr>
<tr><td>Return to automatic selection</td><td><kbd>a</kbd> from any tab</td><td><code>raycat use auto</code></td></tr>
<tr><td>Update subscriptions</td><td><kbd>u</kbd> from any tab; on the Subscriptions tab — the selected one</td><td><code>raycat update</code></td></tr>
<tr><td>Speed test</td><td>tab <kbd>1</kbd> "Overview", <kbd>s</kbd>; for the selected node — tab <kbd>2</kbd> "Nodes", <kbd>t</kbd></td><td><code>raycat speedtest</code></td></tr>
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

Settings are stored in one file: `/etc/raycat/config.toml` on a server or `raycat/config.toml` in the Docker example. Every parameter is explained in the [example settings](../deploy/config.example.toml). If a parameter name has a typo, raycat suggests the correct one. The schema and raycat check that `app` and `platform` are compatible: `happ` supports `windows` and `android`, `incy` supports `android` and `desktop`.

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

Nodes are chosen by subscription order and `priority` masks, then by fresh speed measurements, then by latency. A measurement is fresh for `selection.speed_ttl` (6 hours by default) and is stored in `speeds.json` in the state directory; `prefer_speed = false` ignores measurements. `sudo raycat speedtest --all` measures every live node one by one. The TUI shows the last measurement in node details, and both settings are available on the Settings tab.

</details>

<details>
<summary><b>Additional exits</b></summary>

<br>

An `[[exit]]` block opens a separate loopback proxy port and/or routes traffic from selected gateway addresses through one subscription or one node.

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

`listen` accepts loopback addresses only, exit ports do not repeat and do not conflict with `mode.listen`; in `gateway` mode ports `1023` (interception rules lock) and `12345` (transparent interception) cannot be used. `subscription` and `node` are mutually exclusive, and there are at most 32 exits. `sources` accepts IPv4 subnets only (up to 32 per exit), and they must not overlap. Without `sources` the exit is still available as a loopback proxy. If the exit has no available nodes, its traffic uses the normal automatic selection.

</details>

<details>
<summary><b>Home network</b></summary>

<br>

raycat must run in the host's network namespace: as a service, or in Docker with `network_mode: host`.

```toml
[mode]
type = "gateway"
lan = true
lan_interface = "eth1"     # the interface facing the local network
```

Without `lan_interface`, raycat picks the only private interface. If there are several private interfaces (for example, LAN and Docker, even when one of them carries the default route), this is an error and `lan_interface` is required; if the only interface carries the default route, raycat warns. Always set `lan_interface` explicitly on a multi-homed host.

On the device or in your router's DHCP, set the server's address as the gateway and DNS server. Enabling `ip_forward` is not required, and SSH and other host services keep working. `sudo raycat check` shows the intercepted interface and subnets. If the interface address or subnet changes, the daemon recalculates them at most every 5 minutes and replaces the rules.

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
<tr><td><code>RAYCAT_PROXY_AUTH</code>, <code>RAYCAT_PROXY_AUTH_FILE</code></td><td>the proxy login and password: <code>login:password</code>, login 1–128, password 8–128 characters</td></tr>
<tr><td><code>RAYCAT_SEED</code>, <code>RAYCAT_LOG</code></td><td>the device and the log level</td></tr>
<tr><td><code>RAYCAT_DNS</code></td><td>DNS servers for raycat's service HTTP requests (subscriptions, node checks) instead of <code>/etc/resolv.conf</code>, format <code>ip[,ip]</code>; without it, <code>1.1.1.1</code>/<code>8.8.8.8</code> is used with a warning when no suitable server is found. Does not affect <code>[dns].resolvers</code> for xray/fakedns</td></tr>
<tr><td><code>RAYCAT_CONFIG</code>, <code>RAYCAT_STATE_DIR</code>, <code>RAYCAT_SOCKET</code></td><td>paths</td></tr>
</table>

<code>[dns].resolvers</code> sets DNS only for xray and fakedns; raycat's service HTTP requests take servers from <code>RAYCAT_DNS</code> or <code>/etc/resolv.conf</code>.

</details>

<details>
<summary><b>Troubleshooting</b></summary>

<br>

**The provider returns no nodes.** Run `sudo raycat fetch <subscription>` to see the provider's response. Errors 403 and 404 usually mean a different app or platform is required. The device limit may also be exhausted, or the subscription may have expired.

**`raycat status` reports that the daemon is not running.** Check `sudo systemctl status raycat` and `journalctl -u raycat -n 100`. Client commands are run with `sudo`.

**Need to find out what is broken.** `sudo raycat doctor` checks settings and file permissions, the state directory and machine-id, daemon status, xray and its cached config, gateway interception rules, the Docker DNS leak in gateway mode, and performance. It creates and changes nothing, works even with a broken settings file, and never prints subscription links or keys. `raycat doctor --json` returns `ok`, `failures`, `warnings` and `checks`; each check has `group`, `name`, `title`, `status` (`ok`, `warn`, `fail`), `message` and an optional `hint`. Exit code 1 means failures; warnings alone keep exit code 0. Run with `sudo`, otherwise the root-owned service and cache may be unavailable.

**Where will a domain or address go?** `sudo raycat route example.ru` explains offline, without the daemon, which rule matched: built-in private networks, custom `[[routing.rule]]` rules in order, the "Russia direct" preset, the provider routing profile from the subscription cache, an `[[exit]]` source match, or the default `auto` balancer. For an IP address, `ips` rules and private networks apply; for a domain only `domains` match with a label boundary (`*.example.ru` does not match `notexample.ru`). `--source IP` selects an exit by source address. `--json` prints `target`, `kind`, `source`, `action`, `via`, `layer`, `rule_index`, `matcher`, `reason`, `node`, `provider` and `order`; empty optional fields are omitted. Run with `sudo`: without it the service subscription cache is unreadable and provider rules are not visible.

**Interception rules remain after a crash.** The daemon removes them itself on a normal stop, and the installer does so on uninstall. If the process was killed (`kill -9`, OOM, power loss), run:

```sh
sudo systemctl stop raycat
sudo raycat netfilter cleanup
```

`netfilter cleanup` is idempotent and needs neither xray nor subscriptions: the nftables table name, the interception mark and the routing table are fixed, and `/etc/raycat/config.toml` is read only for validation (if the file cannot be read, it prints a warning and uses the defaults).

**A second instance does not start.** Only one process owns the interception rules in a given network namespace: the daemon holds the privileged TCP port 1023 on `127.0.0.1` for its whole lifetime (it needs `CAP_NET_BIND_SERVICE`). The kernel atomically gives the port to one owner and releases it when the process exits, so a crash never leaves a stuck lock; an unprivileged user in the same netns cannot take the port (unless `net.ipv4.ip_unprivileged_port_start` is lower than 1024 — it is 1024 by default on a host and in the Docker example with `sysctls`). There is no lock file, and the scope is one netns. In Docker each container has its own netns, so the locks are independent; a netns is shared only with `network_mode: host`, `network_mode: service:<service>` or `network_mode: container:<container>` (for example, `service:raycat`). Stop the extra instance in the same netns: `sudo systemctl stop raycat` or `docker stop …`. Therefore, in `gateway` mode port `1023` cannot be used in `[[exit]].listen`.

**The gateway does not start in Docker.** It requires `cap_add: [NET_ADMIN, NET_BIND_SERVICE]` and `dns: [1.1.1.1]`, as in the example.

**Settings from the interface are not saved in Docker.** Mount the directory, not a single file, as in the example.

**Low speed on Raspberry Pi 3 and 4.** These processors have no hardware AES acceleration. The installer selects the right build automatically, including `-noaes` for arm64 and armv7; install a 32-bit Pi (armv7) with the installer or from an archive. Docker images exist only for amd64 and arm64, and the `-noaes` tag only for arm64: on a 64-bit Pi use, for example, `:latest-noaes`.

</details>

<details>
<summary><b>Updates and verifying builds</b></summary>

<br>

Releases are published on two channels. `dev` is built from every change, and `stable` is released automatically after a build has spent its holding period on dev. Xray-core updates and vulnerability fixes are released without a holding period. To update a server installation, run the install command again; settings are kept. Before restarting, the installer checks that the new raycat reads the settings. If the settings are rejected or the service does not start, the binaries and unit are rolled back to the previous version, the service is started again, and the installer exits with an error. On a fresh install there is no previous version, so the installer only reports the error. To uninstall: `curl -fsSL https://raw.githubusercontent.com/raycat-app/raycat/main/deploy/install.sh | sudo sh -s -- --uninstall` (or download `install.sh` and run `sudo sh install.sh --uninstall`).

Archives and images are signed with GitHub attestations. To verify archives, sign in to the GitHub CLI (`gh auth login`), and for the ghcr.io image also sign in to the registry (`docker login ghcr.io`):

```sh
gh auth login
gh attestation verify raycat-X.Y.Z-x86_64-linux-musl.tar.gz --repo raycat-app/raycat
docker login ghcr.io
gh attestation verify oci://ghcr.io/raycat-app/raycat:latest --repo raycat-app/raycat
```

</details>

<p align="right"><a href="#raycat">back to top</a></p>

## Support

Questions are discussed in [Discussions](https://github.com/raycat-app/raycat/discussions); report bugs in [Issues](https://github.com/raycat-app/raycat/issues). Do not publish your subscription link or the output of `raycat identity`. Report vulnerabilities [privately](https://github.com/raycat-app/raycat/security/advisories/new).

Distributed under the [MIT](../LICENSE) license.

## Built with

[![Rust](https://img.shields.io/badge/Rust-2d333b?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/) [![Xray-core](https://img.shields.io/badge/Xray--core-2d333b?style=flat-square)](https://github.com/XTLS/Xray-core) [![Ratatui](https://img.shields.io/badge/Ratatui-2d333b?style=flat-square)](https://ratatui.rs/)
