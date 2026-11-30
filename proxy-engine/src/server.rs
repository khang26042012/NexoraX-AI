use crate::checker::open_tunnel;
use crate::pool::ProxyPool;
use crate::types::{now_unix, Protocol, ProxyEntry, ProxyFilter, Tier};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);

pub fn read_rss_mb() -> f64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            if let Some(rss_pages) = statm.split_whitespace().nth(1).and_then(|s| s.parse::<u64>().ok()) {
                let bytes = rss_pages * 4096;
                return ((bytes as f64 / (1024.0 * 1024.0)) * 100.0).round() / 100.0;
            }
        }
    }
    0.0
}

pub async fn serve(port: u16, pool: Arc<ProxyPool>) -> Result<(), String> {
    let bind_addr = format!("0.0.0.0:{}", port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .map_err(|e| format!("failed to bind {}: {}", bind_addr, e))?;
    println!("[Server] Listening on {} (REST API + Rotating Proxy Gateway)", bind_addr);

    loop {
        let (stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(_) => continue,
        };
        let pool = Arc::clone(&pool);
        tokio::spawn(async move {
            let _ = stream.set_nodelay(true);
            let _ = handle_connection(stream, pool).await;
        });
    }
}

async fn handle_connection(mut client: TcpStream, pool: Arc<ProxyPool>) -> Result<(), String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end = timeout(HEADER_READ_TIMEOUT, async {
        loop {
            let n = client.read(&mut tmp).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("eof".to_string());
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                return Ok(pos);
            }
            if buf.len() > 32 * 1024 {
                return Err("header too large".to_string());
            }
        }
    })
    .await
    .map_err(|_| "read header timeout".to_string())??;

    let head_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let leftover = &buf[header_end + 4..];

    let mut lines = head_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        handle_proxy_connect(client, target, &headers, pool).await
    } else if target.starts_with("http://") || target.starts_with("https://") {
        handle_proxy_http(client, method, target, &head_str, leftover, &headers, pool).await
    } else {
        handle_api_request(&mut client, method, target, pool).await
    }
}

async fn handle_api_request(
    client: &mut TcpStream,
    method: &str,
    target: &str,
    pool: Arc<ProxyPool>,
) -> Result<(), String> {
    if method.eq_ignore_ascii_case("OPTIONS") {
        return write_http_response(client, 204, "text/plain", b"").await;
    }

    let (path, query_str) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    let query = parse_query(query_str);

    match (method, path) {
        ("GET", "/") | ("GET", "/api/health") => {
            let stats = pool.get_stats();
            let now = now_unix();
            let payload = json!({
                "status": "ok",
                "service": "rust-proxy-engine",
                "workers": stats.workers,
                "max_concurrency": stats.max_concurrency,
                "scan_interval_secs": stats.scan_interval_secs,
                "memory_rss_mb": read_rss_mb(),
                "uptime_secs": now.saturating_sub(stats.started_at),
                "sources_total": stats.sources_total,
                "sources_fetched_ok": stats.sources_fetched_ok,
                "cycle": stats.cycle,
                "scanning": stats.scanning,
                "phase": stats.phase,
                "alive_total": stats.alive_total,
                "tier_counts": stats.tier_counts,
                "protocol_counts": stats.protocol_counts,
                "last_scan_at": stats.last_scan_at,
                "last_scan_duration_ms": stats.last_scan_duration_ms,
                "next_scan_at": stats.next_scan_at,
            });
            let body = serde_json::to_vec(&payload).unwrap_or_default();
            write_http_response(client, 200, "application/json; charset=utf-8", &body).await
        }
        ("GET", "/api/stats") => {
            let stats = pool.get_stats();
            let payload = json!({
                "memory_rss_mb": read_rss_mb(),
                "stats": stats,
            });
            let body = serde_json::to_vec(&payload).unwrap_or_default();
            write_http_response(client, 200, "application/json; charset=utf-8", &body).await
        }
        ("GET", "/api/proxies") => {
            let mut filter = filter_from_query(&query);
            if filter.limit.is_none() {
                filter.limit = Some(200);
            }
            let list = pool.query_proxies(&filter);
            let format = query.get("format").map(|s| s.as_str()).unwrap_or("json");
            if format == "txt" {
                let txt: String = list
                    .iter()
                    .map(|p| format!("{}://{}", p.protocol.as_str(), p.address))
                    .collect::<Vec<_>>()
                    .join("\n");
                write_http_response(client, 200, "text/plain; charset=utf-8", txt.as_bytes()).await
            } else {
                let payload = json!({
                    "count": list.len(),
                    "proxies": list,
                });
                let body = serde_json::to_vec(&payload).unwrap_or_default();
                write_http_response(client, 200, "application/json; charset=utf-8", &body).await
            }
        }
        ("GET", "/api/proxy/rotate") => {
            let filter = filter_from_query(&query);
            serve_single_proxy(client, pool.rotate_proxy(&filter), &query).await
        }
        ("GET", "/api/proxy/random") => {
            let filter = filter_from_query(&query);
            serve_single_proxy(client, pool.random_proxy(&filter), &query).await
        }
        ("POST", "/api/scan") => {
            pool.trigger_scan();
            let stats = pool.get_stats();
            let payload = json!({
                "triggered": true,
                "scanning": stats.scanning,
                "cycle": stats.cycle,
            });
            let body = serde_json::to_vec(&payload).unwrap_or_default();
            write_http_response(client, 200, "application/json; charset=utf-8", &body).await
        }
        _ => {
            let body = br#"{"error":"not_found"}"#;
            write_http_response(client, 404, "application/json; charset=utf-8", body).await
        }
    }
}

