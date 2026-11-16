//! Uptime probe implementations for HTTP and TCP checks.

use std::future::Future;
#[cfg(not(test))]
use std::net::IpAddr;
use std::time::{Duration, Instant};

#[cfg(not(test))]
use url::Url;

use crate::models::uptime_monitor::UptimeMonitor;
#[cfg(not(test))]
use crate::services::uptime_monitor::is_ip_reserved;

/// Result of a single probe execution
#[derive(Debug)]
pub struct ProbeResult {
    /// Whether the probe succeeded
    pub ok: bool,
    /// Round-trip latency in milliseconds
    pub latency_ms: u64,
    /// Error message if the probe failed
    pub error: Option<String>,
}

// =============================================================================
// HTTP client and connection retries
// =============================================================================

/// How long one connection attempt (TCP + TLS) may take before an HTTP probe
/// abandons it and opens another.
///
/// Measured on the production box: about 4% of new IPv4 connections from it
/// to its own Cloudflare-proxied hostnames had their SYNs silently dropped for
/// 1–11 s, and about 0.5% never got a SYN-ACK at all, while connections opened
/// at the same moment to the same edge (and to a neighbouring Cloudflare
/// address) went through in ~10 ms. A dropped connection stays dropped across
/// its own SYN retransmits, but a new one (new source port) almost always
/// succeeds, so waiting out the whole probe timeout on one connection reported
/// healthy apps as down. A healthy connect + TLS handshake takes well under 1 s.
pub const CONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(3);

/// Connection attempts per HTTP probe, all within the monitor's `timeout_secs`.
pub const MAX_CONNECT_ATTEMPTS: u32 = 3;

/// Builds the HTTP client every uptime probe uses (scheduled and manual).
///
/// No idle pool, so each probe opens and measures its own connection, and
/// [`CONNECT_ATTEMPT_TIMEOUT`] bounds each connection attempt. The request
/// timeout set here is only a backstop: [`run_http_probe`] sets its own per
/// request from the monitor's `timeout_secs`.
pub fn build_probe_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(CONNECT_ATTEMPT_TIMEOUT)
        .pool_max_idle_per_host(0)
        .build()
}

/// Calls `attempt` with the time left before `deadline` until it succeeds,
/// fails with an error `retryable` rejects, `max_attempts` calls have been
/// made, or no time is left. Returns the last result and the number of calls.
async fn retry_until<T, E, F, Fut>(
    deadline: Instant,
    max_attempts: u32,
    retryable: impl Fn(&E) -> bool,
    mut attempt: F,
) -> (Result<T, E>, u32)
where
    F: FnMut(Duration) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let mut attempts = 0;
    loop {
        attempts += 1;
        let result = attempt(deadline.saturating_duration_since(Instant::now())).await;
        match &result {
            Err(e)
                if retryable(e)
                    && attempts < max_attempts
                    && deadline > Instant::now() + Duration::from_millis(100) => {}
            _ => return (result, attempts),
        }
    }
}

// =============================================================================
// Probe-time SSRF guard
// =============================================================================

