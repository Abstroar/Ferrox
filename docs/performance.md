# Performance

How to measure ferrox, what it measured last time, and what is left to make
faster. Measure before and after any change that could cost time or memory;
the tooling below makes that one command.

## The tools

There is little home-made here. The browser times itself with `tracing` (the
logging crate it already uses), `tracing-chrome` writes those timings to a file
that [Perfetto](https://ui.perfetto.dev) opens, and the one piece no crate
covers, a scenario that drives the browser and weighs every process it starts,
is a short Python script.

| Question | Tool |
|---|---|
| Did this change make anything slower or bigger? | `python tools/perf/run.py --compare tools/perf/baseline.json` |
| Where does a frame, a tick or a command spend its time? | The trace the script writes, in Perfetto |
| Which functions burn the CPU? | [samply](https://github.com/mstange/samply): `samply record target\profiling\ferrox.exe --profile claude-dev` |
| Who allocates, and how much? | [dhat](https://docs.rs/dhat) for the Rust heap; the script's per-process USS for everything |
| Is the drawing code faster? | The trace's `frame.raster` span, before and after |

### The scenario script

```bash
pip install psutil                       # once
python tools/perf/run.py                 # builds, runs, prints the summary
python tools/perf/run.py --compare tools/perf/baseline.json
python tools/perf/run.py --no-build      # reuse the last build
python tools/perf/run.py --save-baseline # make this run the new baseline
python tools/perf/run.py --report target/perf/<run>.json   # print an old run
```

It builds with `cargo build --profile profiling --features profiling`
(release speed, with symbols, and with the trace writer compiled in), then
runs the browser under MCP on the `claude-dev` profile against pages it serves
itself on 127.0.0.1, so nothing depends on the network. The scenario:

1. **Start-up.** Time to the first frame and until tools answer.
2. **Idle.** Ten seconds doing nothing, on a still page and on an animated
   one: CPU per process, event-loop wake-ups and frames per second.
3. **Tool latency.** Five rounds of navigate, page text, snapshot, screenshot,
   find and get-URL, on a small page and on a large one (about 13,000
   elements).
4. **Memory per tab.** 1, 5 and 10 tabs of the large page, then back to 1.
5. **Churn.** 40 navigations in one tab: growth here is memory the shell keeps
   per page.
6. **Shut-down.** How long it takes, and whether any process is left.

Memory is **USS**, the memory only that process holds, summed over ferrox and
every WebView2 process under it. Working sets would count shared pages once per
process and add up to more than the machine has.

Everything lands in `target/perf/`: `<time>.json` (the full report),
`<time>.trace.json` (open in Perfetto) and `<time>.log` (the browser's stderr).

Two runs on the same build differ by a few per cent on timings and by up to
about 10 MB a tab on renderer memory, which depends on when V8 collects
garbage. A change smaller than that needs several runs to show. The
comparison leaves out percentages for baselines under 1, where they mean
nothing.

### The trace

Only a `profiling` build writes one, and only with `FERROX_TRACE` set:

```bash
cargo build --profile profiling --features profiling
FERROX_TRACE=trace.json target/profiling/ferrox.exe --profile claude-dev
```

The file is complete once the browser exits. The spans, all at `trace` level
so an ordinary build skips them at the cost of one check each:

| Span | What it covers |
|---|---|
| `frame` | One repaint of the chrome. Inside it: `frame.egui` (building the UI), `frame.tessellate`, `frame.raster` (drawing the pixels) and `frame.present` |
| `tick` | One pass of `about_to_wait`. Inside it: `tick.poll`, and a `command` span per MCP command dispatched, with the tool's name |
| `first frame` | An event, once, when the window is first drawn |

`RUST_LOG=ferrox_shell::capture=debug` also logs how long each page capture
took. To time something new, wrap it in `tracing::trace_span!("name").entered()`;
the script reports every span it finds.

## Last measured

2026-12-15, commit after `c81cdf1`, AMD Ryzen (16 threads), 15 GB,
Windows 11. The full report is `tools/perf/baseline.json`.

| | |
|---|---:|
| First frame | 0.43 s |
| Memory, one tab (all processes) | 82 MB |
| The shell itself | 9 MB |
| Each further tab of a large page | 30–45 MB, nearly all in its renderer |
| Shell memory per tab | under 0.1 MB |
| Memory after closing 9 tabs | all returned |
| Shell growth over 40 navigations | none |
| Idle CPU, shell | under 1% of one core |
| Idle CPU, all processes, still page | 1.3% of one core |
| Chrome repaint (p50 / p95) | 3.1 / 4.1 ms |
| navigate, large page | 140 ms |
| get_page_text / snapshot, large page | 50 / 30 ms |
| screenshot | 0.3 s |
| Shut-down | 55 ms, no process left |

What the first profile found, and what changed:

- **Screenshots took 1.0–1.6 s**, nearly all of it inside WebView2's
  `CapturePreview` waiting for the compositor's next frame. Capturing through
  the DevTools protocol with `fromSurface: false` takes about 0.3 s every time
  and gives the same picture (`capture.rs`).
- **A chrome repaint took 6.6 ms**, 90% of it drawing pixels one at a time with
  per-pixel colour interpolation. Most chrome triangles are one flat colour;
  working that out once per triangle halved it.

## What to make faster next

In order of what it would buy:

- **Wake on events, not every 16 ms.** The event loop wakes about 62 times a
  second while idle. Each wake costs 0.03 ms of work, but the wake-ups
  themselves keep the shell near 1% of a core. Waking through an
  `EventLoopProxy` when a channel has something would bring that to zero.
- **Draw the chrome with a real renderer.** `paint_egui_software` is scalar and
  repaints the whole window. `egui_software_backend` (a SIMD CPU renderer) needs
  egui 0.34, so it comes with an egui upgrade; a GPU path through `egui-wgpu` is
  the larger option. Either would also allow repainting only what changed.
- **Full-page screenshots without resizing the page.** `Page.captureScreenshot`
  with `captureBeyondViewport` could replace the resize-and-wait state machine,
  which takes several frames and makes the page re-lay itself out twice.
- **Memory per tab** is WebView2's, one renderer process each. The lever ferrox
  has is suspending background tabs (`ICoreWebView2_3::TrySuspend`), which
  WebView2 offers for exactly this.
