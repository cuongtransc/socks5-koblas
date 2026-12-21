mod config;
mod dest;
mod error;
mod relay;

use crate::config::Config;
use crate::dest::is_public;
use crate::error::Error;
use crate::relay::{relay, Timeouts};
use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use clap::{Parser, Subcommand};
use rand_core::OsRng;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Builder;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;
use tokio::time::{sleep, timeout};
use tracing::{debug, error, error_span, field, info, warn, Instrument, Span};

#[derive(Debug, Parser)]
struct Cli {
    #[arg(short, long, env = "KOBLAS_ADDRESS", default_value_t = IpAddr::from([127, 0, 0, 1]))]
    addr: IpAddr,
    #[arg(short, long, env = "KOBLAS_PORT", default_value_t = 1080)]
    port: u16,
    #[arg(short, long, env = "KOBLAS_LIMIT", default_value_t = 255)]
    limit: usize,
    #[arg(short, long, env = "KOBLAS_NO_AUTHENTICATION")]
    no_auth: bool,
    #[arg(long, env = "KOBLAS_ANONYMIZATION")]
    anon: bool,
    /// Seconds a relay may stay silent in both directions before it is closed
    #[arg(long, env = "KOBLAS_IDLE_TIMEOUT", default_value_t = 300)]
    idle_timeout: u64,
    /// Seconds a relay may stay silent after one side has closed before it is closed
    #[arg(long, env = "KOBLAS_HALF_CLOSE_TIMEOUT", default_value_t = 30)]
    half_close_timeout: u64,
    /// Seconds a client may take from connecting to its first relayed byte
    #[arg(long, env = "KOBLAS_HANDSHAKE_TIMEOUT", default_value_t = 15)]
    handshake_timeout: u64,
    /// Let clients reach private, loopback and other non-public addresses
    #[arg(long, env = "KOBLAS_ALLOW_PRIVATE")]
    allow_private: bool,
    #[arg(short, long, env = "KOBLAS_CONFIG_PATH", value_name = "FILE")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the Argon2id hash of a password, read from stdin when it is not given
    Hash { password: Option<String> },
}

fn install_tracing() {
    use tracing_error::ErrorLayer;
    use tracing_subscriber::prelude::*;
    use tracing_subscriber::{fmt, EnvFilter};

    tracing_subscriber::registry()
        .with(fmt::layer().with_target(false))
        .with(EnvFilter::from_default_env())
        .with(ErrorLayer::default())
        .init();
}

fn main() -> error::Result<()> {
    let cli = Cli::parse();

    install_tracing();

    if let Some(Command::Hash { password }) = cli.command {
        let password = match password {
            Some(password) => password,
            None => read_password()?,
        };
        let salt = SaltString::generate(&mut OsRng);
        let hash = Argon2::default().hash_password(password.as_bytes(), &salt)?;
        println!("{hash}");

        return Ok(());
    }

    debug!("{cli:?}");

    let config = cli.config.as_ref().map_or_else(
        || {
            warn!("config file path not set");
            Ok(Config::default())
        },
        |path| {
            if path.exists() {
                Config::from_path(path)
            } else {
                warn!("config file doesn't exist");
                Ok(Config::default())
            }
        },
    )?;

    debug!("loaded {} users", config.users.len());

    Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed building the Runtime")
        .block_on(run(cli, config))
}

/// Reads the first line of stdin, so a password stays out of the process list and shell history.
fn read_password() -> error::Result<String> {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

async fn run(cli: Cli, config: Config) -> error::Result<()> {
    let listener = TcpListener::bind((cli.addr, cli.port)).await?;

    info!(
        "listening on {}:{} for incoming connections",
        cli.addr, cli.port
    );

    serve(listener, cli, config).await
}

/// Password checks that may run at once. One takes 19 MiB (Argon2's default) and a core, and the
/// proxy runs in 100 MiB: without a bound, a handful of logins at once ends it.
const PASSWORD_CHECKS: usize = 2;

/// Pause after a failed accept. The usual cause is running out of file descriptors, which an
/// immediate retry would turn into a busy loop.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

async fn serve(listener: TcpListener, cli: Cli, config: Config) -> error::Result<()> {
    let cli = Arc::new(cli);
    let config = Arc::new(config);
    let slots = Arc::new(Semaphore::new(cli.limit));
    let password_checks = Arc::new(Semaphore::new(PASSWORD_CHECKS));

    loop {
        let (mut stream, addr) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                error!("{e}");
                sleep(ACCEPT_RETRY).await;
                continue;
            }
        };

        let cli = cli.clone();
        let config = config.clone();
        let slots = slots.clone();
        let password_checks = password_checks.clone();

        tokio::spawn(async move {
            let span = if cli.anon {
                Span::none()
            } else {
                error_span!(
                    "client",
                    %addr,
                    peer = field::Empty,
                    user = field::Empty
                )
            };

            async {
                let ip = addr.ip();
                if config.is_blacklisted(&ip) {
                    error!("connection denied: blacklisted");
                    return;
                }
                if !config.is_whitelisted(&ip) {
                    error!("connection denied: not whitelisted");
                    return;
                }
                let Ok(_slot) = slots.try_acquire() else {
                    error!("connection denied: client limit reached");
                    return;
                };

                info!("connected");

                if let Err(e) = handle(&mut stream, &cli, config, password_checks).await {
                    error!("{e}");
                }

                info!("disconnected");
            }
            .instrument(span)
            .await;

            stream.shutdown().await
        });
    }
}

