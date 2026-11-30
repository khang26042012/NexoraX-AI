mod checker;
mod pool;
mod server;
mod sources;
mod tls;
mod types;

use crate::pool::ProxyPool;
use std::path::PathBuf;
use std::sync::Arc;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default)
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default)
}

fn env_u16(key: &str, default: u16) -> u16 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default)
}

fn main() {
    let workers = env_usize("WORKERS", 7);
    let max_concurrency = env_usize("MAX_CONCURRENCY", 900);
    let scan_interval_secs = env_u64("SCAN_INTERVAL_SECS", 300);
    let port = env_u16("PORT", 26425);

    let sources_path = PathBuf::from(
        std::env::var("SOURCES_PATH").unwrap_or_else(|_| "sources.json".to_string()),
    );
    let persist_path = PathBuf::from(
        std::env::var("PERSIST_PATH").unwrap_or_else(|_| "proxies_live.json".to_string()),
    );

    println!(
        "[Boot] Rust Proxy Engine | workers={} | max_concurrency={} | interval={}s | port={}",
        workers, max_concurrency, scan_interval_secs, port
    );

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_name("proxy-worker")
        .enable_all()
        .build()
        .expect("failed to build 7-core Tokio runtime");

    runtime.block_on(async move {
        let pool = ProxyPool::new(
            sources_path,
            persist_path,
            workers,
            max_concurrency,
            scan_interval_secs,
        )
        .expect("failed to initialize ProxyPool");

        let sched_pool = Arc::clone(&pool);
        tokio::spawn(async move {
            sched_pool.run_scheduler().await;
        });

        if let Err(err) = server::serve(port, pool).await {
            eprintln!("[Fatal] {}", err);
            std::process::exit(1);
        }
    });
}
