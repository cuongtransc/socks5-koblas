use std::io::ErrorKind;
use std::pin::pin;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{self, AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::time::{sleep_until, Instant};

const BUF_SIZE: usize = 8 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    /// How long both directions may stay silent before the relay ends.
    pub idle: Duration,
    /// How long the open direction may stay silent once the other has closed.
    pub half_close: Duration,
}

/// Copies bytes between `client` and `upstream` until both directions close.
///
/// Unlike `io::copy_bidirectional`, a silent relay ends: after `timeouts.idle` with no bytes
/// either way, or after `timeouts.half_close` with no bytes on the open direction once the
/// other has sent EOF. Without that, a peer that never closes keeps the task (and its client
/// slot) alive forever.
///
/// Returns the bytes sent upstream and received from upstream.
///
/// # Errors
///
/// An I/O error from either socket, or `ErrorKind::TimedOut` when a timeout ends the relay.
pub async fn relay(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    timeouts: Timeouts,
) -> io::Result<(u64, u64)> {
    // Forward small writes at once: with Nagle's algorithm on, a request sent in two parts waits
    // about 40 ms for the peer's delayed ACK.
    client.set_nodelay(true)?;
    upstream.set_nodelay(true)?;

    let (client_read, client_write) = client.split();
    let (upstream_read, upstream_write) = upstream.split();
    let last_activity = Mutex::new(Instant::now());

    // Two independent copies: a peer that does not read must not hold up what it sends.
    let mut upload = pin!(copy(client_read, upstream_write, &last_activity));
    let mut download = pin!(copy(upstream_read, client_write, &last_activity));

    tokio::select! {
        sent = &mut upload => {
            let sent = sent?;
            tokio::select! {
                received = &mut download => Ok((sent, received?)),
                () = silence(&last_activity, timeouts.half_close) => Err(idle()),
            }
        }
        received = &mut download => {
            let received = received?;
            tokio::select! {
                sent = &mut upload => Ok((sent?, received)),
                () = silence(&last_activity, timeouts.half_close) => Err(idle()),
            }
        }
        () = silence(&last_activity, timeouts.idle) => Err(idle()),
    }
}

/// Copies `from` into `to` until EOF, passes the EOF on and returns the bytes copied.
async fn copy(
    mut from: ReadHalf<'_>,
    mut to: WriteHalf<'_>,
    last_activity: &Mutex<Instant>,
) -> io::Result<u64> {
    let mut buf = vec![0u8; BUF_SIZE];
    let mut copied = 0u64;

    loop {
        let n = from.read(&mut buf).await?;
        touch(last_activity);
        if n == 0 {
            to.shutdown().await?;
            return Ok(copied);
        }
        to.write_all(&buf[..n]).await?;
        touch(last_activity);
        copied += n as u64;
    }
}

fn touch(last_activity: &Mutex<Instant>) {
    *last_activity.lock().expect("no holder panics") = Instant::now();
}

/// Returns once `limit` has passed since the last activity.
async fn silence(last_activity: &Mutex<Instant>, limit: Duration) {
    loop {
        let deadline = *last_activity.lock().expect("no holder panics") + limit;
        if Instant::now() >= deadline {
            return;
        }
        sleep_until(deadline).await;
    }
}

