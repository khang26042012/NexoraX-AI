use crate::tls::tls_connect;
use crate::types::{Protocol, ProxyCandidate, SourceDef};
use flate2::read::GzDecoder;
use futures::stream::{self, StreamExt};
use std::collections::HashSet;
use std::io::Read;
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024; // 4 MiB hard cap per source
const MAX_CANDIDATES_PER_CYCLE: usize = 45_000;
const FETCH_CONCURRENCY: usize = 24;

pub fn load_sources(path: &Path) -> Result<Vec<SourceDef>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
    let list: Vec<SourceDef> = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse {}: {}", path.display(), e))?;
    Ok(list)
}

#[derive(Debug)]
struct ParsedUrl {
    is_https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_url(url: &str) -> Option<ParsedUrl> {
    let (is_https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return None;
    };

    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };

    let (host, port) = if let Some(idx) = authority.rfind(':') {
        let p = authority[idx + 1..].parse::<u16>().ok();
        if let Some(port) = p {
            (authority[..idx].to_string(), port)
        } else {
            (authority.to_string(), if is_https { 443 } else { 80 })
        }
    } else {
        (authority.to_string(), if is_https { 443 } else { 80 })
    };

    if host.is_empty() {
        return None;
    }

    Some(ParsedUrl {
        is_https,
        host,
        port,
        path_and_query,
    })
}

async fn read_http_response<S: AsyncRead + Unpin>(
    mut stream: S,
) -> Result<(u16, Option<String>, bool, bool, Vec<u8>), String> {
    let mut raw = Vec::with_capacity(16 * 1024);
    let mut buf = [0u8; 8192];
    let mut header_end = None;

    loop {
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|e| format!("read error: {}", e))?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if header_end.is_none() {
            if let Some(pos) = find_double_crlf(&raw) {
                header_end = Some(pos);
            } else if raw.len() > 32 * 1024 {
                return Err("response headers too large".to_string());
            }
        }
        if let Some(h_end) = header_end {
            if raw.len().saturating_sub(h_end + 4) >= MAX_BODY_BYTES {
                break;
            }
        }
    }

    let h_end = header_end.ok_or_else(|| "incomplete HTTP headers".to_string())?;
    let header_str = String::from_utf8_lossy(&raw[..h_end]);
    let mut lines = header_str.lines();
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    let mut location = None;
    let mut is_chunked = false;
    let mut is_gzip = false;

    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "location" => location = Some(val.to_string()),
                "transfer-encoding" if val.to_ascii_lowercase().contains("chunked") => {
                    is_chunked = true;
                }
                "content-encoding" if val.to_ascii_lowercase().contains("gzip") => {
                    is_gzip = true;
                }
                _ => {}
            }
        }
    }

    let mut body = raw.split_off(h_end + 4);
    if is_chunked {
        body = decode_chunked(&body);
    }
    if is_gzip {
        let mut decoder = GzDecoder::new(&body[..]);
        let mut decoded = Vec::new();
        if decoder.read_to_end(&mut decoded).is_ok() {
            if decoded.len() > MAX_BODY_BYTES {
                decoded.truncate(MAX_BODY_BYTES);
            }
            body = decoded;
        }
    }

    Ok((status, location, is_chunked, is_gzip, body))
}

fn find_double_crlf(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n")
}