const AUTH_VERSION: u8 = 0x1;
const AUTH_METHOD: u8 = 0x2;
const NO_AUTH_METHOD: u8 = 0x0;
const NO_METHOD: u8 = 0xff;
const SOCKS_VERSION: u8 = 0x5;
const SUCCESS_REPLY: u8 = 0x0;

async fn handle(
    stream: &mut TcpStream,
    cli: &Cli,
    config: Arc<Config>,
    password_checks: Arc<Semaphore>,
) -> error::Result<()> {
    let limit = Duration::from_secs(cli.handshake_timeout);
    let Ok(peer) = timeout(limit, handshake(stream, cli, config, password_checks)).await else {
        return Err(Error::HandshakeTimeout);
    };
    let mut peer = peer?;

    let timeouts = Timeouts {
        idle: Duration::from_secs(cli.idle_timeout),
        half_close: Duration::from_secs(cli.half_close_timeout),
    };
    let (sent, received) = relay(stream, &mut peer, timeouts).await?;
    info!("sent {sent} bytes and received {received} bytes");

    Ok(())
}

/// Speaks SOCKS5 up to the success reply and returns the connection to the destination.
async fn handshake(
    stream: &mut TcpStream,
    cli: &Cli,
    config: Arc<Config>,
    password_checks: Arc<Semaphore>,
) -> error::Result<TcpStream> {
    let mut buf = [0u8; 2];
    stream.read_exact(&mut buf).await?;

    let ver = buf[0];
    if ver != SOCKS_VERSION {
        return Err(Error::InvalidVersion);
    }

    let len = buf[1] as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;

    let method = *buf
        .iter()
        .find(|&&m| {
            m == NO_AUTH_METHOD && cli.no_auth
                || m == AUTH_METHOD && (!cli.no_auth || !config.users.is_empty())
        })
        .unwrap_or(&NO_METHOD);

    let buf = [SOCKS_VERSION, method];
    stream.write_all(&buf).await?;

    match method {
        AUTH_METHOD => {
            let res = auth(stream, &config, password_checks).await;
            let reply = res.is_err() as u8;
            let buf = [AUTH_VERSION, reply];
            stream.write_all(&buf).await?;
            res?;
        }
        NO_METHOD => return Err(Error::NoAcceptableMethod),
        _ => {}
    }

    let mut buf = [0u8; 4];
    stream.read_exact(&mut buf).await?;

    let ver = buf[0];
    if ver != SOCKS_VERSION {
        return Err(Error::InvalidVersion);
    }

    let (peer, local_addr) = match socks(stream, buf, cli.allow_private).await {
        Ok(t) => t,
        Err(e) => {
            let reply = match &e {
                Error::AddrUnsupported => 0x8,
                Error::CommandUnsupported => 0x7,
                Error::DestinationNotAllowed => 0x2,
                Error::Io(e) => {
                    // TODO: https://github.com/rust-lang/rust/issues/86442
                    match e.kind() {
                        ErrorKind::ConnectionRefused => 0x5,
                        _ => 0x1,
                    }
                }
                _ => 0x1,
            };

            let buf = [SOCKS_VERSION, reply, 0, IPV4_TYPE, 0, 0, 0, 0, 0, 0];
            stream.write_all(&buf).await?;

            return Err(e);
        }
    };

    let span = Span::current();
    span.record("peer", field::display(local_addr));

    let mut buf = Vec::with_capacity(22);
    buf.extend([SOCKS_VERSION, SUCCESS_REPLY, 0]);

    match local_addr.ip() {
        IpAddr::V4(i) => {
            buf.push(IPV4_TYPE);
            buf.extend(i.octets());
        }
        IpAddr::V6(i) => {
            buf.push(IPV6_TYPE);
            buf.extend(i.octets());
        }
    }

    let port = local_addr.port().to_be_bytes();
    buf.extend(port);
    stream.write_all(&buf).await?;

    Ok(peer)
}