async fn serve_single_proxy(
    client: &mut TcpStream,
    entry: Option<ProxyEntry>,
    query: &HashMap<String, String>,
) -> Result<(), String> {
    let format = query.get("format").map(|s| s.as_str()).unwrap_or("json");
    match entry {
        Some(p) => {
            if format == "txt" {
                let txt = p.protocol.proxy_uri(&p.host, p.port);
                write_http_response(client, 200, "text/plain; charset=utf-8", txt.as_bytes()).await
            } else {
                let payload = json!({
                    "proxy": p.protocol.proxy_uri(&p.host, p.port),
                    "entry": p,
                });
                let body = serde_json::to_vec(&payload).unwrap_or_default();
                write_http_response(client, 200, "application/json; charset=utf-8", &body).await
            }
        }
        None => {
            let body = br#"{"error":"no_live_proxy_matching_filter"}"#;
            write_http_response(client, 503, "application/json; charset=utf-8", body).await
        }
    }
}

async fn handle_proxy_connect(
    mut client: TcpStream,
    target: &str,
    headers: &HashMap<String, String>,
    pool: Arc<ProxyPool>,
) -> Result<(), String> {
    let (target_host, target_port) = match target.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().unwrap_or(443)),
        None => (target.to_string(), 443),
    };

    let mut filter = filter_from_proxy_headers(headers);
    filter.require_https = true;

    for _attempt in 0..3 {
        let Some(up) = pool.rotate_proxy(&filter).or_else(|| pool.rotate_proxy(&ProxyFilter::default())) else {
            break;
        };
        if let Ok(mut upstream) = open_tunnel(
            &up.host,
            up.port,
            up.protocol,
            &target_host,
            target_port,
            UPSTREAM_CONNECT_TIMEOUT,
        )
        .await
        {
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\nProxy-Agent: rust-proxy-engine\r\n\r\n")
                .await
                .map_err(|e| e.to_string())?;
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            return Ok(());
        }
    }

    let _ = client
        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 18\r\nConnection: close\r\n\r\nno_healthy_proxy\n")
        .await;
    Ok(())
}