fn idle() -> io::Error {
    io::Error::new(ErrorKind::TimedOut, "relay idle")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    const TIMEOUTS: Timeouts = Timeouts {
        idle: Duration::from_millis(400),
        half_close: Duration::from_millis(200),
    };
    const GUARD: Duration = Duration::from_secs(5);

    async fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (connected, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        (connected.unwrap(), accepted.unwrap().0)
    }

    // client <-> (proxy_client | proxy_upstream) <-> upstream
    async fn setup() -> (TcpStream, TcpStream, TcpStream, TcpStream) {
        let (client, proxy_client) = pair().await;
        let (proxy_upstream, upstream) = pair().await;
        (client, proxy_client, proxy_upstream, upstream)
    }

    #[tokio::test]
    async fn relays_both_ways_until_both_close() {
        let (mut client, mut proxy_client, mut proxy_upstream, mut upstream) = setup().await;
        let proxy =
            tokio::spawn(
                async move { relay(&mut proxy_client, &mut proxy_upstream, TIMEOUTS).await },
            );

        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        upstream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");

        upstream.write_all(b"pong!").await.unwrap();
        let mut buf = [0u8; 5];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong!");

        client.shutdown().await.unwrap();
        upstream.shutdown().await.unwrap();

        let (sent, received) = timeout(GUARD, proxy).await.unwrap().unwrap().unwrap();
        assert_eq!((sent, received), (4, 5));
    }

    #[tokio::test]
    async fn keeps_relaying_after_one_side_half_closes() {
        let (mut client, mut proxy_client, mut proxy_upstream, mut upstream) = setup().await;
        let proxy =
            tokio::spawn(
                async move { relay(&mut proxy_client, &mut proxy_upstream, TIMEOUTS).await },
            );

        client.write_all(b"request").await.unwrap();
        client.shutdown().await.unwrap();

        let mut request = Vec::new();
        upstream.read_to_end(&mut request).await.unwrap();
        assert_eq!(request, b"request");

        // An answer within the half-close window still reaches the client.
        tokio::time::sleep(TIMEOUTS.half_close / 4).await;
        upstream.write_all(b"response").await.unwrap();
        upstream.shutdown().await.unwrap();

        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        assert_eq!(response, b"response");
        assert!(timeout(GUARD, proxy).await.unwrap().unwrap().is_ok());
    }

    #[tokio::test]
    async fn ends_when_upstream_never_closes_after_client_half_close() {
        let (mut client, mut proxy_client, mut proxy_upstream, _upstream) = setup().await;
        let proxy =
            tokio::spawn(
                async move { relay(&mut proxy_client, &mut proxy_upstream, TIMEOUTS).await },
            );

        client.shutdown().await.unwrap();

        let start = Instant::now();
        let result = timeout(GUARD, proxy).await.expect("relay hung").unwrap();
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() < TIMEOUTS.idle);
    }

    #[tokio::test]
    async fn ends_when_client_never_closes_after_upstream_half_close() {
        let (_client, mut proxy_client, mut proxy_upstream, mut upstream) = setup().await;
        let proxy =
            tokio::spawn(
                async move { relay(&mut proxy_client, &mut proxy_upstream, TIMEOUTS).await },
            );

        upstream.shutdown().await.unwrap();

        let result = timeout(GUARD, proxy).await.expect("relay hung").unwrap();
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn ends_when_both_sides_stay_silent() {
        let (_client, mut proxy_client, mut proxy_upstream, _upstream) = setup().await;
        let proxy =
            tokio::spawn(
                async move { relay(&mut proxy_client, &mut proxy_upstream, TIMEOUTS).await },
            );

        let start = Instant::now();
        let result = timeout(GUARD, proxy).await.expect("relay hung").unwrap();
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= TIMEOUTS.idle);
    }

    #[tokio::test]
    async fn uploads_go_on_while_the_client_does_not_read() {
        const UPLOAD: usize = 32 * 1024 * 1024;
        let (mut client, mut proxy_client, mut proxy_upstream, upstream) = setup().await;
        let _proxy =
            tokio::spawn(
                async move { relay(&mut proxy_client, &mut proxy_upstream, TIMEOUTS).await },
            );

        // Fills every buffer towards the client, which never reads.
        let (mut upstream_read, mut upstream_write) = upstream.into_split();
        tokio::spawn(async move { while upstream_write.write_all(&[0; 65536]).await.is_ok() {} });
        tokio::spawn(async move {
            let _ = client.write_all(&vec![0; UPLOAD]).await;
            std::future::pending::<()>().await;
        });

        let mut upload = vec![0u8; UPLOAD];
        timeout(GUARD, upstream_read.read_exact(&mut upload))
            .await
            .expect("the upload stalled")
            .unwrap();
    }

    #[tokio::test]
    async fn small_writes_are_not_held_back() {
        let (mut client, mut proxy_client, mut proxy_upstream, mut upstream) = setup().await;
        client.shutdown().await.unwrap();
        upstream.shutdown().await.unwrap();

        relay(&mut proxy_client, &mut proxy_upstream, TIMEOUTS)
            .await
            .unwrap();

        assert!(proxy_client.nodelay().unwrap());
        assert!(proxy_upstream.nodelay().unwrap());
    }

    #[tokio::test]
    async fn activity_resets_the_idle_timer() {
        let (mut client, mut proxy_client, mut proxy_upstream, mut upstream) = setup().await;
        let proxy =
            tokio::spawn(
                async move { relay(&mut proxy_client, &mut proxy_upstream, TIMEOUTS).await },
            );

        // Traffic every half idle period for twice the idle period keeps the relay open.
        let mut buf = [0u8; 1];
        for _ in 0..4 {
            tokio::time::sleep(TIMEOUTS.idle / 2).await;
            client.write_all(b"x").await.unwrap();
            upstream.read_exact(&mut buf).await.unwrap();
        }
        assert!(!proxy.is_finished());

        client.shutdown().await.unwrap();
        upstream.shutdown().await.unwrap();
        assert!(timeout(GUARD, proxy).await.unwrap().unwrap().is_ok());
    }
}