async fn auth(
    stream: &mut TcpStream,
    config: &Config,
    password_checks: Arc<Semaphore>,
) -> error::Result<()> {
    let mut buf = [0u8; 2];
    stream.read_exact(&mut buf).await?;

    let ver = buf[0];
    if ver != AUTH_VERSION {
        return Err(Error::InvalidVersion);
    }

    let len = buf[1] as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    let username = String::from_utf8(buf)?;

    let len = stream.read_u8().await? as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    let password = String::from_utf8(buf)?;

    // An unknown user costs a check too, against someone else's hash: a quick refusal would tell
    // which usernames exist.
    let known = config.users.get(&username);
    let Some(hash) = known.or_else(|| config.users.values().next()) else {
        return Err(Error::UsernameNotFound);
    };
    let hash = hash.clone();

    if known.is_some() {
        Span::current().record("user", field::display(username));
    }

    let permit = password_checks
        .acquire_owned()
        .await
        .expect("the semaphore is never closed");
    // The permit moves into the task: a check outlives a client that hits the handshake timeout.
    let check = spawn_blocking(move || {
        let _permit = permit;
        let hash = PasswordHash::new(&hash)?;
        Argon2::default().verify_password(password.as_bytes(), &hash)
    });
    let checked = check.await.expect("the password check does not panic");
    if known.is_none() {
        return Err(Error::UsernameNotFound);
    }
    checked?;

    Ok(())
}

const IPV4_TYPE: u8 = 0x1;
const IPV6_TYPE: u8 = 0x4;
const DOMAIN_TYPE: u8 = 0x3;
const CONNECT_COMMAND: u8 = 0x1;

