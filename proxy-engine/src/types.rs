use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Http,
    Socks4,
    Socks5,
}

impl Protocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            Protocol::Http => "http",
            Protocol::Socks4 => "socks4",
            Protocol::Socks5 => "socks5",
        }
    }

    pub fn from_source_str(s: &str) -> Self {
        let lower = s.trim().to_ascii_lowercase();
        if lower.contains("socks5") {
            Protocol::Socks5
        } else if lower.contains("socks4") {
            Protocol::Socks4
        } else {
            Protocol::Http
        }
    }

    pub fn proxy_uri(&self, host: &str, port: u16) -> String {
        format!("{}://{}:{}", self.as_str(), host, port)
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Tier {
    S,
    A,
    B,
    C,
}

impl Tier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Tier::S => "S",
            Tier::A => "A",
            Tier::B => "B",
            Tier::C => "C",
        }
    }

    pub fn parse_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "S" => Some(Tier::S),
            "A" => Some(Tier::A),
            "B" => Some(Tier::B),
            "C" => Some(Tier::C),
            _ => None,
        }
    }

    pub fn matches_min(&self, min_tier: Tier) -> bool {
        *self <= min_tier
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SourceDef {
    pub id: u32,
    pub name: String,
    pub protocol: String,
    pub url: String,
    #[serde(default)]
    pub expected: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProxyCandidate {
    pub host: String,
    pub port: u16,
    pub protocol: Protocol,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyEntry {
    pub address: String,
    pub host: String,
    pub port: u16,
    pub protocol: Protocol,
    pub https_ok: bool,
    pub tier: Tier,
    pub score: u8,
    pub latency_ms: u32,
    pub google_ms: Option<u32>,
    pub source: String,
    pub streak: u32,
    pub first_seen: u64,
    pub last_checked: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TierCounts {
    #[serde(rename = "S")]
    pub s: usize,
    #[serde(rename = "A")]
    pub a: usize,
    #[serde(rename = "B")]
    pub b: usize,
    #[serde(rename = "C")]
    pub c: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProtocolCounts {
    pub http: usize,
    pub https: usize,
    pub socks4: usize,
    pub socks5: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanStats {
    pub started_at: u64,
    pub workers: usize,
    pub max_concurrency: usize,
    pub scan_interval_secs: u64,
    pub sources_total: usize,
    pub sources_fetched_ok: usize,
    pub cycle: u64,
    pub scanning: bool,
    pub phase: String,
    pub candidates_fetched: usize,
    pub candidates_checked: usize,
    pub rechecked_total: usize,
    pub rechecked_alive: usize,
    pub evicted_dead: usize,
    pub newly_added: usize,
    pub alive_total: usize,
    pub tier_counts: TierCounts,
    pub protocol_counts: ProtocolCounts,
    pub last_scan_at: Option<u64>,
    pub last_scan_duration_ms: u64,
    pub next_scan_at: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct ProxyFilter {
    pub tiers: Vec<Tier>,
    pub protocols: Vec<Protocol>,
    pub require_https: bool,
    pub max_ms: Option<u32>,
    pub limit: Option<usize>,
}
