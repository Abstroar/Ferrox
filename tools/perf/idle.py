#!/usr/bin/env python3
"""What ferrox runs and sends when nobody is using it.

Starts a release build on a fresh throwaway profile, shows a local page, leaves
it alone, and reports:

  * every process in its tree, with role and USS, and when each first appeared;
  * every request the WebView2 browser process makes and the hosts it goes to,
    from a Chromium net log (`--log-net-log`), with the tree's open sockets
    polled as a cross-check;
  * the size on disk of the profile folder afterwards, and of the runtime.

Writes target/perf/idle-<time>-<label>.json (and .netlog.json) and prints a
summary. The profile is deleted at the end; nothing else is touched.

    python tools/perf/idle.py                            # build, 60 s, report
    python tools/perf/idle.py --runs 2 --no-build
    python tools/perf/idle.py --idle 900                 # do late services start?
    python tools/perf/idle.py --label no-bg --browser-args=--disable-background-networking

`--browser-args` goes to WebView2 through WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS,
so no product code changes; the browser process's real command line is in the
report, to show how they combined with the ones wry passes.

Needs Python 3.9+ and psutil 6 or later. Windows only, like run.py. The socket
cross-check sees TCP only: psutil gives no remote address for UDP, so not QUIC.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import shutil
import subprocess
import sys
import threading
import time
import uuid
from pathlib import Path
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
from run import MB, ROOT, Mcp, role, serve_pages, tabs  # noqa: E402  (checks for psutil)

import psutil  # noqa: E402

LOCAL = {"127.0.0.1", "localhost", "::1", "[::1]", ""}


def dir_size(path: Path) -> int:
    total = 0
    for base, _, files in os.walk(path):
        for f in files:
            try:
                total += os.path.getsize(os.path.join(base, f))
            except OSError:
                pass
    return total


def breakdown(path: Path, depth: int = 3, floor: int = 100 * 1024) -> dict[str, float]:
    """MB per folder or file, down to `depth` levels, for entries over `floor` bytes."""
    out: dict[str, float] = {}

    def walk(p: Path, level: int):
        for c in p.iterdir():
            size = dir_size(c) if c.is_dir() else c.stat().st_size
            if size < floor:
                continue
            out[str(c.relative_to(path)).replace("\\", "/")] = round(size / MB, 2)
            if c.is_dir() and level < depth:
                walk(c, level + 1)

    if path.exists():
        walk(path, 1)
    return dict(sorted(out.items()))


def components(profile_dir: Path) -> list[dict]:
    """What the component updater has installed: every folder with a manifest."""
    out = []
    web = profile_dir / "EBWebView"
    for m in sorted(web.glob("*/manifest.json")) + sorted(web.glob("*/*/manifest.json")):
        try:
            j = json.loads(m.read_text(encoding="utf-8-sig"))
        except (OSError, ValueError):
            continue
        out.append({"folder": str(m.parent.relative_to(web)).replace("\\", "/"),
                    "name": j.get("name"), "version": j.get("version"),
                    "kb": round(dir_size(m.parent) / 1024, 1)})
    return out


# ── Processes and sockets ─────────────────────────────────────────────────────


class Watch(threading.Thread):
    """Polls the tree of `pid`: every process ever seen, and every remote address."""

    def __init__(self, pid: int, marker: str, t0: float):
        super().__init__(daemon=True)
        self.pid, self.marker, self.t0 = pid, marker, t0
        self.seen: dict[tuple[int, float], dict] = {}
        self.handles: dict[tuple[int, float], psutil.Process] = {}
        self.sockets: dict[tuple[str, str], dict] = {}
        self.stop = threading.Event()

    def procs(self) -> list[psutil.Process]:
        try:
            root = psutil.Process(self.pid)
            return [root] + root.children(recursive=True)
        except psutil.Error:
            return []

    def poll(self):
        for p in self.procs():
            try:
                key = (p.pid, p.create_time())
                now = time.perf_counter() - self.t0
                if key not in self.seen:
                    cmd = p.cmdline()
                    self.handles[key] = p
                    self.seen[key] = {"pid": p.pid, "role": role(p), "first_s": round(now, 1),
                                      "cmdline": cmd}
                e = self.seen[key]
                e["last_s"] = round(now, 1)
                for c in p.net_connections(kind="inet"):
                    if c.raddr and c.raddr.ip not in LOCAL:
                        proto = "tcp" if c.type == 1 else "udp"
                        addr = f"{c.raddr.ip}:{c.raddr.port}"
                        self.sockets.setdefault((proto, addr), {
                            "proto": proto, "remote": addr, "role": e["role"],
                            "first_s": round(now, 1)})
            except psutil.Error:
                pass

    def run(self):
        while not self.stop.is_set():
            self.poll()
            self.stop.wait(0.5)

    def sample(self) -> list[dict]:
        out = []
        for p in self.procs():
            try:
                full = p.memory_full_info()
                out.append({"pid": p.pid, "role": role(p), "uss_mb": round(full.uss / MB, 1),
                            "private_mb": round(full.private / MB, 1)})
            except psutil.Error:
                pass
        return sorted(out, key=lambda p: -p["uss_mb"])


# ── Net log ───────────────────────────────────────────────────────────────────


def load_netlog(path: Path) -> dict | None:
    """The log as JSON. One whose writer was killed lacks its end; close it."""
    if not path.exists():
        return None
    text = path.read_text(encoding="utf-8", errors="replace")
    try:
        return json.loads(text)
    except ValueError:
        cut = text.rfind("},\n")
        if cut < 0:
            return None
        try:
            return json.loads(text[: cut + 1] + "]}")
        except ValueError:
            return None


def read_netlog(path: Path) -> dict:
    log = load_netlog(path)
    if log is None:
        return {"error": "no readable net log", "hosts": {}, "requests": [], "dns": [], "connects": []}
    names = {v: k for k, v in log["constants"]["logEventTypes"].items()}
    events = log.get("events", [])
    t0 = min((int(e["time"]) for e in events), default=0)
    requests: dict[tuple[int, str], dict] = {}
    dns: dict[str, float] = {}
    connects: dict[str, float] = {}
    raw: dict[int, int] = {}
    decoded: dict[int, int] = {}
    for e in events:
        kind = names.get(e["type"], "")
        p = e.get("params") or {}
        sid = e["source"]["id"]
        t = round((int(e["time"]) - t0) / 1000, 1)
        url = p.get("url")
        if url and (kind.startswith("URL_REQUEST_START") or kind.startswith("WEB")):
            if urlsplit(url).scheme in ("http", "https", "ws", "wss"):
                requests.setdefault((sid, url), {"id": sid, "t_s": t, "method": p.get("method", ""),
                                                 "url": url.split("?")[0]})
        if kind.startswith("HOST_RESOLVER") and isinstance(p.get("host"), str):
            dns.setdefault(p["host"], t)
        if kind in ("TCP_CONNECT_ATTEMPT", "UDP_CONNECT", "QUIC_SESSION") and p.get("address"):
            connects.setdefault(p["address"], t)
        # Chromium logs the first only for a compressed body.
        if kind == "URL_REQUEST_JOB_BYTES_READ":
            raw[sid] = raw.get(sid, 0) + p.get("byte_count", 0)
        if kind == "URL_REQUEST_JOB_FILTERED_BYTES_READ":
            decoded[sid] = decoded.get(sid, 0) + p.get("byte_count", 0)
    hosts: dict[str, dict] = {}
    # A redirected request is one source with several URLs: its bytes are the last's.
    last = {r["id"]: r["url"] for r in requests.values()}
    for r in requests.values():
        host = urlsplit(r["url"]).hostname or ""
        if host in LOCAL:
            continue
        h = hosts.setdefault(host, {"requests": 0, "first_s": r["t_s"], "bytes_in": 0, "paths": []})
        h["requests"] += 1
        h["first_s"] = min(h["first_s"], r["t_s"])
        if last[r["id"]] == r["url"]:
            h["bytes_in"] += raw.get(r["id"], decoded.get(r["id"], 0))
        path_ = urlsplit(r["url"]).path
        if path_ not in h["paths"] and len(h["paths"]) < 12:
            h["paths"].append(path_)
    return {
        "hosts": dict(sorted(hosts.items())),
        "requests": sorted((r for r in requests.values()
                            if (urlsplit(r["url"]).hostname or "") not in LOCAL),
                           key=lambda r: r["t_s"]),
        "dns": sorted(dns),
        "connects": sorted(a for a in connects if not a.startswith(("127.", "[::1]"))),
        "span_s": round((max((int(e["time"]) for e in events), default=0) - t0) / 1000, 1),
    }


# ── One run ───────────────────────────────────────────────────────────────────


def tabs_ready(m: Mcp):
    """Handshake, then wait until the window and first tab exist."""
    m.call("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                          "clientInfo": {"name": "ferrox-idle", "version": "1"}})
    deadline = time.perf_counter() + 60
    while True:
        try:
            tabs(m)
            return
        except RuntimeError:
            if time.perf_counter() > deadline:
                raise
            time.sleep(0.1)


def run_once(args, exe: Path, n: int) -> dict:
    out_dir = ROOT / "target" / "perf"
    out_dir.mkdir(parents=True, exist_ok=True)
    stamp = dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    name = f"idle-{stamp}-{args.label}-{n}"
    profile = f"idle-{uuid.uuid4().hex[:10]}"
    # Where ferrox_config::profile_dir puts it.
    profile_dir = Path(os.environ["APPDATA"]) / "ferrox" / "profiles" / profile
    if profile_dir.exists():
        sys.exit(f"{profile_dir} already exists")
    netlog = out_dir / f"{name}.netlog.json"

    extra = f'--log-net-log="{netlog}" --net-log-capture-mode=Default'
    if args.browser_args:
        extra += " " + args.browser_args
    os.environ["WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"] = extra

    srv, base = serve_pages()
    report = {"label": args.label, "browser_args": args.browser_args, "idle_s": args.idle,
              "url": args.url, "warm_s": args.warm,
              "when": dt.datetime.now().isoformat(timespec="seconds"), "profile": profile}
    m = watch = None
    try:
        if args.warm:
            # A first start, so the measured one is of a profile that has run before.
            w = Mcp(exe, profile, out_dir / f"{name}.warm.log", out_dir / f"{name}.trace.json")
            try:
                tabs_ready(w)
                time.sleep(args.warm)
                pids = [w.proc] + psutil.Process(w.proc.pid).children(recursive=True)
                w.close()
                psutil.wait_procs(pids[1:], timeout=20)
            finally:
                if w.proc.poll() is None:
                    w.proc.kill()
            netlog.unlink(missing_ok=True)
        m = Mcp(exe, profile, out_dir / f"{name}.log", out_dir / f"{name}.trace.json")
        watch = Watch(m.proc.pid, profile, m.t0)
        watch.start()
        tabs_ready(m)
        if not args.blank:
            m.tool("browser_navigate", {"url": args.url or f"{base}/small"})
        print(f"  {name}: idle {args.idle:.0f}s", file=sys.stderr, flush=True)
        time.sleep(args.idle)

        procs = watch.sample()
        report["processes"] = procs
        report["total_uss_mb"] = round(sum(p["uss_mb"] for p in procs), 1)
        watch.stop.set()
        watch.join()
        for e in watch.seen.values():
            cmd = e["cmdline"]
            if e["role"] == "webview-browser":
                report["browser_cmdline"] = cmd[1:]
                report["runtime_dir"] = str(Path(cmd[0]).parent)
        report["seen"] = [{k: v for k, v in e.items() if k != "cmdline"}
                          for e in sorted(watch.seen.values(), key=lambda e: e["first_s"])]
        report["sockets"] = sorted(watch.sockets.values(), key=lambda s: s["first_s"])
        m.close()
    finally:
        if watch:
            watch.stop.set()
        if m and m.proc.poll() is None:
            m.proc.kill()
        if watch:
            # Only processes seen in our own tree; psutil refuses a reused PID.
            _, alive = psutil.wait_procs(list(watch.handles.values()), timeout=20)
            report["left_after_exit"] = len(alive)
            for p in alive:
                try:
                    p.kill()
                except psutil.Error:
                    pass
            psutil.wait_procs(alive, timeout=5)
        srv.shutdown()
        if profile_dir.exists():
            report["profile_mb"] = round(dir_size(profile_dir) / MB, 1)
            report["profile_breakdown_mb"] = breakdown(profile_dir)
            report["components"] = components(profile_dir)
            for _ in range(20):
                shutil.rmtree(profile_dir, ignore_errors=True)
                if not profile_dir.exists():
                    break
                time.sleep(0.5)
        report["profile_deleted"] = not profile_dir.exists()

    if "runtime_dir" in report:
        report["runtime_mb"] = round(dir_size(Path(report["runtime_dir"])) / MB, 1)
    report["net"] = read_netlog(netlog)
    path = out_dir / f"{name}.json"
    path.write_text(json.dumps(report, indent=2))
    report["_path"] = str(path)
    return report


def summary(r: dict) -> str:
    lines = [f"== {r['label']} · idle {r['idle_s']:.0f}s · {r['when']}",
             f"processes {len(r['processes'])}, total USS {r['total_uss_mb']} MB, "
             f"profile {r.get('profile_mb')} MB (deleted: {r['profile_deleted']}), "
             f"runtime {r.get('runtime_mb')} MB, left after exit {r.get('left_after_exit')}"]
    for p in r["processes"]:
        lines.append(f"  {p['role']:36} {p['uss_mb']:7.1f} MB  pid {p['pid']}")
    now = {p["pid"] for p in r["processes"]}
    for p in r["seen"]:
        if p["pid"] not in now:
            lines.append(f"  (exited) {p['role']}  {p['first_s']}s to {p['last_s']}s")
    for c in r.get("components", []):
        lines.append(f"  component {c['folder']:40} {c['name']} {c['version']}  {c['kb']} KB")
    net = r["net"]
    lines.append(f"remote requests {len(net['requests'])}, hosts {len(net['hosts'])}"
                 + (f"  [{net['error']}]" if "error" in net else ""))
    for host, h in net["hosts"].items():
        lines.append(f"  {host:48} {h['requests']:3} req  first {h['first_s']}s  {h['bytes_in']} B in")
    lines.append(f"dns names: {', '.join(net['dns'])}")
    lines.append(f"polled sockets: {len(r['sockets'])} "
                 + ", ".join(f"{s['proto']} {s['remote']}" for s in r["sockets"]))
    lines.append("browser args: " + " ".join(
        a for a in r.get("browser_cmdline", []) if "features" in a or "disable" in a or "autoplay" in a))
    lines.append(f"full report: {r['_path']}")
    return "\n".join(lines)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--exe", help="binary to run instead of building one")
    ap.add_argument("--no-build", action="store_true", help="use the binary already built")
    ap.add_argument("--idle", type=float, default=60, help="seconds to leave the browser alone")
    ap.add_argument("--runs", type=int, default=2, help="runs, each on a new profile")
    ap.add_argument("--label", default="default", help="name of this configuration, for the files")
    ap.add_argument("--browser-args", default="", help="extra WebView2 browser arguments")
    ap.add_argument("--blank", action="store_true", help="stay on about:blank, load no page")
    ap.add_argument("--url", help="page to show instead of the local one")
    ap.add_argument("--warm", type=float, default=0,
                    help="start once for this many seconds first, and measure the second start")
    args = ap.parse_args()

    exe = Path(args.exe) if args.exe else ROOT / "target" / "release" / "ferrox.exe"
    if not args.no_build and not args.exe:
        subprocess.run(["cargo", "build", "--release", "--bin", "ferrox"], cwd=ROOT, check=True,
                       env=dict(os.environ, CARGO_INCREMENTAL="0"))
    if not exe.exists():
        sys.exit(f"no binary at {exe}")
    for n in range(1, args.runs + 1):
        print(summary(run_once(args, exe, n)), flush=True)


if __name__ == "__main__":
    main()