/// Resolves the host portion of `url_str` and checks every resulting IP against
/// the reserved-range list. Returns `Err` if any address is reserved.
///
/// This runs at probe time (not only at creation time) to mitigate DNS rebinding:
/// an attacker who controls DNS could register a public IP at creation, pass
/// validation, then flip to 169.254.169.254 before the first scheduled probe.
#[cfg(not(test))]
async fn check_ssrf_http(url_str: &str) -> Result<(), String> {
    let parsed = Url::parse(url_str).map_err(|e| format!("invalid URL: {e}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?
        .to_string();

    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_ip_reserved(ip) {
            return Err(format!("probe target is a reserved/private address: {ip}"));
        }
        return Ok(());
    }

    let port = parsed.port_or_known_default().unwrap_or(80);
    let addr_str = format!("{host}:{port}");
    let resolved = tokio::task::spawn_blocking(move || {
        use std::net::ToSocketAddrs;
        addr_str
            .to_socket_addrs()
            .map(|iter| iter.collect::<Vec<_>>())
    })
    .await
    .map_err(|e| format!("internal error: {e}"))?;

    if let Ok(addrs) = resolved {
        for addr in addrs {
            if is_ip_reserved(addr.ip()) {
                return Err(format!(
                    "probe target resolves to a reserved/private address: {}",
                    addr.ip()
                ));
            }
        }
    }

    Ok(())
}

/// Resolves `host:port`, checks every resulting IP, and returns the socket addresses
/// to connect to. For TCP probes we connect directly by IP, fully closing the TOCTOU window.
#[cfg(not(test))]
async fn resolve_and_check_tcp(host: &str, port: u16) -> Result<Vec<std::net::SocketAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_ip_reserved(ip) {
            return Err(format!("probe target is a reserved/private address: {ip}"));
        }
        return Ok(vec![std::net::SocketAddr::new(ip, port)]);
    }

    let addr_str = format!("{host}:{port}");
    let resolved = tokio::task::spawn_blocking(move || {
        use std::net::ToSocketAddrs;
        addr_str
            .to_socket_addrs()
            .map(|iter| iter.collect::<Vec<_>>())
    })
    .await
    .map_err(|e| format!("internal error: {e}"))?;

    match resolved {
        Err(e) => Err(format!("DNS resolution failed: {e}")),
        Ok(addrs) => {
            for addr in &addrs {
                if is_ip_reserved(addr.ip()) {
                    return Err(format!(
                        "probe target resolves to a reserved/private address: {}",
                        addr.ip()
                    ));
                }
            }
            if addrs.is_empty() {
                return Err("DNS returned no addresses".to_string());
            }
            Ok(addrs)
        }
    }
}

// =============================================================================
// Probes
// =============================================================================

/// Runs an HTTP probe against the monitor's URL.
///
/// Success is defined as:
/// - If `expected_status` is set: response status must match exactly.
/// - Otherwise: any 2xx response is success.
///
/// A failure to *connect* (refused, unreachable, or no TCP/TLS handshake
/// within the client's connect timeout) is retried on a new connection, up to
/// [`MAX_CONNECT_ATTEMPTS`] times within `timeout_secs`. Anything after the
/// connection is up (an HTTP error status, a slow response) is the app's
/// answer and is reported as-is, never retried. `latency_ms` covers every
/// attempt, so a retried probe shows up as slow rather than hiding the cost.
pub async fn run_http_probe(client: &reqwest::Client, monitor: &UptimeMonitor) -> ProbeResult {
    let timeout = Duration::from_secs(monitor.timeout_secs as u64);
    let start = Instant::now();

    // Probe-time SSRF guard (mitigates DNS rebinding after creation-time validation).
    // Skipped in #[cfg(test)] so unit tests can use mockito (localhost).
    #[cfg(not(test))]
    if let Err(reason) = check_ssrf_http(&monitor.url).await {
        return ProbeResult {
            ok: false,
            latency_ms: 0,
            error: Some(reason),
        };
    }

    let (result, attempts) = retry_until(
        start + timeout,
        MAX_CONNECT_ATTEMPTS,
        reqwest::Error::is_connect,
        |remaining| client.get(&monitor.url).timeout(remaining).send(),
    )
    .await;

    let latency_ms = start.elapsed().as_millis() as u64;
    let attempts_note = if attempts > 1 {
        format!(" ({attempts} connection attempts)")
    } else {
        String::new()
    };

    match result {
        Ok(response) => {
            let status = response.status();
            let status_u16 = status.as_u16();
            let ok = if let Some(expected) = monitor.expected_status {
                status_u16 == expected as u16
            } else {
                status.is_success()
            };

            if ok {
                ProbeResult {
                    ok: true,
                    latency_ms,
                    error: None,
                }
            } else {
                ProbeResult {
                    ok: false,
                    latency_ms,
                    error: Some(format!("unexpected status code: {status_u16}")),
                }
            }
        }
        Err(e) => {
            let error_msg = if e.is_timeout() {
                format!(
                    "probe timed out after {}s{attempts_note}",
                    monitor.timeout_secs
                )
            } else if e.is_connect() {
                format!("connection failed{attempts_note}")
            } else {
                format!("request failed: {e}")
            };

            ProbeResult {
                ok: false,
                latency_ms,
                error: Some(error_msg),
            }
        }
    }
}

