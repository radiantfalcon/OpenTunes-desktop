//! Shared HTTP/2 connection pool and startup warm-up utilities.

use once_cell::sync::OnceCell;
use reqwest::{redirect::Policy, Client};
use std::time::Duration;
use tokio::task::JoinSet;

static SHARED_CLIENT: OnceCell<Client> = OnceCell::new();

/// Default request timeout for standard metadata/API requests.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(20);

/// Default TCP connect timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Builds a tuned pure-Rust (`rustls`) HTTP/2-capable client with connection pooling.
pub fn build_http_client(timeout: Duration) -> Result<Client, reqwest::Error> {
    build_http_client_with_redirects(timeout, Policy::default())
}

/// Builds a tuned pure-Rust (`rustls`) HTTP/2-capable client with a custom redirect policy.
pub fn build_http_client_with_redirects(
    timeout: Duration,
    redirect_policy: Policy,
) -> Result<Client, reqwest::Error> {
    Client::builder()
        .use_rustls_tls()
        .http2_adaptive_window(true)
        .pool_max_idle_per_host(16)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .timeout(timeout)
        .redirect(redirect_policy)
        .user_agent("OpenTunes/1.0")
        .build()
}

/// Returns the process-wide shared HTTP client instance.
pub fn shared_http_client() -> &'static Client {
    SHARED_CLIENT.get_or_init(|| {
        build_http_client(DEFAULT_HTTP_TIMEOUT).unwrap_or_else(|_| Client::new())
    })
}

/// Warms up TLS/HTTP2 connection pools against target origin URLs concurrently.
pub async fn warm_up(client: &Client, urls: &[String]) -> usize {
    if urls.is_empty() {
        return 0;
    }

    let mut set = JoinSet::new();
    for url in urls {
        let client = client.clone();
        let target = url.clone();
        set.spawn(async move {
            let probe_timeout = Duration::from_secs(4);
            match client.head(&target).timeout(probe_timeout).send().await {
                Ok(resp) if resp.status().as_u16() == 405 => {
                    client
                        .get(&target)
                        .header(reqwest::header::RANGE, "bytes=0-0")
                        .timeout(probe_timeout)
                        .send()
                        .await
                        .is_ok()
                }
                Ok(_) => true,
                Err(_) => false,
            }
        });
    }

    let mut warmed = 0usize;
    while let Some(res) = set.join_next().await {
        if matches!(res, Ok(true)) {
            warmed += 1;
        }
    }
    warmed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn warm_up_probes_endpoints_concurrently() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();

        tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept().await {
                    hits_clone.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            }
        });

        let client = build_http_client(Duration::from_secs(5)).expect("client");
        let urls = vec![
            format!("http://{addr}/health"),
            format!("http://{addr}/ping"),
        ];
        let warmed = warm_up(&client, &urls).await;
        assert_eq!(warmed, 2);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }
}
