use crate::checker::check_proxy;
use crate::sources::{fetch_cycle_candidates, load_sources};
use crate::types::{
    now_unix, Protocol, ProtocolCounts, ProxyCandidate, ProxyEntry, ProxyFilter, ScanStats,
    SourceDef, Tier, TierCounts,
};
use futures::stream::{self, StreamExt};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore};

const MAX_LIVE_POOL: usize = 5_000;

pub struct ProxyPool {
    entries: RwLock<HashMap<String, ProxyEntry>>,
    sorted: RwLock<Vec<ProxyEntry>>,
    stats: RwLock<ScanStats>,
    rr_cursor: AtomicUsize,
    scan_notify: Notify,
    sources: Vec<SourceDef>,
    persist_path: PathBuf,
    max_concurrency: usize,
    scan_interval_secs: u64,
}

impl ProxyPool {
    pub fn new(
        sources_path: PathBuf,
        persist_path: PathBuf,
        workers: usize,
        max_concurrency: usize,
        scan_interval_secs: u64,
    ) -> Result<Arc<Self>, String> {
        let sources = load_sources(&sources_path)?;
        let mut map = HashMap::new();

        // Warm-load previous live snapshot if present
        if persist_path.exists() {
            if let Ok(raw) = std::fs::read_to_string(&persist_path) {
                if let Ok(list) = serde_json::from_str::<Vec<ProxyEntry>>(&raw) {
                    for e in list {
                        map.insert(entry_key(&e), e);
                    }
                }
            }
        }

        let mut sorted: Vec<ProxyEntry> = map.values().cloned().collect();
        sort_entries(&mut sorted);

        let now = now_unix();
        let mut stats = ScanStats {
            started_at: now,
            workers,
            max_concurrency,
            scan_interval_secs,
            sources_total: sources.len(),
            phase: "idle".to_string(),
            ..Default::default()
        };
        recompute_counts(&sorted, &mut stats);

        Ok(Arc::new(Self {
            entries: RwLock::new(map),
            sorted: RwLock::new(sorted),
            stats: RwLock::new(stats),
            rr_cursor: AtomicUsize::new(0),
            scan_notify: Notify::new(),
            sources,
            persist_path,
            max_concurrency,
            scan_interval_secs,
        }))
    }

    pub fn trigger_scan(&self) {
        self.scan_notify.notify_one();
    }

    pub fn get_stats(&self) -> ScanStats {
        self.stats.read().expect("stats lock").clone()
    }

    pub fn query_proxies(&self, filter: &ProxyFilter) -> Vec<ProxyEntry> {
        let list = self.sorted.read().expect("sorted lock");
        let mut out = Vec::new();
        for e in list.iter() {
            if !matches_filter(e, filter) {
                continue;
            }
            out.push(e.clone());
            if let Some(lim) = filter.limit {
                if out.len() >= lim {
                    break;
                }
            }
        }
        out
    }

    pub fn rotate_proxy(&self, filter: &ProxyFilter) -> Option<ProxyEntry> {
        let list = self.sorted.read().expect("sorted lock");
        let matching: Vec<&ProxyEntry> = list.iter().filter(|e| matches_filter(e, filter)).collect();
        if matching.is_empty() {
            return None;
        }
        let idx = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % matching.len();
        Some(matching[idx].clone())
    }

    pub fn random_proxy(&self, filter: &ProxyFilter) -> Option<ProxyEntry> {
        let list = self.sorted.read().expect("sorted lock");
        let matching: Vec<&ProxyEntry> = list.iter().filter(|e| matches_filter(e, filter)).collect();
        if matching.is_empty() {
            return None;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as usize)
            .unwrap_or(0);
        let idx = nanos.wrapping_add(self.rr_cursor.fetch_add(1, Ordering::Relaxed)) % matching.len();
        Some(matching[idx].clone())
    }

    fn rebuild_snapshot(&self) {
        let map = self.entries.read().expect("entries lock");
        let mut list: Vec<ProxyEntry> = map.values().cloned().collect();
        sort_entries(&mut list);
        if list.len() > MAX_LIVE_POOL {
            list.truncate(MAX_LIVE_POOL);
        }
        drop(map);

        let mut sorted = self.sorted.write().expect("sorted lock");
        *sorted = list;
        let mut stats = self.stats.write().expect("stats lock");
        recompute_counts(&sorted, &mut stats);
    }