/// Runs a TCP probe against the monitor's URL (expected format: `host:port`).
///
/// Resolves the hostname and connects by IP to close the DNS TOCTOU window entirely.
pub async fn run_tcp_probe(monitor: &UptimeMonitor) -> ProbeResult {
    let timeout = Duration::from_secs(monitor.timeout_secs as u64);
    let start = Instant::now();

    // Split host:port (rfind handles IPv6 bracket notation where applicable)
    let colon = monitor.url.rfind(':').unwrap_or(0);
    let host = &monitor.url[..colon];
    let port: u16 = monitor.url[colon + 1..].parse().unwrap_or(0);

    // Resolve hostname and check SSRF; connect directly to IP to close TOCTOU window.
    // Skipped in #[cfg(test)] so unit tests can use loopback addresses.
    #[cfg(not(test))]
    let addrs = match resolve_and_check_tcp(host, port).await {
        Ok(a) => a,
        Err(reason) => {
            return ProbeResult {
                ok: false,
                latency_ms: start.elapsed().as_millis() as u64,
                error: Some(reason),
            }
        }
    };
    #[cfg(not(test))]
    let first_addr = addrs.into_iter().next().unwrap();

    // In tests: connect by original address string (no SSRF check, allows localhost)
    #[cfg(test)]
    let first_addr: std::net::SocketAddr = format!("{host}:{port}").parse().unwrap();

    let connect_future = tokio::net::TcpStream::connect(first_addr);
    let result = tokio::time::timeout(timeout, connect_future).await;

    let latency_ms = start.elapsed().as_millis() as u64;

    match result {
        Ok(Ok(_stream)) => ProbeResult {
            ok: true,
            latency_ms,
            error: None,
        },
        Ok(Err(e)) => {
            let error_msg = if e.kind() == std::io::ErrorKind::ConnectionRefused {
                "connection refused".to_string()
            } else {
                format!("connection failed: {e}")
            };
            ProbeResult {
                ok: false,
                latency_ms,
                error: Some(error_msg),
            }
        }
        Err(_) => ProbeResult {
            ok: false,
            latency_ms,
            error: Some(format!("probe timed out after {}s", monitor.timeout_secs)),
        },
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use uuid::Uuid;

    fn make_http_monitor(url: &str, expected_status: Option<i32>) -> UptimeMonitor {
        UptimeMonitor {
            id: Uuid::new_v4(),
            project_id: 1,
            name: "test".to_string(),
            check_type: "http".to_string(),
            url: url.to_string(),
            interval_secs: 60,
            timeout_secs: 5,
            expected_status,
            fail_threshold: 2,
            recovery_threshold: 2,
            repeat_interval_secs: 3600,
            enabled: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn make_tcp_monitor(addr: &str) -> UptimeMonitor {
        UptimeMonitor {
            id: Uuid::new_v4(),
            project_id: 1,
            name: "test-tcp".to_string(),
            check_type: "tcp".to_string(),
            url: addr.to_string(),
            interval_secs: 60,
            timeout_secs: 5,
            expected_status: None,
            fail_threshold: 2,
            recovery_threshold: 2,
            repeat_interval_secs: 3600,
            enabled: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn test_http_probe_200_ok() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/health")
            .with_status(200)
            .create_async()
            .await;

        let url = format!("{}/health", server.url());
        let monitor = make_http_monitor(&url, None);
        let client = reqwest::Client::new();

        let result = run_http_probe(&client, &monitor).await;
        assert!(
            result.ok,
            "expected ok=true for 200, got error: {:?}",
            result.error
        );
        assert!(result.latency_ms < 5000);
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn test_http_probe_500_not_ok() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/")
            .with_status(500)
            .create_async()
            .await;

        let monitor = make_http_monitor(&server.url(), None);
        let client = reqwest::Client::new();

        let result = run_http_probe(&client, &monitor).await;
        assert!(!result.ok);
        assert!(result.error.is_some());
        assert!(
            result.error.unwrap().contains("500"),
            "error should mention status code"
        );
    }

    #[tokio::test]
    async fn test_http_probe_expected_status_matches() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/")
            .with_status(201)
            .create_async()
            .await;

        let monitor = make_http_monitor(&server.url(), Some(201));
        let client = reqwest::Client::new();

        let result = run_http_probe(&client, &monitor).await;
        assert!(result.ok);
    }

    #[tokio::test]
    async fn test_http_probe_expected_status_mismatch() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/")
            .with_status(200)
            .create_async()
            .await;

        let monitor = make_http_monitor(&server.url(), Some(201));
        let client = reqwest::Client::new();

        let result = run_http_probe(&client, &monitor).await;
        assert!(!result.ok);
    }

    #[tokio::test]
    async fn test_tcp_probe_refused_port() {
        // Port 1 is almost certainly not listening
        let monitor = make_tcp_monitor("127.0.0.1:1");
        let result = run_tcp_probe(&monitor).await;
        assert!(!result.ok);
        let err = result.error.unwrap();
        assert!(
            err.contains("refused") || err.contains("connection failed"),
            "expected connection error, got: {err}"
        );
    }

    // -------------------------------------------------------------------------
    // Connection retries
    // -------------------------------------------------------------------------

    fn far_deadline() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    #[tokio::test]
    async fn test_retry_until_succeeds_after_retryable_failure() {
        let mut calls = 0;
        let (result, attempts) = retry_until(
            far_deadline(),
            3,
            |_: &&str| true,
            |_| {
                calls += 1;
                let r = if calls == 1 { Err("dropped") } else { Ok("up") };
                async move { r }
            },
        )
        .await;
        assert_eq!(result, Ok("up"));
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn test_retry_until_stops_on_non_retryable_error() {
        let (result, attempts) = retry_until(
            far_deadline(),
            3,
            |e: &&str| *e == "connect",
            |_| async { Err::<(), _>("http 500") },
        )
        .await;
        assert_eq!(result, Err("http 500"));
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn test_retry_until_caps_attempts() {
        let (result, attempts) = retry_until(
            far_deadline(),
            3,
            |_: &&str| true,
            |_| async { Err::<(), _>("connect") },
        )
        .await;
        assert_eq!(result, Err("connect"));
        assert_eq!(attempts, 3);
    }

    #[tokio::test]
    async fn test_retry_until_stops_when_budget_is_spent() {
        // A deadline already (nearly) reached leaves no room for a retry.
        let deadline = Instant::now() + Duration::from_millis(50);
        let (_, attempts) = retry_until(
            deadline,
            3,
            |_: &&str| true,
            |_| async { Err::<(), _>("connect") },
        )
        .await;
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn test_retry_until_passes_remaining_budget() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = Vec::new();
        let _ = retry_until(
            deadline,
            2,
            |_: &&str| true,
            |remaining| {
                seen.push(remaining);
                async { Err::<(), _>("connect") }
            },
        )
        .await;
        assert_eq!(seen.len(), 2);
        assert!(seen.iter().all(|r| *r <= Duration::from_secs(5)));
        assert!(seen[1] <= seen[0]);
    }

    #[tokio::test]
    async fn test_http_probe_does_not_retry_http_errors() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/")
            .with_status(500)
            .expect(1)
            .create_async()
            .await;

        let monitor = make_http_monitor(&server.url(), None);
        let client = build_probe_client().unwrap();

        let result = run_http_probe(&client, &monitor).await;
        assert!(!result.ok);
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_http_probe_retries_refused_connections() {
        // Bind then drop a listener to get a port that refuses connections.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let monitor = make_http_monitor(&format!("http://127.0.0.1:{port}/"), None);
        let client = build_probe_client().unwrap();

        let result = run_http_probe(&client, &monitor).await;
        assert!(!result.ok);
        let err = result.error.unwrap();
        assert!(
            err.contains(&format!("{MAX_CONNECT_ATTEMPTS} connection attempts")),
            "expected retried connection failure, got: {err}"
        );
        // Refusals are immediate, so retrying them costs next to nothing.
        assert!(result.latency_ms < 2000, "took {}ms", result.latency_ms);
    }

    #[tokio::test]
    async fn test_http_probe_ok_with_probe_client() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/up")
            .with_status(200)
            .create_async()
            .await;
        let monitor = make_http_monitor(&format!("{}/up", server.url()), None);
        let client = build_probe_client().unwrap();

        let result = run_http_probe(&client, &monitor).await;
        assert!(result.ok, "got error: {:?}", result.error);
    }
}
