#!/usr/bin/env python3
"""Profile ferrox: start-up, idle cost, tool latency, memory per tab, leaks.

Runs a `profiling` build of the browser under MCP, drives a fixed scenario against
pages served from this script (no network, so runs compare), and measures:

  * the whole process tree from outside (psutil): ferrox itself and every
    WebView2 process under it, by role, as USS (memory only that process
    holds, so the processes add up without counting shared pages twice),
    working set, private bytes, CPU time, threads and handles;
  * the shell from inside, from the `tracing` spans it records into a
    Chrome trace (FERROX_TRACE): frame, tick and command timings, and when
    the first frame was drawn. Open the trace at https://ui.perfetto.dev.

Writes target/perf/<time>.json (and .trace.json) and prints a summary.
See docs/performance.md.

    python tools/perf/run.py                    # build release, run, report
    python tools/perf/run.py --compare tools/perf/baseline.json
    python tools/perf/run.py --save-baseline    # make this run the baseline

Needs Python 3.9+ and psutil (`pip install psutil`). Windows only for now:
the process roles are WebView2's.
"""

from __future__ import annotations

import argparse
import datetime as dt
import http.server
import json
import os
import platform
import queue
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

try:
    import psutil
except ImportError:
    sys.exit("needs psutil: pip install psutil")

ROOT = Path(__file__).resolve().parents[2]
BASELINE = ROOT / "tools" / "perf" / "baseline.json"
MB = 1024 * 1024


# ── Test pages ────────────────────────────────────────────────────────────────


def page_small() -> str:
    return (
        "<!doctype html><title>small</title><h1>Small page</h1>"
        "<p>One paragraph and <a href='/large'>a link</a>.</p>"
        "<form><input name=q><button>Go</button></form>"
    )


def page_large() -> str:
    # A long article with a nav, a table and many links: about 13k elements,
    # the size of a big news or docs page.
    parts = ["<!doctype html><title>large</title><nav>"]
    parts += [f"<a href='/small?n={i}'>Link {i}</a> " for i in range(300)]
    parts.append("</nav><main><h1>Large page</h1>")
    for i in range(1500):
        parts.append(
            f"<h2>Section {i}</h2><p>Paragraph {i}: the quick brown fox jumps over "
            f"the lazy dog, <b>again</b> and <i>again</i>, <a href='#s{i}'>here</a>.</p>"
        )
    parts.append("<table>")
    parts += [f"<tr><td>{r}</td><td>{r * r}</td><td>row {r}</td></tr>" for r in range(1000)]
    parts.append("</table></main>")
    return "".join(parts)


def page_busy() -> str:
    # Animates and runs a timer, as many real pages do while idle.
    return (
        "<!doctype html><title>busy</title><style>@keyframes s{to{transform:rotate(1turn)}}"
        "div{width:80px;height:80px;background:#48f;animation:s 1s linear infinite}</style>"
        "<div></div><p id=t></p><script>setInterval(()=>t.textContent=Date.now(),100)</script>"
    )


PAGES = {"/small": page_small(), "/large": page_large(), "/busy": page_busy()}


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):  # noqa: N802
        body = PAGES.get(self.path.split("?")[0], PAGES["/small"]).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


def serve_pages() -> tuple[http.server.ThreadingHTTPServer, str]:
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, f"http://127.0.0.1:{srv.server_address[1]}"


# ── MCP client ────────────────────────────────────────────────────────────────


