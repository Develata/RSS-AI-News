//! Scoped HTTP endpoint for a command's Prometheus registry.

use std::{
    future::{Future, pending},
    io,
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
    task::{JoinHandle, JoinSet},
};

use super::{MetricsRecorder, PrometheusMetrics};

const MAX_CONNECTIONS: usize = 32;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// A listening endpoint and the recorder it serves. Dropping the owner stops
/// the accept loop even when the command itself is cancelled.
#[must_use = "the metrics endpoint stops when its owner is dropped"]
pub struct MetricsEndpoint {
    address: SocketAddr,
    recorder: Arc<PrometheusMetrics>,
    lifetime: oneshot::Receiver<()>,
    server: JoinHandle<()>,
}

impl MetricsEndpoint {
    /// Bind before starting the background task so startup errors reach the caller.
    pub async fn bind(bind: SocketAddr) -> io::Result<Self> {
        let (listener, address) = bind_listener(bind).await?;
        let recorder = Arc::new(PrometheusMetrics::new());
        let (mut owner, lifetime) = oneshot::channel();
        let server_recorder = Arc::clone(&recorder);
        let server = tokio::spawn(async move {
            serve_metrics_listener(
                listener,
                server_recorder,
                MAX_CONNECTIONS,
                REQUEST_TIMEOUT,
                owner.closed(),
            )
            .await;
        });
        Ok(Self {
            address,
            recorder,
            lifetime,
            server,
        })
    }

    /// The bound address, including the port assigned by the OS for port zero.
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }

    /// Business metrics recorded here are visible to this endpoint's scrapers.
    pub fn recorder(&self) -> &dyn MetricsRecorder {
        self.recorder.as_ref()
    }

    pub fn shared_recorder(&self) -> crate::SharedMetrics {
        self.recorder.clone()
    }

    /// Wait until the listener and all active connections have been released.
    pub async fn shutdown(self) {
        drop(self.lifetime);
        if let Err(error) = self.server.await {
            tracing::warn!(?error, "metrics server task failed");
        }
    }
}

async fn bind_listener(bind: SocketAddr) -> io::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind(bind).await?;
    let addr = listener.local_addr()?;
    tracing::info!(%addr, "prometheus /metrics endpoint listening");
    Ok((listener, addr))
}

/// Serve an existing recorder until the calling task is cancelled.
pub async fn serve_metrics(bind: SocketAddr, recorder: Arc<PrometheusMetrics>) -> io::Result<()> {
    let (listener, _) = bind_listener(bind).await?;
    serve_metrics_listener(
        listener,
        recorder,
        MAX_CONNECTIONS,
        REQUEST_TIMEOUT,
        pending(),
    )
    .await;
    Ok(())
}

async fn serve_metrics_listener(
    listener: TcpListener,
    recorder: Arc<PrometheusMetrics>,
    max_connections: usize,
    request_timeout: Duration,
    stop: impl Future<Output = ()>,
) {
    tokio::pin!(stop);
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = &mut stop => break,
            result = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = result {
                    tracing::warn!(?error, "metrics connection task failed");
                }
            }
            accepted = listener.accept(), if connections.len() < max_connections => {
                let (socket, peer) = match accepted {
                    Ok(connection) => connection,
                    Err(error) => {
                        tracing::warn!(?error, "metrics listener accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let recorder = recorder.clone();
                connections.spawn(async move {
                    match tokio::time::timeout(request_timeout, handle_metrics_connection(socket, recorder)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => tracing::warn!(?error, %peer, "metrics connection handler failed"),
                        Err(_) => tracing::warn!(%peer, "metrics connection timed out"),
                    }
                });
            }
        }
    }
    drop(listener);
    connections.shutdown().await;
}