    fn persist_to_disk(&self) {
        let snapshot = self.sorted.read().expect("sorted lock").clone();
        let tmp_path = self.persist_path.with_extension("json.tmp");
        if let Ok(json) = serde_json::to_vec(&snapshot) {
            if std::fs::write(&tmp_path, &json).is_ok() {
                let _ = std::fs::rename(&tmp_path, &self.persist_path);
            }
        }
    }

    pub async fn run_cycle(self: &Arc<Self>) {
        let cycle_start = Instant::now();
        let cycle_num = {
            let mut st = self.stats.write().expect("stats lock");
            if st.scanning {
                return;
            }
            st.cycle += 1;
            st.scanning = true;
            st.phase = "recheck_existing".to_string();
            st.evicted_dead = 0;
            st.newly_added = 0;
            st.rechecked_total = 0;
            st.rechecked_alive = 0;
            st.candidates_fetched = 0;
            st.candidates_checked = 0;
            st.cycle
        };

        let sem = Arc::new(Semaphore::new(self.max_concurrency));

        // Phase 1: Re-check 100% of existing live proxies; dead -> evict immediately, alive -> keep
        let existing: Vec<ProxyEntry> = self.entries.read().expect("entries lock").values().cloned().collect();
        if !existing.is_empty() {
            let total_existing = existing.len();
            {
                let mut st = self.stats.write().expect("stats lock");
                st.rechecked_total = total_existing;
            }

            let recheck_results = stream::iter(existing.into_iter().map(|e| {
                let sem = Arc::clone(&sem);
                async move {
                    let _permit = sem.acquire_owned().await.ok()?;
                    let key = entry_key(&e);
                    let cand = ProxyCandidate {
                        host: e.host,
                        port: e.port,
                        protocol: e.protocol,
                        source: e.source,
                    };
                    let res = check_proxy(cand, e.streak, Some(e.first_seen)).await;
                    Some((key, res))
                }
            }))
            .buffer_unordered(self.max_concurrency)
            .collect::<Vec<_>>()
            .await;

            let mut alive_kept = 0usize;
            let mut dead_evicted = 0usize;
            {
                let mut map = self.entries.write().expect("entries lock");
                for item in recheck_results.into_iter().flatten() {
                    let (key, res) = item;
                    match res {
                        Some(updated) => {
                            map.insert(key, updated);
                            alive_kept += 1;
                        }
                        None => {
                            map.remove(&key);
                            dead_evicted += 1;
                        }
                    }
                }
            }
            {
                let mut st = self.stats.write().expect("stats lock");
                st.rechecked_alive = alive_kept;
                st.evicted_dead = dead_evicted;
            }
            self.rebuild_snapshot();
        }

        // Phase 2: Fetch fresh candidates from sources.json & multi-layer filter in parallel
        {
            let mut st = self.stats.write().expect("stats lock");
            st.phase = "fetching_sources".to_string();
        }

        let existing_keys: HashSet<String> = {
            let map = self.entries.read().expect("entries lock");
            map.keys().cloned().collect()
        };

        let (candidates, sources_ok) = fetch_cycle_candidates(&self.sources, cycle_num, &existing_keys).await;
        {
            let mut st = self.stats.write().expect("stats lock");
            st.sources_fetched_ok = sources_ok;
            st.candidates_fetched = candidates.len();
            st.phase = "filtering_layers".to_string();
        }

        let checked_counter = Arc::new(AtomicUsize::new(0));
        let added_counter = Arc::new(AtomicUsize::new(0));
        let pool_ref = Arc::clone(self);

        // Background progress flusher every 2.5s so live UI/API updates smoothly while filtering
        let stop_flush = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flush_bg = Arc::clone(&stop_flush);
        let pool_bg = Arc::clone(self);
        let checked_bg = Arc::clone(&checked_counter);
        let added_bg = Arc::clone(&added_counter);

        let flush_handle = tokio::spawn(async move {
            while !stop_flush_bg.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(2500)).await;
                if stop_flush_bg.load(Ordering::Relaxed) {
                    break;
                }
                pool_bg.rebuild_snapshot();
                let mut st = pool_bg.stats.write().expect("stats lock");
                st.candidates_checked = checked_bg.load(Ordering::Relaxed);
                st.newly_added = added_bg.load(Ordering::Relaxed);
            }
        });

        stream::iter(candidates.into_iter().map(|cand| {
            let sem = Arc::clone(&sem);
            let pool = Arc::clone(&pool_ref);
            let checked = Arc::clone(&checked_counter);
            let added = Arc::clone(&added_counter);
            async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                let res = check_proxy(cand, 0, None).await;
                checked.fetch_add(1, Ordering::Relaxed);
                if let Some(entry) = res {
                    let key = entry_key(&entry);
                    let mut map = pool.entries.write().expect("entries lock");
                    if map.len() < MAX_LIVE_POOL || entry.tier <= Tier::A {
                        map.insert(key, entry);
                        added.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }))
        .buffer_unordered(self.max_concurrency)
        .collect::<Vec<()>>()
        .await;

        stop_flush.store(true, Ordering::Relaxed);
        let _ = flush_handle.await;

        // Enforce cap on entries map too so HashMap memory never grows unbounded
        {
            let mut map = self.entries.write().expect("entries lock");
            if map.len() > MAX_LIVE_POOL {
                let mut list: Vec<ProxyEntry> = map.values().cloned().collect();
                sort_entries(&mut list);
                list.truncate(MAX_LIVE_POOL);
                map.clear();
                for e in list {
                    map.insert(entry_key(&e), e);
                }
            }
        }

        self.rebuild_snapshot();
        self.persist_to_disk();

        let now = now_unix();
        let dur_ms = cycle_start.elapsed().as_millis() as u64;
        {
            let mut st = self.stats.write().expect("stats lock");
            st.scanning = false;
            st.phase = "idle".to_string();
            st.candidates_checked = checked_counter.load(Ordering::Relaxed);
            st.newly_added = added_counter.load(Ordering::Relaxed);
            st.last_scan_at = Some(now);
            st.last_scan_duration_ms = dur_ms;
            st.next_scan_at = Some(now + self.scan_interval_secs);
        }

        let st = self.get_stats();
        println!(
            "[Cycle #{}] done in {}ms | alive={} (S:{} A:{} B:{} C:{}) | rechecked={}/{} evicted={} added={}",
            st.cycle,
            dur_ms,
            st.alive_total,
            st.tier_counts.s,
            st.tier_counts.a,
            st.tier_counts.b,
            st.tier_counts.c,
            st.rechecked_alive,
            st.rechecked_total,
            st.evicted_dead,
            st.newly_added
        );
    }

    pub async fn run_scheduler(self: Arc<Self>) {
        loop {
            self.run_cycle().await;
            let wait = Duration::from_secs(self.scan_interval_secs);
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = self.scan_notify.notified() => {}
            }
        }
    }
}

