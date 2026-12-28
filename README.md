# ![image](./logo.svg)

 A 0-RTT QUIC Proxy with SNI camouflage 

 - UDP Friendly with minimum header
 - Full Cone
 - QUIC based 0-RTT
 - [User Management](./document/api.md)
 - [Local REST API](./document/restful-api.md)
 - [DNS services](./document/dns.md)
 - [TUN inbound](./document/tun.md)
 - [Dashboard](https://spongebob888.github.io/squirrelboard/)
 - [Multipath(Sunnyquic Only)](https://spongebob888.github.io/shadowquic/main/configuration/outbound/sunnyquic/#extra-paths)
 - [FEC](https://spongebob888.github.io/shadowquic/main/configuration/outbound/shadowquic/#fec)
 - SNI camouflage with any domain (powered by [JLS](https://github.com/JimmyHuang454/JLS))
    - Anti-hijack
    - Resisting active detection
    - Free of certificates

## Building with Nix

Build the native package with `nix build`. On Linux, build a static musl binary
for the host architecture with:

```bash
nix build .#musl
./result/bin/shadowquic --help
```

For customized GitHub Actions builds, see the [custom build guide](document/custom-build.md).

## Usage
See [Documentation](https://spongebob888.github.io/shadowquic/main/configuration/)
### Ask GPT
- [Ask ChatGPT](https://chatgpt.com/?q=Read%20documentation%20of%20shadowquic%3A%20https%3A%2F%2Fspongebob888.github.io%2Fshadowquic%2Fmain%2Fconfiguration%2F%0A)
- Prompt: 
```
Read https://spongebob888.github.io/shadowquic/main/configuration/  
Give a config of client and server. For clients it should bypass China local traffic with api enabled. The router script should be intergrated with config file
```
### Client
```bash
$ shadowquic -c client.yaml
```

Example config: [client.yaml](./shadowquic/config_examples/client.yaml)

### [Clash-rs](https://github.com/Watfaq/clash-rs)
```yaml
# config.yaml
{
  name: "node_name",
  type: shadowquic,
  server: "1.1.1.1",
  port: 1443,
  username: "my_name",
  password: "my_password",
  server-name: "cloudflare.com"
}
```

### Server
#### Installation Script (Linux)
```bash
$ curl -L https://raw.githubusercontent.com/spongebob888/shadowquic/main/scripts/linux_install.sh | bash
```
This script will:
- Install `shadowquic` to `/usr/local/bin/`
- Generate random credentials and config at `/etc/shadowquic/server.yaml`
- Setup and start `shadowquic` systemd service
```bash
$ systemctl start shadowquic.service
$ systemctl stop shadowquic.service
```

#### Manual Usage
```bash
$ shadowquic -c server.yaml
```

Example config [server.yaml](./shadowquic/config_examples/server.yaml)

Configuration detail can be found in [Documentation](https://spongebob888.github.io/shadowquic/main/configuration/)

## Other Clients
- [husi](https://github.com/xchacha20-poly1305/husi)
- nekobox: [usage](./document/clients/windows.md)
- v2rayN: [usage](./document/clients/windows.md)
- [QuicProxy](https://github.com/RealBikiniBottom/QuicProxy): GUI and core
- mihomo

## Other Servers
- [docker](https://github.com/spongebob888/shadowquic/pkgs/container/shadowquic): example [compose file](./shadowquic/config_examples/compose.yaml)
- [QuicProxy](https://github.com/RealBikiniBottom/QuicProxy): GUI and core
- mihomo

## Building

```bash
# use cargo
# cargo build
# use nix
nix build .#musl
./result/bin/shadowquic --help
```

For customized GitHub Actions builds, see the [custom build guide](document/custom-build.md).

## Protocol
[PROTOCOL](./PROTOCOL.pdf)

## Interop
[ShadowQUIC Interop](https://spongebob888.github.io/shadowquic_interop)

## Acknowledgement
 * [JLS](https://github.com/JimmyHuang454/JLS)
 * [TUIC Protocol](https://github.com/tuic-protocol/tuic)
 * [TUIC Itsusinn fork](https://github.com/Itsusinn/tuic)
 * [leaf](https://github.com/eycorsican/leaf)
 * [clash-rs](https://github.com/Watfaq/clash-rs)