async fn handle_metrics_connection(
    mut socket: tokio::net::TcpStream,
    recorder: Arc<PrometheusMetrics>,
) -> io::Result<()> {
    let mut buf = [0u8; 4096];
    let mut used = 0;
    let headers_end = loop {
        let read = socket.read(&mut buf[used..]).await?;
        if read == 0 {
            return Ok(());
        }
        // Include the previous three bytes to find a delimiter split across TCP reads.
        let search_from = used.saturating_sub(3);
        used += read;
        if let Some(end) = buf[search_from..used]
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
        {
            break search_from + end + 4;
        }
        if used == buf.len() {
            socket
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await?;
            socket.shutdown().await?;
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&buf[..headers_end]);
    let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();
    if method == "GET" && path == "/metrics" && matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        let body = recorder.render();
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len(),
        );
        socket.write_all(header.as_bytes()).await?;
        socket.write_all(body.as_bytes()).await?;
    } else {
        socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nNot Found\n").await?;
    }
    socket.shutdown().await?;
    Ok(())
}

#[cfg(test)]
mod resource_tests {
    use super::*;

    async fn connection() -> (
        tokio::net::TcpStream,
        tokio::task::JoinHandle<io::Result<()>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            handle_metrics_connection(socket, Arc::new(PrometheusMetrics::new())).await
        });
        (tokio::net::TcpStream::connect(address).await.unwrap(), task)
    }

    #[tokio::test]
    async fn fragmented_request_is_read_until_headers_are_complete() {
        let (mut socket, task) = connection().await;
        socket.write_all(b"GET /met").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        socket
            .write_all(b"rics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn oversized_headers_are_rejected() {
        let (mut socket, task) = connection().await;
        socket.write_all(&[b'a'; 4096]).await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request"),
            "{response}"
        );
        task.await.unwrap().unwrap();
    }

    async fn server(
        max_connections: usize,
        timeout: Duration,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(serve_metrics_listener(
            listener,
            Arc::new(PrometheusMetrics::new()),
            max_connections,
            timeout,
            pending(),
        ));
        (address, task)
    }

    #[tokio::test]
    async fn idle_connection_expires() {
        let (address, task) = server(2, Duration::from_millis(100)).await;
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        task.abort();
    }

    #[tokio::test]
    async fn dropping_server_cancels_active_connections() {
        let (address, task) = server(2, Duration::from_secs(10)).await;
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        socket.write_all(b"GET /met").await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let mut byte = [0];
        let result = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte))
            .await
            .unwrap();
        assert!(
            matches!(result, Ok(0)) || result.is_err(),
            "server left a detached connection: {result:?}"
        );
    }

    #[tokio::test]
    async fn connections_wait_for_a_free_handler_slot() {
        let (address, task) = server(1, Duration::from_secs(5)).await;
        let mut first = tokio::net::TcpStream::connect(address).await.unwrap();
        first.write_all(b"GET /met").await.unwrap();
        // One incomplete request consumes the sole slot; the next remains in
        // the kernel accept backlog until that handler releases its resources.
        let mut second = tokio::net::TcpStream::connect(address).await.unwrap();
        second
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                second.read_to_string(&mut response)
            )
            .await
            .is_err()
        );
        drop(first);
        tokio::time::timeout(Duration::from_secs(2), second.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        task.abort();
    }

    #[tokio::test]
    async fn cancelling_metrics_owner_releases_its_listener() {
        let (ready, address) = tokio::sync::oneshot::channel();
        let owner = tokio::spawn(async move {
            let endpoint = MetricsEndpoint::bind("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            ready.send(endpoint.local_addr()).unwrap();
            std::future::pending::<()>().await;
        });
        let address = address.await.unwrap();
        owner.abort();
        assert!(owner.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match TcpListener::bind(address).await {
                    Ok(_listener) => break,
                    Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                        tokio::time::sleep(Duration::from_millis(5)).await
                    }
                    Err(error) => panic!("rebind {address}: {error}"),
                }
            }
        })
        .await
        .expect("owner cancellation left its scrape listener running");
    }
}
