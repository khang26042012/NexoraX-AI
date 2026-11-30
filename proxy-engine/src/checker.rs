use crate::tls::tls_connect;
use crate::types::{now_unix, Protocol, ProxyCandidate, ProxyEntry, Tier};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const LAYER1_TIMEOUT: Duration = Duration::from_millis(1800);
const LAYER2_TIMEOUT: Duration = Duration::from_millis(2800);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1200);

pub async fn open_tunnel(
    proxy_host: &str,
    proxy_port: u16,
    protocol: Protocol,
    target_host: &str,
    target_port: u16,
    dur: Duration,
) -> Result<TcpStream, String> {
    let proxy_addr = format!("{}:{}", proxy_host, proxy_port);
    timeout(dur, async {
        let mut stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(&proxy_addr))
            .await
            .map_err(|_| "tcp connect timeout".to_string())?
            .map_err(|e| format!("tcp connect: {}", e))?;
        let _ = stream.set_nodelay(true);

        match protocol {
            Protocol::Http => {
                let req = format!(
                    "CONNECT {}:{} HTTP/1.1\r\nHost: {}:{}\r\nProxy-Connection: keep-alive\r\n\r\n",
                    target_host, target_port, target_host, target_port
                );
                stream
                    .write_all(req.as_bytes())
                    .await
                    .map_err(|e| format!("connect write: {}", e))?;
                let head = read_http_head(&mut stream, 2048).await?;
                let first_line = head.lines().next().unwrap_or("");
                if !first_line.contains(" 200") {
                    return Err(format!("CONNECT rejected: {}", first_line));
                }
            }
            Protocol::Socks5 => {
                socks5_handshake(&mut stream, target_host, target_port).await?;
            }
            Protocol::Socks4 => {
                socks4_handshake(&mut stream, target_host, target_port).await?;
            }
        }
        Ok(stream)
    })
    .await
    .map_err(|_| "tunnel timeout".to_string())?
}

async fn socks5_handshake(
    stream: &mut TcpStream,
    target_host: &str,
    target_port: u16,
) -> Result<(), String> {
    // Greeting: VER=5, NMETHODS=1, NO AUTH=0
    stream
        .write_all(&[0x05, 0x01, 0x00])
        .await
        .map_err(|e| format!("socks5 greet: {}", e))?;
    let mut resp = [0u8; 2];
    stream
        .read_exact(&mut resp)
        .await
        .map_err(|e| format!("socks5 greet read: {}", e))?;
    if resp[0] != 0x05 || resp[1] != 0x00 {
        return Err("socks5 auth rejected".to_string());
    }

    let mut req = Vec::with_capacity(64);
    req.extend_from_slice(&[0x05, 0x01, 0x00]); // VER, CONNECT, RSV
    if let Ok(ip) = target_host.parse::<Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&ip.octets());
    } else {
        let host_bytes = target_host.as_bytes();
        if host_bytes.len() > 255 {
            return Err("hostname too long".to_string());
        }
        req.push(0x03);
        req.push(host_bytes.len() as u8);
        req.extend_from_slice(host_bytes);
    }
    req.extend_from_slice(&target_port.to_be_bytes());

    stream
        .write_all(&req)
        .await
        .map_err(|e| format!("socks5 req write: {}", e))?;

    let mut hdr = [0u8; 4];
    stream
        .read_exact(&mut hdr)
        .await
        .map_err(|e| format!("socks5 resp read: {}", e))?;
    if hdr[0] != 0x05 || hdr[1] != 0x00 {
        return Err(format!("socks5 connect failed code={}", hdr[1]));
    }
    match hdr[3] {
        0x01 => {
            let mut rest = [0u8; 6];
            stream
                .read_exact(&mut rest)
                .await
                .map_err(|e| format!("socks5 bind4: {}", e))?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| format!("socks5 binddom len: {}", e))?;
            let mut rest = vec![0u8; len[0] as usize + 2];
            stream
                .read_exact(&mut rest)
                .await
                .map_err(|e| format!("socks5 binddom: {}", e))?;
        }
        0x04 => {
            let mut rest = [0u8; 18];
            stream
                .read_exact(&mut rest)
                .await
                .map_err(|e| format!("socks5 bind6: {}", e))?;
        }
        _ => return Err("socks5 invalid ATYP".to_string()),
    }
    Ok(())
}

async fn socks4_handshake(
    stream: &mut TcpStream,
    target_host: &str,
    target_port: u16,
) -> Result<(), String> {
    let mut req = Vec::with_capacity(64);
    req.push(0x04);
    req.push(0x01); // CONNECT
    req.extend_from_slice(&target_port.to_be_bytes());
    if let Ok(ip) = target_host.parse::<Ipv4Addr>() {
        req.extend_from_slice(&ip.octets());
        req.push(0x00); // empty USERID
    } else {
        // SOCKS4a: 0.0.0.1 + USERID NUL + HOST NUL
        req.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        req.push(0x00);
        req.extend_from_slice(target_host.as_bytes());
        req.push(0x00);
    }

    stream
        .write_all(&req)
        .await
        .map_err(|e| format!("socks4 req write: {}", e))?;

    let mut resp = [0u8; 8];
    stream
        .read_exact(&mut resp)
        .await
        .map_err(|e| format!("socks4 resp read: {}", e))?;
    if resp[1] != 0x5A {
        return Err(format!("socks4 rejected code={}", resp[1]));
    }
    Ok(())
}

