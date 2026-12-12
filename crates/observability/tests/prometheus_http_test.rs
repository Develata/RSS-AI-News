//! End-to-end checks of both public scrape server entry points on loopback.
use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use rss_ai_news_observability::{
    MetricsEndpoint, MetricsRecorder, PrometheusMetrics, serve_metrics,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

fn loopback() -> SocketAddr {
    ([127, 0, 0, 1], 0).into()
}

async fn request(address: SocketAddr, path: &str) -> String {
    timeout(Duration::from_secs(3), async {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    })
    .await
    .expect("scrape request timed out")
}

#[tokio::test]
async fn metrics_endpoint_serves_counter_in_prometheus_text_format() {
    // Existing callers may pass a registry they populated before starting the server.
    let recorder = Arc::new(PrometheusMetrics::new());
    recorder.counter_inc("e2e_total", &[("kind", "demo")], 7);
    for _ in 0..8 {
        let addr = TcpListener::bind(loopback())
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        // Poll the server first. If another process took the ephemeral port
        // between the two binds, retry without issuing a request to that process.
        tokio::select! {
            biased;
            result = serve_metrics(addr, Arc::clone(&recorder)) => match result {
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => continue,
                other => panic!("server stopped before the scrape: {other:?}"),
            },
            response = request(addr, "/metrics") => {
                assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
                assert!(response.contains("Content-Type: text/plain"), "{response}");
                assert!(response.contains("e2e_total{kind=\"demo\"} 7"), "{response}");
                return;
            }
        }
    }
    panic!("could not claim an ephemeral port for the legacy server");
}

#[tokio::test]
async fn metrics_endpoint_returns_404_for_unknown_path() {
    let endpoint = MetricsEndpoint::bind(loopback()).await.unwrap();
    let response = request(endpoint.local_addr(), "/other").await;
    assert!(
        response.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "{response}"
    );
    endpoint.shutdown().await;
}

#[tokio::test]
async fn managed_metrics_endpoint_refuses_an_occupied_address() {
    let first = MetricsEndpoint::bind(loopback()).await.unwrap();
    let address = first.local_addr();
    assert!(
        matches!(MetricsEndpoint::bind(address).await, Err(e) if e.kind() == io::ErrorKind::AddrInUse)
    );
    first.recorder().counter_inc("still_live_total", &[], 1);
    assert!(
        request(address, "/metrics")
            .await
            .contains("still_live_total 1")
    );
    first.shutdown().await;
}

#[tokio::test]
async fn shutting_down_metrics_releases_the_listener_and_open_connections() {
    let endpoint = MetricsEndpoint::bind(loopback()).await.unwrap();
    let address = endpoint.local_addr();
    let mut stalled = TcpStream::connect(address).await.unwrap();
    stalled.write_all(b"GET /met").await.unwrap();
    // A completed second scrape ensures the loop has accepted connections.
    let response = request(address, "/metrics").await;
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    timeout(Duration::from_secs(2), endpoint.shutdown())
        .await
        .expect("shutdown waited for a stalled client");
    let _rebound = TcpListener::bind(address)
        .await
        .expect("listener still bound after shutdown");
    let result = timeout(Duration::from_secs(1), stalled.read_u8())
        .await
        .expect("client connection stayed open");
    assert!(
        result.is_err(),
        "partial request unexpectedly produced a response: {result:?}"
    );
}