class Mcp:
    def __init__(self, exe: Path, profile: str, log: Path, trace: Path):
        env = dict(os.environ, FERROX_TRACE=str(trace))
        env.setdefault("RUST_LOG", "ferrox=info")
        self.log = open(log, "w", encoding="utf-8")
        self.t0 = time.perf_counter()
        self.proc = subprocess.Popen(
            [str(exe), "--mcp", "--profile", profile],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.log,
            env=env,
        )
        self.replies: dict[int, dict] = {}
        self.cv = threading.Condition()
        self.n = 0
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.proc.stdout:
            try:
                m = json.loads(line)
            except ValueError:
                continue
            if "id" in m:
                with self.cv:
                    self.replies[m["id"]] = m
                    self.cv.notify_all()

    def call(self, method: str, params: dict | None = None, timeout: float = 60) -> dict:
        self.n += 1
        i = self.n
        msg = {"jsonrpc": "2.0", "id": i, "method": method, "params": params or {}}
        self.proc.stdin.write((json.dumps(msg) + "\n").encode())
        self.proc.stdin.flush()
        with self.cv:
            if not self.cv.wait_for(lambda: i in self.replies, timeout=timeout):
                raise TimeoutError(f"{method} got no reply in {timeout}s")
            return self.replies.pop(i)

    def tool(self, name: str, args: dict | None = None) -> tuple[str, float]:
        """Call a tool; return its text and the round trip in ms. Raises on a tool error."""
        t = time.perf_counter()
        r = self.call("tools/call", {"name": name, "arguments": args or {}})
        ms = (time.perf_counter() - t) * 1000
        res = r.get("result") or {}
        text = " ".join(c.get("text", "") for c in res.get("content", []) if c.get("type") == "text")
        if "error" in r or res.get("isError"):
            raise RuntimeError(f"{name} {args}: {r.get('error') or text}")
        return text, ms

    def now(self) -> float:
        """Seconds since the browser was started: the trace's clock, near enough."""
        return time.perf_counter() - self.t0

    def close(self, timeout: float = 30) -> float:
        t = time.perf_counter()
        self.proc.stdin.close()
        try:
            self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            raise
        finally:
            self.log.close()
        return (time.perf_counter() - t) * 1000


# ── Process measurement ───────────────────────────────────────────────────────


def role(p: psutil.Process) -> str:
    try:
        cmd = p.cmdline()
    except psutil.Error:
        return "?"
    if p.name().lower().startswith("ferrox"):
        return "ferrox"
    for a in cmd:
        if a.startswith("--type="):
            kind = a[7:]
            if kind == "utility":
                for b in cmd:
                    if b.startswith("--utility-sub-type="):
                        return "utility:" + b.split("=", 1)[1].split(".")[-1]
            return kind
    return "webview-browser" if "msedgewebview2" in p.name().lower() else p.name()


def tree(pid: int) -> list[psutil.Process]:
    root = psutil.Process(pid)
    return [root] + root.children(recursive=True)


def sample(pid: int) -> dict:
    """Memory and CPU of every process in the tree, and totals by role."""
    procs = []
    for p in tree(pid):
        try:
            with p.oneshot():
                full = p.memory_full_info()
                cpu = p.cpu_times()
                procs.append(
                    {
                        "pid": p.pid,
                        "role": role(p),
                        "uss_mb": full.uss / MB,
                        "ws_mb": full.rss / MB,
                        "private_mb": full.private / MB,
                        "cpu_s": cpu.user + cpu.system,
                        "threads": p.num_threads(),
                        "handles": p.num_handles(),
                    }
                )
        except psutil.Error:
            pass
    by_role: dict[str, dict] = {}
    for p in procs:
        r = by_role.setdefault(p["role"], {"n": 0, "uss_mb": 0.0, "ws_mb": 0.0, "cpu_s": 0.0})
        r["n"] += 1
        for k in ("uss_mb", "ws_mb", "cpu_s"):
            r[k] += p[k]
    shell = next((p for p in procs if p["role"] == "ferrox"), {})
    return {
        "processes": len(procs),
        "total_uss_mb": sum(p["uss_mb"] for p in procs),
        "total_private_mb": sum(p["private_mb"] for p in procs),
        "total_cpu_s": sum(p["cpu_s"] for p in procs),
        "shell_uss_mb": shell.get("uss_mb", 0.0),
        "shell_private_mb": shell.get("private_mb", 0.0),
        "shell_cpu_s": shell.get("cpu_s", 0.0),
        "shell_threads": shell.get("threads", 0),
        "shell_handles": shell.get("handles", 0),
        "by_role": by_role,
        "procs": procs,
    }