fn decode_chunked(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut pos = 0;
    while pos < input.len() {
        let Some(rel_end) = input[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let line = &input[pos..pos + rel_end];
        let hex_part = line.split(|&b| b == b';').next().unwrap_or(line);
        let hex_str = String::from_utf8_lossy(hex_part).trim().to_string();
        let Ok(chunk_len) = usize::from_str_radix(&hex_str, 16) else {
            break;
        };
        pos += rel_end + 2;
        if chunk_len == 0 || pos + chunk_len > input.len() {
            break;
        }
        let take = chunk_len.min(MAX_BODY_BYTES.saturating_sub(out.len()));
        out.extend_from_slice(&input[pos..pos + take]);
        if out.len() >= MAX_BODY_BYTES {
            break;
        }
        pos += chunk_len;
        if pos + 2 <= input.len() && &input[pos..pos + 2] == b"\r\n" {
            pos += 2;
        }
    }
    out
}

pub async fn fetch_url_text(url: &str) -> Result<String, String> {
    let mut current_url = url.to_string();

    for _hop in 0..3 {
        let parsed = parse_url(&current_url).ok_or_else(|| "invalid URL".to_string())?;
        let addr = format!("{}:{}", parsed.host, parsed.port);

        let fut = async {
            let stream = TcpStream::connect(&addr)
                .await
                .map_err(|e| format!("connect error: {}", e))?;
            let req = format!(
                "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: proxy-engine/0.1\r\nAccept: text/plain,application/json,*/*\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n",
                parsed.path_and_query, parsed.host
            );

            if parsed.is_https {
                let mut tls = tls_connect(stream, &parsed.host)
                    .await
                    .map_err(|e| format!("TLS error: {}", e))?;
                tls.write_all(req.as_bytes())
                    .await
                    .map_err(|e| format!("write error: {}", e))?;
                read_http_response(tls).await
            } else {
                let mut stream = stream;
                stream
                    .write_all(req.as_bytes())
                    .await
                    .map_err(|e| format!("write error: {}", e))?;
                read_http_response(stream).await
            }
        };

        let (status, location, _, _, body) = timeout(FETCH_TIMEOUT, fut)
            .await
            .map_err(|_| "fetch timeout".to_string())??;

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = location {
                if loc.starts_with("http://") || loc.starts_with("https://") {
                    current_url = loc;
                    continue;
                } else if loc.starts_with('/') {
                    let scheme = if parsed.is_https { "https" } else { "http" };
                    current_url = format!("{}://{}:{}{}", scheme, parsed.host, parsed.port, loc);
                    continue;
                }
            }
        }

        if status < 200 || status >= 300 {
            return Err(format!("HTTP {}", status));
        }

        return Ok(String::from_utf8_lossy(&body).into_owned());
    }

    Err("too many redirects".to_string())
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_broadcast()
        && !ip.is_multicast()
        && !ip.is_link_local()
}

pub fn parse_proxies_from_text(
    text: &str,
    default_proto: Protocol,
    source_name: &str,
    limit_per_source: usize,
) -> Vec<ProxyCandidate> {
    let mut out = Vec::new();
    let mut local_seen = HashSet::new();

    for raw_line in text.lines() {
        if out.len() >= limit_per_source {
            break;
        }
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let line_proto = if line.contains("socks5://") {
            Protocol::Socks5
        } else if line.contains("socks4://") {
            Protocol::Socks4
        } else if line.contains("http://") || line.contains("https://") {
            Protocol::Http
        } else {
            default_proto
        };

        // Extract ip:port tokens anywhere on the line (handles plain, csv, url, json-like text)
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() && out.len() < limit_per_source {
            if !bytes[i].is_ascii_digit() {
                i += 1;
                continue;
            }
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.' || bytes[i] == b':') {
                i += 1;
            }
            let token = &line[start..i];
            if let Some((ip_str, port_str)) = token.split_once(':') {
                if let (Ok(ip), Ok(port)) = (ip_str.parse::<Ipv4Addr>(), port_str.parse::<u16>()) {
                    if port > 0 && is_public_ipv4(ip) {
                        let host = ip.to_string();
                        if local_seen.insert((host.clone(), port, line_proto)) {
                            out.push(ProxyCandidate {
                                host,
                                port,
                                protocol: line_proto,
                                source: source_name.to_string(),
                            });
                        }
                    }
                }
            }
        }
    }

    // Fallback: JSON objects with separate "ip"/"host" and "port" keys
    if out.is_empty() && (text.trim_start().starts_with('[') || text.trim_start().starts_with('{')) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(text) {
            extract_json_proxies(&val, default_proto, source_name, limit_per_source, &mut local_seen, &mut out);
        }
    }

    out
}

