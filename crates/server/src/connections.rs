//! Accepts connections of clients, and closes those that nobody uses.

use axum::{
    body::Body,
    extract::{ConnectInfo, Request},
    Router,
};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::graceful::GracefulShutdown,
};
use std::{future::Future, io::ErrorKind, time::Duration};
use tokio::net::TcpListener;
use tower::ServiceExt;
use tracing::{debug, error};

/// How long a connection stays open without a request, and how long a client may take to send the
/// headers of one.
///
/// Load balancers keep connections open to use them again, usually for up to 60 seconds. They have
/// to close them first, because a request could otherwise arrive at a connection that is just
/// being closed.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// How long to wait if no connection can be accepted, for example because there are too many.
const ACCEPT_PAUSE: Duration = Duration::from_secs(1);

/// Serves HTTP/1.1 until `stop` is ready, and then until all running requests are finished.
///
/// A connection without a request is closed after `idle_timeout`. Without this, connections of
/// clients that are gone would stay forever, until there are too many of them.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    idle_timeout: Duration,
    stop: impl Future<Output = ()>,
) {
    let mut server = http1::Builder::new();
    server.timer(TokioTimer::new()).header_read_timeout(idle_timeout);
    let connections = GracefulShutdown::new();
    tokio::pin!(stop);
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = &mut stop => break,
        };
        let (stream, address) = match accepted {
            Ok(accepted) => accepted,
            Err(e) => {
                // These are only about one client
                if !matches!(
                    e.kind(),
                    ErrorKind::ConnectionRefused |
                        ErrorKind::ConnectionAborted |
                        ErrorKind::ConnectionReset
                ) {
                    error!(error = %e, "cannot accept connections");
                    tokio::time::sleep(ACCEPT_PAUSE).await;
                }
                continue;
            }
        };
        let app = app.clone();
        let service = service_fn(move |request: Request<Incoming>| {
            let mut request = request.map(Body::new);
            request.extensions_mut().insert(ConnectInfo(address));
            app.clone().oneshot(request)
        });
        let connection = server.serve_connection(TokioIo::new(stream), service);
        let connection = connections.watch(connection);
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                debug!(client = %address, error = %e, "connection closed");
            }
        });
    }
    drop(listener);
    connections.shutdown().await;
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use axum::routing::get;
    use std::{net::SocketAddr, time::Instant};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::oneshot,
    };

    const IDLE: Duration = Duration::from_millis(400);
    const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nhost: a\r\n\r\n";

    /// The answer takes longer than a connection may be idle.
    async fn start() -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let slow = |ConnectInfo(address): ConnectInfo<SocketAddr>| async move {
            tokio::time::sleep(IDLE * 2).await;
            address.ip().to_string()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let app = Router::new().route("/", get(slow));
        let running = tokio::spawn(serve(listener, app, IDLE, async {
            let _ = stopped.await;
        }));
        (address, stop, running)
    }

    #[tokio::test]
    async fn test_connections_without_a_complete_request_are_closed() {
        let (address, _stop, _running) = start().await;
        for start in [&b""[..], b"GET / HTTP/1.1\r\nhost:"] {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(start).await.unwrap();
            let opened = Instant::now();
            let mut answer = Vec::new();
            let closed = stream.read_to_end(&mut answer);
            let _ = tokio::time::timeout(IDLE * 10, closed).await.expect("closed by the server");
            assert!(opened.elapsed() > IDLE / 2);
        }
    }

    #[tokio::test]
    async fn test_connections_can_be_used_again_and_requests_can_take_longer() {
        let (address, _stop, _running) = start().await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        let mut buffer = [0; 1024];
        for _ in 0..2 {
            stream.write_all(REQUEST).await.unwrap();
            let count = stream.read(&mut buffer).await.unwrap();
            let answer = String::from_utf8_lossy(&buffer[..count]).to_string();
            assert!(answer.starts_with("HTTP/1.1 200") && answer.ends_with("127.0.0.1"));
            tokio::time::sleep(IDLE / 4).await;
        }
    }

    #[tokio::test]
    async fn test_running_requests_are_finished_before_the_end() {
        let (address, stop, running) = start().await;
        let mut idle = TcpStream::connect(address).await.unwrap();
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(REQUEST).await.unwrap();
        tokio::time::sleep(IDLE / 4).await;
        stop.send(()).unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        assert!(answer.starts_with(b"HTTP/1.1 200"));
        assert_eq!(idle.read(&mut [0; 1]).await.unwrap(), 0);
        running.await.unwrap();
        assert!(TcpStream::connect(address).await.is_err());
    }
}
