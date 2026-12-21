# Koblas

A lightweight [SOCKS5](https://datatracker.ietf.org/doc/html/rfc1928) proxy server, written in [Rust](https://rust-lang.org).

* Multi-User
* Configurable
* IPv4 & IPv6
* Blacklist & Whitelist
* No Authentication
* [Username/Password](https://datatracker.ietf.org/doc/html/rfc1929) Authentication

## Quick Start

```bash
cd examples/compose
docker run --rm -i cuongtransc/socks5-koblas:1.2.0 hash   # type the password, then Enter
cp config.example.toml config.toml   # paste the hash under [users]
docker compose up -d
```

Full steps: [examples/compose/README.md](examples/compose/README.md).

A fork of [ynuwenhof/koblas](https://github.com/ynuwenhof/koblas) 1.1.4. It adds relay and handshake
timeouts, a bound on concurrent password checks, and refuses internal destinations by default.

## Installation

### Cargo

```bash
git clone https://github.com/cuongtransc/socks5-koblas.git
cd socks5-koblas
cargo install --locked --path .
koblas hash                                    # type the password, then Enter
koblas -a 0.0.0.0 -c /path/to/config.toml      # listens on 0.0.0.0:1080
```

`koblas hash` prints an [Argon2id](https://en.wikipedia.org/wiki/Argon2) hash. `koblas hash PASSWORD` works too, but
leaves the password in the shell history and the process list.

### Docker

Deploy the server with Docker Compose: see [examples/compose](examples/compose/README.md).

## Configuration

Koblas can be configured via environment variables or command line arguments.

Missing keys will fall back to their default value.

| Key                        | Description                                                                 | Default     |
|----------------------------|-----------------------------------------------------------------------------|-------------|
| `KOBLAS_ADDRESS`           | Address on which to listen for incoming TCP connections                     | `127.0.0.1` |
| `KOBLAS_PORT`              | Port on which to listen for incoming TCP connections                        | `1080`      |
| `KOBLAS_LIMIT`             | Maximum amount of clients to handle at once                                 | `255`       |
| `KOBLAS_NO_AUTHENTICATION` | Don't require clients to authenticate using a username/password combination | `false`     |
| `KOBLAS_ANONYMIZATION`     | Exclude sensitive information from the logs                                 | `false`     |
| `KOBLAS_CONFIG_PATH`       | File path to the config file                                                | `None`      |
| `KOBLAS_HANDSHAKE_TIMEOUT` | Seconds a client may take from connecting to its first relayed byte         | `15`        |
| `KOBLAS_ALLOW_PRIVATE`     | Let clients reach private, loopback and other non-public addresses          | `false`     |
| `KOBLAS_IDLE_TIMEOUT`      | Seconds a relay may stay silent in both directions before it is closed     | `300`       |
| `KOBLAS_HALF_CLOSE_TIMEOUT`| Seconds a relay may stay silent after one side has closed                   | `30`        |

> :warning: Before 1.2.0 a logged-in client could reach the proxy host's own networks (Docker bridges, a VPN, cloud
> metadata). It is now refused (reply 0x02): set `KOBLAS_ALLOW_PRIVATE=true` if you rely on it.

> :warning: The default configuration requires everyone to connect with a pre-existing username/password combination.

Koblas doesn't have a default config file location, but we recommend the following locations:

* Linux: `/etc/koblas/config.toml`
* MacOS: `/etc/koblas/config.toml`
* Windows: `%ProgramData%\koblas\config.toml`

### Example

```toml
# All matching IPs will be automatically blocked
blacklist = [
    # Blacklist all IPs between
    # 192.168.2.0 and 192.168.2.255
    "192.168.2.0/24",
    # Blacklist a single IP
    "192.168.3.0/32",
]

# All non matching IPs will be automatically blocked
# Keep empty to disable the whitelist
whitelist = [
    # Whitelist all IPs between
    # 192.168.0.0 and 192.168.0.255
    "192.168.0.0/24",
    # Whitelist a single IP
    "192.168.1.0/32",
]

[users]
# Username = "alice", password = "QDuMGlxdhpZt"
alice = "$argon2id$v=19$m=8,t=2,p=1$bWUwSXl2M2pYNU9xcVBocw$f4gFaE7p0qWRKw"
# Username = "bob", password = "ceQvWaDGVeTv"
bob = "$argon2id$v=19$m=8,t=2,p=1$ZExzaTM3aks1WjU1a3g4UA$J+EiueHYuR/dlA"
```
 
## Development

Tasks run through [mise](https://mise.jdx.dev):

```sh
mise run setup     # once after cloning: pre-commit gate
mise run ci:fast   # rustfmt check, clippy, tests
mise run build     # docker image $IMAGE:$IMAGE_TAG (linux/amd64); the tag is the version in Cargo.toml
mise run release   # build, then push it
```

## License

This project is licensed under either of the following licenses, at your option:

* [Apache License, Version 2.0](https://apache.org/licenses/LICENSE-2.0)
  ([LICENSE-APACHE](https://github.com/ynuwenhof/koblas/blob/main/LICENSE-APACHE))
* [MIT License](https://opensource.org/licenses/MIT)
  ([LICENSE-MIT](https://github.com/ynuwenhof/koblas/blob/main/LICENSE-MIT))