fn extract_json_proxies(
    val: &serde_json::Value,
    default_proto: Protocol,
    source_name: &str,
    limit: usize,
    seen: &mut HashSet<(String, u16, Protocol)>,
    out: &mut Vec<ProxyCandidate>,
) {
    if out.len() >= limit {
        return;
    }
    match val {
        serde_json::Value::Array(arr) => {
            for item in arr {
                if out.len() >= limit {
                    break;
                }
                extract_json_proxies(item, default_proto, source_name, limit, seen, out);
            }
        }
        serde_json::Value::Object(map) => {
            let ip_val = map
                .get("ip")
                .or_else(|| map.get("host"))
                .or_else(|| map.get("addr"))
                .and_then(|v| v.as_str());
            let port_val = map.get("port").and_then(|v| {
                v.as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u16>().ok()))
            });
            if let (Some(ip_s), Some(port)) = (ip_val, port_val) {
                if let Ok(ip) = ip_s.trim().parse::<Ipv4Addr>() {
                    if port > 0 && is_public_ipv4(ip) {
                        let proto = map
                            .get("protocol")
                            .or_else(|| map.get("type"))
                            .and_then(|v| v.as_str())
                            .map(Protocol::from_source_str)
                            .unwrap_or(default_proto);
                        let host = ip.to_string();
                        if seen.insert((host.clone(), port, proto)) {
                            out.push(ProxyCandidate {
                                host,
                                port,
                                protocol: proto,
                                source: source_name.to_string(),
                            });
                        }
                    }
                }
            }
            for v in map.values() {
                if v.is_array() || v.is_object() {
                    extract_json_proxies(v, default_proto, source_name, limit, seen, out);
                }
            }
        }
        _ => {}
    }
}

pub async fn fetch_cycle_candidates(
    sources: &[SourceDef],
    cycle: u64,
    existing_keys: &HashSet<String>,
) -> (Vec<ProxyCandidate>, usize) {
    // Always fetch curated sources (expected <= 25,000), and rotate 2 mega-sources (> 25,000) per cycle
    let mut selected: Vec<SourceDef> = Vec::new();
    let mut mega: Vec<SourceDef> = Vec::new();

    for s in sources {
        if s.expected > 25_000 {
            mega.push(s.clone());
        } else {
            selected.push(s.clone());
        }
    }

    if !mega.is_empty() {
        let len = mega.len();
        let idx1 = (cycle as usize) % len;
        let idx2 = (cycle as usize + 1) % len;
        selected.push(mega[idx1].clone());
        if idx2 != idx1 {
            selected.push(mega[idx2].clone());
        }
    }

    let ok_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut results = stream::iter(selected.into_iter().map(|src| {
        let ok_count = Arc::clone(&ok_count);
        async move {
            let cap = if src.expected > 25_000 { 4_000 } else { 3_000 };
            match fetch_url_text(&src.url).await {
                Ok(text) => {
                    ok_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let default_proto = Protocol::from_source_str(&src.protocol);
                    parse_proxies_from_text(&text, default_proto, &src.name, cap)
                }
                Err(_) => Vec::new(),
            }
        }
    }))
    .buffer_unordered(FETCH_CONCURRENCY)
    .collect::<Vec<_>>()
    .await;

    let mut dedup = HashSet::with_capacity(MAX_CANDIDATES_PER_CYCLE);
    let mut candidates = Vec::new();

    'outer: for batch in results.drain(..) {
        for c in batch {
            let key = format!("{}://{}:{}", c.protocol.as_str(), c.host, c.port);
            if existing_keys.contains(&key) {
                continue;
            }
            if dedup.insert(key) {
                candidates.push(c);
                if candidates.len() >= MAX_CANDIDATES_PER_CYCLE {
                    break 'outer;
                }
            }
        }
    }

    (
        candidates,
        ok_count.load(std::sync::atomic::Ordering::Relaxed),
    )
}