async fn handle_proxy_http(
    mut client: TcpStream,
    method: &str,
    target_url: &str,
    head_str: &str,
    leftover: &[u8],
    headers: &HashMap<String, String>,
    pool: Arc<ProxyPool>,
) -> Result<(), String> {
    let rest = target_url
        .strip_prefix("http://")
        .or_else(|| target_url.strip_prefix("https://"))
        .unwrap_or(target_url);
    let (authority, rel_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (target_host, target_port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse::<u16>().unwrap_or(80)),
        _ => (authority.to_string(), 80),
    };

    let filter = filter_from_proxy_headers(headers);

    for _attempt in 0..3 {
        let Some(up) = pool.rotate_proxy(&filter).or_else(|| pool.rotate_proxy(&ProxyFilter::default())) else {
            break;
        };

        let conn_res: Result<TcpStream, String> = match up.protocol {
            Protocol::Http => {
                let addr = format!("{}:{}", up.host, up.port);
                timeout(UPSTREAM_CONNECT_TIMEOUT, TcpStream::connect(&addr))
                    .await
                    .map_err(|_| "timeout".to_string())
                    .and_then(|r| r.map_err(|e| e.to_string()))
            }
            Protocol::Socks4 | Protocol::Socks5 => {
                open_tunnel(
                    &up.host,
                    up.port,
                    up.protocol,
                    &target_host,
                    target_port,
                    UPSTREAM_CONNECT_TIMEOUT,
                )
                .await
            }
        };

        let Ok(mut upstream) = conn_res else {
            continue;
        };

        let mut rebuilt = String::with_capacity(head_str.len() + 64);
        let req_target = if up.protocol == Protocol::Http {
            target_url
        } else {
            rel_path
        };
        rebuilt.push_str(&format!("{} {} HTTP/1.1\r\n", method, req_target));
        for line in head_str.lines().skip(1) {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("proxy-connection:")
                || lower.starts_with("proxy-tier:")
                || lower.starts_with("proxy-authorization:")
                || lower.starts_with("connection:")
            {
                continue;
            }
            rebuilt.push_str(line);
            rebuilt.push_str("\r\n");
        }
        rebuilt.push_str("Connection: close\r\n\r\n");

        if upstream.write_all(rebuilt.as_bytes()).await.is_err() {
            continue;
        }
        if !leftover.is_empty() && upstream.write_all(leftover).await.is_err() {
            continue;
        }

        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        return Ok(());
    }

    let _ = client
        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 18\r\nConnection: close\r\n\r\nno_healthy_proxy\n")
        .await;
    Ok(())
}

async fn write_http_response(
    client: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status,
        reason,
        content_type,
        body.len()
    );
    client
        .write_all(head.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    if !body.is_empty() {
        client.write_all(body).await.map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(k.to_ascii_lowercase(), v.to_string());
    }
    map
}

fn filter_from_query(q: &HashMap<String, String>) -> ProxyFilter {
    let mut filter = ProxyFilter::default();

    if let Some(t) = q.get("tier") {
        for part in t.split(',') {
            if let Some(tier) = Tier::parse_opt(part) {
                filter.tiers.push(tier);
            }
        }
    }
    if let Some(p) = q.get("protocol") {
        for part in p.split(',') {
            let low = part.trim().to_ascii_lowercase();
            match low.as_str() {
                "http" => filter.protocols.push(Protocol::Http),
                "https" => {
                    filter.protocols.push(Protocol::Http);
                    filter.require_https = true;
                }
                "socks4" => filter.protocols.push(Protocol::Socks4),
                "socks5" => filter.protocols.push(Protocol::Socks5),
                _ => {}
            }
        }
    }
    if q.get("https").map(|s| s == "1" || s.eq_ignore_ascii_case("true")).unwrap_or(false) {
        filter.require_https = true;
    }
    if let Some(ms) = q.get("max_ms").and_then(|s| s.parse::<u32>().ok()) {
        filter.max_ms = Some(ms);
    }
    if let Some(lim) = q.get("limit").and_then(|s| s.parse::<usize>().ok()) {
        filter.limit = Some(lim.clamp(1, 5000));
    }

    filter
}

fn filter_from_proxy_headers(headers: &HashMap<String, String>) -> ProxyFilter {
    let mut filter = ProxyFilter::default();
    if let Some(t) = headers.get("proxy-tier") {
        for part in t.split(',') {
            if let Some(tier) = Tier::parse_opt(part) {
                filter.tiers.push(tier);
            }
        }
    }
    filter
}