async fn read_http_head(stream: &mut TcpStream, max_bytes: usize) -> Result<String, String> {
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 512];
    while buf.len() < max_bytes {
        let n = stream
            .read(&mut tmp)
            .await
            .map_err(|e| format!("http head read: {}", e))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    if buf.is_empty() {
        return Err("empty response".to_string());
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn is_http_204(head: &str) -> bool {
    let first = head.lines().next().unwrap_or("");
    first.starts_with("HTTP/1.") && first.contains(" 204")
}

async fn layer1_check(host: &str, port: u16, protocol: Protocol) -> Option<u32> {
    let start = Instant::now();
    let res = timeout(LAYER1_TIMEOUT, async {
        match protocol {
            Protocol::Http => {
                let addr = format!("{}:{}", host, port);
                let mut stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(&addr))
                    .await
                    .ok()?
                    .ok()?;
                let _ = stream.set_nodelay(true);
                let req = "GET http://connectivitycheck.gstatic.com/generate_204 HTTP/1.1\r\nHost: connectivitycheck.gstatic.com\r\nUser-Agent: Mozilla/5.0\r\nConnection: close\r\n\r\n";
                stream.write_all(req.as_bytes()).await.ok()?;
                let head = read_http_head(&mut stream, 1024).await.ok()?;
                if is_http_204(&head) {
                    Some(())
                } else {
                    None
                }
            }
            Protocol::Socks4 | Protocol::Socks5 => {
                // Use reliable public Anycast IP 142.250.185.78 / domain connectivitycheck.gstatic.com
                let mut stream = open_tunnel(
                    host,
                    port,
                    protocol,
                    "connectivitycheck.gstatic.com",
                    80,
                    LAYER1_TIMEOUT,
                )
                .await
                .ok()?;
                let req = "GET /generate_204 HTTP/1.1\r\nHost: connectivitycheck.gstatic.com\r\nUser-Agent: Mozilla/5.0\r\nConnection: close\r\n\r\n";
                stream.write_all(req.as_bytes()).await.ok()?;
                let head = read_http_head(&mut stream, 1024).await.ok()?;
                if is_http_204(&head) {
                    Some(())
                } else {
                    None
                }
            }
        }
    })
    .await;

    match res {
        Ok(Some(())) => Some(start.elapsed().as_millis().max(1) as u32),
        _ => None,
    }
}

async fn layer2_google_https(host: &str, port: u16, protocol: Protocol) -> Option<u32> {
    let start = Instant::now();
    let res = timeout(LAYER2_TIMEOUT, async {
        let stream = open_tunnel(host, port, protocol, "www.google.com", 443, LAYER2_TIMEOUT)
            .await
            .ok()?;
        let mut tls = tls_connect(stream, "www.google.com").await.ok()?;
        let req = "GET /generate_204 HTTP/1.1\r\nHost: www.google.com\r\nUser-Agent: Mozilla/5.0\r\nConnection: close\r\n\r\n";
        tls.write_all(req.as_bytes()).await.ok()?;

        let mut buf = [0u8; 512];
        let n = tls.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        let head = String::from_utf8_lossy(&buf[..n]);
        if is_http_204(&head) {
            Some(())
        } else {
            None
        }
    })
    .await;

    match res {
        Ok(Some(())) => Some(start.elapsed().as_millis().max(1) as u32),
        _ => None,
    }
}

pub fn score_tier(https_ok: bool, latency_ms: u32, google_ms: Option<u32>, streak: u32) -> (Tier, u8) {
    let tier = match (https_ok, google_ms) {
        (true, Some(gms)) if gms <= 300 => Tier::S,
        (true, Some(gms)) if gms <= 800 => Tier::A,
        (true, Some(gms)) if gms <= 2000 => Tier::B,
        (false, _) if latency_ms <= 700 => Tier::B,
        _ => Tier::C,
    };

    let base: i32 = match tier {
        Tier::S => 78,
        Tier::A => 60,
        Tier::B => 42,
        Tier::C => 22,
    };
    let effective_ms = google_ms.unwrap_or(latency_ms) as i32;
    let speed_bonus = ((2000 - effective_ms.min(2000)) / 120).clamp(0, 16);
    let https_bonus = if https_ok { 4 } else { 0 };
    let streak_bonus = (streak.min(10) as i32) / 2;
    let score = (base + speed_bonus + https_bonus + streak_bonus).clamp(1, 100) as u8;

    (tier, score)
}

pub async fn check_proxy(
    cand: ProxyCandidate,
    prev_streak: u32,
    prev_first_seen: Option<u64>,
) -> Option<ProxyEntry> {
    // Layer 1: Alive & Usable (HTTP 204)
    let latency_ms = layer1_check(&cand.host, cand.port, cand.protocol).await?;

    // Layer 2: HTTPS Tunnel + Google 204 Ping
    let google_ms = layer2_google_https(&cand.host, cand.port, cand.protocol).await;
    let https_ok = google_ms.is_some();

    let streak = prev_streak.saturating_add(1);
    let (tier, score) = score_tier(https_ok, latency_ms, google_ms, streak);
    let now = now_unix();

    Some(ProxyEntry {
        address: format!("{}:{}", cand.host, cand.port),
        host: cand.host,
        port: cand.port,
        protocol: cand.protocol,
        https_ok,
        tier,
        score,
        latency_ms,
        google_ms,
        source: cand.source,
        streak,
        first_seen: prev_first_seen.unwrap_or(now),
        last_checked: now,
    })
}