fn entry_key(e: &ProxyEntry) -> String {
    format!("{}://{}:{}", e.protocol.as_str(), e.host, e.port)
}

fn sort_entries(list: &mut Vec<ProxyEntry>) {
    list.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| {
                a.google_ms
                    .unwrap_or(a.latency_ms + 5000)
                    .cmp(&b.google_ms.unwrap_or(b.latency_ms + 5000))
            })
            .then_with(|| a.address.cmp(&b.address))
    });
}

fn recompute_counts(list: &[ProxyEntry], stats: &mut ScanStats) {
    let mut tiers = TierCounts::default();
    let mut protos = ProtocolCounts::default();
    for e in list {
        match e.tier {
            Tier::S => tiers.s += 1,
            Tier::A => tiers.a += 1,
            Tier::B => tiers.b += 1,
            Tier::C => tiers.c += 1,
        }
        match e.protocol {
            Protocol::Http => {
                protos.http += 1;
                if e.https_ok {
                    protos.https += 1;
                }
            }
            Protocol::Socks4 => protos.socks4 += 1,
            Protocol::Socks5 => protos.socks5 += 1,
        }
    }
    stats.alive_total = list.len();
    stats.tier_counts = tiers;
    stats.protocol_counts = protos;
}

fn matches_filter(e: &ProxyEntry, f: &ProxyFilter) -> bool {
    if !f.tiers.is_empty() && !f.tiers.contains(&e.tier) {
        return false;
    }
    if f.require_https && !e.https_ok {
        return false;
    }
    if !f.protocols.is_empty() && !f.protocols.contains(&e.protocol) {
        return false;
    }
    if let Some(max_ms) = f.max_ms {
        let ping = e.google_ms.unwrap_or(e.latency_ms);
        if ping > max_ms {
            return false;
        }
    }
    true
}