def brief(s: dict) -> dict:
    """A sample without the per-process list, for the report."""
    return {k: v for k, v in s.items() if k != "procs"}


def stats(xs: list[float]) -> dict:
    xs = sorted(xs)
    return {
        "n": len(xs),
        "p50_ms": statistics.median(xs),
        "max_ms": xs[-1],
        "mean_ms": statistics.fmean(xs),
    }


# ── Trace ─────────────────────────────────────────────────────────────────────


def read_trace(path: Path) -> tuple[list[tuple[str, float, float]], dict[str, float]]:
    """Spans as (name, start s, duration ms), and the first time each event was logged (ms)."""
    text = path.read_text(encoding="utf-8").strip()
    if not text.endswith("]"):  # written by a process that did not finish
        text = text.rstrip(",\n") + "]"
    spans, marks, open_ = [], {}, {}
    for e in json.loads(text):
        ph, ts = e.get("ph"), e.get("ts", 0.0)
        key = (e.get("tid"), e.get("name"))
        if ph == "B":
            open_.setdefault(key, []).append(ts)
        elif ph == "E" and open_.get(key):
            start = open_[key].pop()
            spans.append((e["name"], start / 1e6, (ts - start) / 1000))
        elif ph == "X":
            spans.append((e["name"], ts / 1e6, e.get("dur", 0.0) / 1000))
        elif ph == "i":
            msg = (e.get("args") or {}).get("message") or e.get("name")
            marks.setdefault(str(msg), ts / 1000)
    return spans, marks


def timings(spans, start: float = 0.0, end: float = float("inf")) -> dict:
    """Per-span count and percentiles for spans starting in [start, end) seconds."""
    by: dict[str, list[float]] = {}
    for name, t, d in spans:
        if start <= t < end:
            by.setdefault(name, []).append(d)
    out = {}
    for name, ds in by.items():
        ds.sort()
        pick = lambda p: ds[round((len(ds) - 1) * p)]  # noqa: E731
        out[name] = {"count": len(ds), "mean_ms": statistics.fmean(ds), "p50_ms": pick(0.5),
                     "p95_ms": pick(0.95), "p99_ms": pick(0.99), "max_ms": ds[-1]}
    return out


# ── Scenario ──────────────────────────────────────────────────────────────────


def tabs(m: Mcp) -> list[dict]:
    text, _ = m.tool("browser_list_tabs")
    return json.loads(text)


def settle(seconds: float):
    time.sleep(seconds)


