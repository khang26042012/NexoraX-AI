import os
import stat
import sys

BIN_PATH = "/home/container/proxy-engine"

def main() -> None:
    if not os.path.exists(BIN_PATH):
        print(f"[Launcher] Missing binary at {BIN_PATH}", file=sys.stderr, flush=True)
        sys.exit(1)

    os.chmod(BIN_PATH, stat.S_IRWXU | stat.S_IRGRP | stat.S_IXGRP | stat.S_IROTH | stat.S_IXOTH)

    os.environ.setdefault("PORT", "26425")
    os.environ.setdefault("WORKERS", "7")
    os.environ.setdefault("MAX_CONCURRENCY", "900")
    os.environ.setdefault("SCAN_INTERVAL_SECS", "300")
    os.environ.setdefault("SOURCES_PATH", "/home/container/sources.json")
    os.environ.setdefault("PERSIST_PATH", "/home/container/proxies_live.json")

    print(f"[Launcher] Executing {BIN_PATH} (WORKERS={os.environ['WORKERS']}, PORT={os.environ['PORT']})", flush=True)
    os.execv(BIN_PATH, [BIN_PATH])

if __name__ == "__main__":
    main()