async fn socks(
    stream: &mut TcpStream,
    buf: [u8; 4],
    allow_private: bool,
) -> error::Result<(TcpStream, SocketAddr)> {
    let cmd = buf[1];
    if cmd != CONNECT_COMMAND {
        return Err(Error::CommandUnsupported);
    }

    let addr_type = buf[3];
    let mut dest: Vec<SocketAddr> = match addr_type {
        IPV4_TYPE => {
            let mut octets = [0u8; 4];
            stream.read_exact(&mut octets).await?;

            let port = stream.read_u16().await?;
            vec![SocketAddr::new(IpAddr::from(octets), port)]
        }
        DOMAIN_TYPE => {
            let len = stream.read_u8().await? as usize;
            let mut buf = vec![0u8; len];
            stream.read_exact(&mut buf).await?;

            let domain = String::from_utf8(buf)?;
            let port = stream.read_u16().await?;

            net::lookup_host(format!("{domain}:{port}"))
                .await?
                .collect()
        }
        IPV6_TYPE => {
            let mut octets = [0u8; 16];
            stream.read_exact(&mut octets).await?;

            let port = stream.read_u16().await?;
            vec![SocketAddr::new(IpAddr::from(octets), port)]
        }
        _ => return Err(Error::AddrUnsupported),
    };

    // Judged after the lookup, on the addresses connected to: a public name can resolve to an
    // internal one.
    if !allow_private {
        dest.retain(|addr| is_public(addr.ip()));
        if dest.is_empty() {
            return Err(Error::DestinationNotAllowed);
        }
    }

    let stream = TcpStream::connect(&dest[..]).await?;
    let addr = stream.local_addr()?;
    Ok((stream, addr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const GUARD: Duration = Duration::from_secs(10);
    const PASSWORD: &str = "open sesame";
    const NOT_ALLOWED: u8 = 0x2;

    async fn start(args: &[&str]) -> SocketAddr {
        let mut argv = vec!["koblas"];
        argv.extend(args);
        let cli = Cli::try_parse_from(argv).unwrap();

        let salt = SaltString::generate(&mut OsRng);
        let hash = Argon2::default()
            .hash_password(PASSWORD.as_bytes(), &salt)
            .unwrap();
        let mut config = Config::default();
        config.users.insert("alice".to_owned(), hash.to_string());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, cli, config));
        addr
    }

    /// Logs in and returns the stream with the server's one-byte verdict (0 is success).
    async fn login(proxy: SocketAddr, username: &str, password: &str) -> (TcpStream, u8) {
        let mut stream = TcpStream::connect(proxy).await.unwrap();
        stream
            .write_all(&[SOCKS_VERSION, 1, AUTH_METHOD])
            .await
            .unwrap();
        let mut reply = [0u8; 2];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [SOCKS_VERSION, AUTH_METHOD]);

        let mut request = vec![AUTH_VERSION, username.len() as u8];
        request.extend(username.as_bytes());
        request.push(password.len() as u8);
        request.extend(password.as_bytes());
        stream.write_all(&request).await.unwrap();
        stream.read_exact(&mut reply).await.unwrap();
        (stream, reply[1])
    }

    /// Asks for `dest` and returns the reply code and the bound port.
    async fn connect(stream: &mut TcpStream, dest: SocketAddr) -> (u8, u16) {
        let IpAddr::V4(ip) = dest.ip() else {
            panic!("IPv4 only")
        };
        let mut request = vec![SOCKS_VERSION, CONNECT_COMMAND, 0, IPV4_TYPE];
        request.extend(ip.octets());
        request.extend(dest.port().to_be_bytes());
        stream.write_all(&request).await.unwrap();

        let mut reply = [0u8; 10];
        stream.read_exact(&mut reply).await.unwrap();
        (reply[1], u16::from_be_bytes([reply[8], reply[9]]))
    }

    #[tokio::test]
    async fn rejects_a_wrong_password_and_an_unknown_user() {
        let proxy = start(&[]).await;

        assert_eq!(login(proxy, "alice", PASSWORD).await.1, 0);
        assert_ne!(login(proxy, "alice", "wrong").await.1, 0);
        assert_ne!(login(proxy, "bob", PASSWORD).await.1, 0);
    }

    #[tokio::test]
    async fn an_unknown_user_takes_as_long_as_a_wrong_password() {
        let proxy = start(&[]).await;

        // The fastest of a few: noise only adds time.
        let mut fastest = [Duration::MAX; 2];
        for _ in 0..5 {
            for (fastest, username) in fastest.iter_mut().zip(["alice", "bob"]) {
                let start = Instant::now();
                assert_ne!(login(proxy, username, "wrong").await.1, 0);
                *fastest = start.elapsed().min(*fastest);
            }
        }

        let [wrong_password, unknown_user] = fastest;
        assert!(
            unknown_user > wrong_password / 2,
            "unknown user {unknown_user:?}, wrong password {wrong_password:?}"
        );
    }

    #[tokio::test]
    async fn many_logins_at_once_all_succeed() {
        let proxy = start(&[]).await;

        let mut logins = Vec::new();
        for _ in 0..16 {
            logins.push(tokio::spawn(login(proxy, "alice", PASSWORD)));
        }
        for login in logins {
            assert_eq!(login.await.unwrap().1, 0);
        }
    }

    #[tokio::test]
    async fn refuses_an_internal_destination_by_default() {
        let proxy = start(&[]).await;
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();

        let (mut stream, _) = login(proxy, "alice", PASSWORD).await;
        let (reply, _) = connect(&mut stream, upstream.local_addr().unwrap()).await;

        assert_eq!(reply, NOT_ALLOWED);
    }

    #[tokio::test]
    async fn relays_to_an_internal_destination_when_allowed() {
        let proxy = start(&["--allow-private"]).await;
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();

        let (mut stream, _) = login(proxy, "alice", PASSWORD).await;
        let (reply, bound_port) = connect(&mut stream, upstream.local_addr().unwrap()).await;
        assert_eq!(reply, SUCCESS_REPLY);

        let (mut upstream, peer) = upstream.accept().await.unwrap();
        assert_eq!(bound_port, peer.port());
        stream.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        upstream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
    }

    #[tokio::test]
    async fn a_silent_client_loses_its_slot() {
        let proxy = start(&["--limit", "1", "--handshake-timeout", "1"]).await;

        let mut silent = TcpStream::connect(proxy).await.unwrap();
        let mut buf = [0u8; 1];
        let read = timeout(GUARD, silent.read(&mut buf))
            .await
            .expect("a silent client was kept");
        assert_eq!(read.unwrap(), 0);

        assert_eq!(login(proxy, "alice", PASSWORD).await.1, 0);
    }
}