def run(args) -> dict:
    exe = Path(args.exe) if args.exe else ROOT / "target" / args.build_profile / "ferrox.exe"
    if not args.no_build:
        cmd = ["cargo", "build", "--bin", "ferrox", "--features", "profiling",
               "--profile", "dev" if args.build_profile == "debug" else args.build_profile]
        print("building:", " ".join(cmd), file=sys.stderr)
        subprocess.run(cmd, cwd=ROOT, check=True)
    if not exe.exists():
        sys.exit(f"no binary at {exe}")

    out_dir = ROOT / "target" / "perf"
    out_dir.mkdir(parents=True, exist_ok=True)
    stamp = dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    srv, base = serve_pages()
    report: dict = {
        "when": dt.datetime.now().isoformat(timespec="seconds"),
        "build": args.build_profile,
        "exe_mb": exe.stat().st_size / MB,
        "machine": {
            "os": platform.platform(),
            "cpu": platform.processor(),
            "cores": psutil.cpu_count(),
            "ram_gb": round(psutil.virtual_memory().total / 1024**3, 1),
        },
        "git": subprocess.run(
            ["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, capture_output=True, text=True
        ).stdout.strip(),
    }

    def say(*a):
        print(*a, file=sys.stderr, flush=True)

    # 1. Start-up
    say("start-up")
    trace = out_dir / f"{stamp}.trace.json"
    windows: dict[str, tuple[float, float]] = {}
    m = Mcp(exe, args.profile, out_dir / f"{stamp}.log", trace)
    try:
        t = time.perf_counter()
        m.call("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                              "clientInfo": {"name": "ferrox-perf", "version": "1"}})
        init_ms = (time.perf_counter() - m.t0) * 1000
        # The browser answers tool calls once its window and first tab exist.
        while True:
            try:
                tabs(m)
                break
            except RuntimeError:
                if time.perf_counter() - t > 30:
                    raise
                time.sleep(0.05)
        ready_ms = (time.perf_counter() - m.t0) * 1000
        report["startup"] = {
            "mcp_initialize_ms": init_ms,
            "tools_ready_ms": ready_ms,
        }

        # Down to one tab on a known page, whatever the profile restored.
        for tab in tabs(m)[1:]:
            m.tool("browser_close_tab", {"tab_id": tab["id"]})
        m.tool("browser_navigate", {"url": f"{base}/small"})
        settle(3)
        report["startup"]["after"] = brief(sample(m.proc.pid))

        # 2. Idle: what an open window costs doing nothing, on a still page and
        # on one that animates.
        report["idle"] = {}
        for name in ("small", "busy"):
            say(f"idle on {name}")
            m.tool("browser_navigate", {"url": f"{base}/{name}"})
            settle(2)
            a = sample(m.proc.pid)
            w0 = m.now()
            settle(args.idle)
            windows[f"idle.{name}"] = (w0, m.now())
            b = sample(m.proc.pid)
            secs = args.idle
            cpu = lambda k: (b[k] - a[k]) / secs * 100  # noqa: E731
            roles = {
                r: (b["by_role"][r]["cpu_s"] - a["by_role"].get(r, {"cpu_s": 0})["cpu_s"]) / secs * 100
                for r in b["by_role"]
            }
            report["idle"][name] = {
                "shell_cpu_pct": cpu("shell_cpu_s"),
                "total_cpu_pct": cpu("total_cpu_s"),
                "cpu_pct_by_role": roles,
            }

        # 3. Tool latency, on a small page and a large one.
        say("tool latency")
        w0 = m.now()
        lat: dict[str, dict] = {}
        for name in ("small", "large"):
            calls: dict[str, list[float]] = {}
            for _ in range(args.reps):
                calls.setdefault("navigate", []).append(
                    m.tool("browser_navigate", {"url": f"{base}/{name}"})[1])
                calls.setdefault("get_page_text", []).append(m.tool("browser_get_page_text")[1])
                calls.setdefault("snapshot", []).append(m.tool("browser_snapshot")[1])
                calls.setdefault("screenshot", []).append(m.tool("browser_screenshot")[1])
                calls.setdefault("find_text", []).append(
                    m.tool("browser_find_text", {"query": "fox"})[1])
                calls.setdefault("get_url", []).append(m.tool("browser_get_url")[1])
            lat[name] = {k: stats(v) for k, v in calls.items()}
        report["tool_latency"] = lat
        windows["tools"] = (w0, m.now())

        # 4. Memory per tab.
        say("memory per tab")
        m.tool("browser_navigate", {"url": f"{base}/large"})
        settle(2)
        steps = [brief(sample(m.proc.pid)) | {"tabs": 1}]
        open_n = 1
        for target in (5, 10):
            while open_n < target:
                m.tool("browser_new_tab", {"url": f"{base}/large"})
                open_n += 1
            settle(3)
            steps.append(brief(sample(m.proc.pid)) | {"tabs": open_n})
        for tab in tabs(m)[1:]:
            m.tool("browser_close_tab", {"tab_id": tab["id"]})
        settle(5)
        steps.append(brief(sample(m.proc.pid)) | {"tabs": 1, "after_close": True})
        first, ten, back = steps[0], steps[2], steps[3]
        report["tabs"] = {
            "steps": steps,
            "uss_mb_per_extra_tab": (ten["total_uss_mb"] - first["total_uss_mb"]) / 9,
            "shell_uss_mb_per_extra_tab": (ten["shell_uss_mb"] - first["shell_uss_mb"]) / 9,
            "not_returned_after_close_mb": back["total_uss_mb"] - first["total_uss_mb"],
        }

        # 5. Churn: many navigations in one tab. Growth in the shell after this
        # is memory it keeps per page.
        say("navigation churn")
        m.tool("browser_navigate", {"url": f"{base}/small"})
        settle(2)
        a = sample(m.proc.pid)
        for i in range(args.churn):
            m.tool("browser_navigate", {"url": f"{base}/{'large' if i % 2 else 'small'}?i={i}"})
            m.tool("browser_get_page_text")
        m.tool("browser_navigate", {"url": f"{base}/small"})
        settle(3)
        b = sample(m.proc.pid)
        report["churn"] = {
            "navigations": args.churn,
            "shell_uss_growth_mb": b["shell_uss_mb"] - a["shell_uss_mb"],
            "shell_handles_growth": b["shell_handles"] - a["shell_handles"],
            "total_uss_growth_mb": b["total_uss_mb"] - a["total_uss_mb"],
            "processes_before": a["processes"],
            "processes_after": b["processes"],
        }
        report["final"] = brief(b)

        # 6. Shut-down.
        say("shut-down")
        pids = [p.pid for p in tree(m.proc.pid)]
        report["shutdown"] = {"exit_ms": m.close()}
        time.sleep(2)
        report["shutdown"]["processes_left"] = sum(psutil.pid_exists(p) for p in pids)
    except BaseException:
        if m.proc.poll() is None:
            m.proc.kill()
        raise
    finally:
        srv.shutdown()

    # The trace is complete once the browser has exited.
    spans, marks = read_trace(trace)
    report["startup"]["first_frame_ms"] = marks.get("first frame")
    report["shell_timings_overall"] = timings(spans)
    report["shell_timings"] = {k: timings(spans, *w) for k, w in windows.items()}
    for name in ("small", "busy"):
        w = windows[f"idle.{name}"]
        t = report["shell_timings"][f"idle.{name}"]
        secs = w[1] - w[0]
        report["idle"][name] |= {
            "ticks_per_s": t.get("tick", {}).get("count", 0) / secs,
            "tick_mean_ms": t.get("tick", {}).get("mean_ms", 0),
            "frames_per_s": t.get("frame", {}).get("count", 0) / secs,
        }
    report["trace"] = str(trace)

    path = out_dir / f"{stamp}.json"
    path.write_text(json.dumps(report, indent=2))
    report["_path"] = str(path)
    return report


# ── Report ────────────────────────────────────────────────────────────────────

# (label, path into the report, unit, lower is better)
HEADLINES = [
    ("Start-up: first frame", "startup.first_frame_ms", "ms"),
    ("Start-up: tools ready", "startup.tools_ready_ms", "ms"),
    ("Memory, 1 tab (all processes, USS)", "startup.after.total_uss_mb", "MB"),
    ("Memory, shell alone (USS)", "startup.after.shell_uss_mb", "MB"),
    ("Processes, 1 tab", "startup.after.processes", ""),
    ("Memory per extra tab (large page)", "tabs.uss_mb_per_extra_tab", "MB"),
    ("Shell memory per extra tab", "tabs.shell_uss_mb_per_extra_tab", "MB"),
    ("After closing 9 tabs, vs. 1 tab before", "tabs.not_returned_after_close_mb", "MB"),
    ("Idle CPU, shell (still page)", "idle.small.shell_cpu_pct", "%"),
    ("Idle CPU, all (still page)", "idle.small.total_cpu_pct", "%"),
    ("Idle CPU, shell (animated page)", "idle.busy.shell_cpu_pct", "%"),
    ("Idle CPU, all (animated page)", "idle.busy.total_cpu_pct", "%"),
    ("Idle wake-ups per second", "idle.small.ticks_per_s", "/s"),
    ("Idle frames per second", "idle.small.frames_per_s", "/s"),
    ("Frame time p50", "shell_timings_overall.frame.p50_ms", "ms"),
    ("Frame time p95", "shell_timings_overall.frame.p95_ms", "ms"),
    ("Frame time max", "shell_timings_overall.frame.max_ms", "ms"),
    ("Tick (poll) p95", "shell_timings_overall.tick.p95_ms", "ms"),
    ("navigate, large page p50", "tool_latency.large.navigate.p50_ms", "ms"),
    ("get_page_text, large page p50", "tool_latency.large.get_page_text.p50_ms", "ms"),
    ("snapshot, large page p50", "tool_latency.large.snapshot.p50_ms", "ms"),
    ("screenshot, large page p50", "tool_latency.large.screenshot.p50_ms", "ms"),
    ("find_text, large page p50", "tool_latency.large.find_text.p50_ms", "ms"),
    ("get_url p50", "tool_latency.small.get_url.p50_ms", "ms"),
    ("Shell memory growth over churn", "churn.shell_uss_growth_mb", "MB"),
    ("Shell handle growth over churn", "churn.shell_handles_growth", ""),
    ("Shut-down", "shutdown.exit_ms", "ms"),
    ("Processes left after exit", "shutdown.processes_left", ""),
    ("Binary size", "exe_mb", "MB"),
]


def dig(d: dict, path: str):
    for k in path.split("."):
        if not isinstance(d, dict) or k not in d:
            return None
        d = d[k]
    return d


def fmt(v) -> str:
    if v is None:
        return "–"
    if isinstance(v, float):
        return f"{v:,.1f}" if abs(v) >= 10 else f"{v:,.2f}"
    return str(v)


def summary(r: dict, base: dict | None) -> str:
    lines = [f"ferrox perf · {r['when']} · {r['git']} · {r['build']} build",
             f"{r['machine']['cpu']} · {r['machine']['cores']} threads · {r['machine']['ram_gb']} GB", ""]
    w = max(len(h[0]) for h in HEADLINES)
    head = f"{'':{w}}  {'now':>10}"
    if base:
        head += f"  {'baseline':>10}  {'change':>8}"
    lines.append(head)
    for label, path, unit in HEADLINES:
        v = dig(r, path)
        row = f"{label:{w}}  {fmt(v):>10} {unit:<2}"
        if base:
            b = dig(base, path)
            row += f" {fmt(b):>10}"
            if isinstance(v, (int, float)) and isinstance(b, (int, float)) and abs(b) >= 1:
                row += f"  {(v - b) / abs(b) * 100:+7.0f}%"
        lines.append(row)
    lines.append("")
    lines.append("Memory by process role, 10 tabs (USS MB):")
    ten = next((s for s in dig(r, "tabs.steps") or [] if s.get("tabs") == 10), None)
    if ten:
        for name, v in sorted(ten["by_role"].items(), key=lambda kv: -kv[1]["uss_mb"]):
            lines.append(f"  {name:28} {v['n']:>3} × → {v['uss_mb']:8.1f}")
    return "\n".join(lines)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--profile", default="claude-dev", help="ferrox profile to run (default claude-dev)")
    ap.add_argument("--build-profile", default="profiling", choices=["profiling", "debug"],
                    help="cargo profile: profiling (release with symbols, the default) or debug")
    ap.add_argument("--exe", help="binary to run instead of building one")
    ap.add_argument("--no-build", action="store_true", help="use the binary already built")
    ap.add_argument("--idle", type=float, default=10, help="seconds per idle measurement")
    ap.add_argument("--reps", type=int, default=5, help="calls per tool per page")
    ap.add_argument("--churn", type=int, default=40, help="navigations in the churn phase")
    ap.add_argument("--compare", help="a previous report to compare with")
    ap.add_argument("--save-baseline", action="store_true", help=f"also write {BASELINE.relative_to(ROOT)}")
    ap.add_argument("--report", help="print the summary of an existing report and exit")
    args = ap.parse_args()

    if args.report:
        r = json.loads(Path(args.report).read_text())
    else:
        r = run(args)
    base = json.loads(Path(args.compare).read_text()) if args.compare else None
    print(summary(r, base))
    if "_path" in r:
        print(f"\nfull report: {r.pop('_path')}")
    if args.save_baseline:
        BASELINE.write_text(json.dumps(r, indent=2))
        print(f"saved as baseline: {BASELINE}")


if __name__ == "__main__":
    main()
