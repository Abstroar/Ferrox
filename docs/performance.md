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

2026-12-16, AMD Ryzen (16 threads), 15 GB, Windows 11, after the chrome's
theme, icons and system font. The full report is `tools/perf/baseline.json`.

| | |
|---|---:|
| First frame | 0.36 s |
| Memory, one tab (all processes) | 89 MB |
| The shell itself | 16 MB, of which 4 MB is the renderer's cache; the theme's two fonts (Segoe UI and the Phosphor icons) added 2.5 MB |
| Each further tab of a large page | 30–45 MB, nearly all in its renderer |
| Shell memory per tab | under 0.1 MB |
| Memory after closing 9 tabs | all returned |
| Shell growth over 40 navigations | none |
| Idle CPU, all processes, still page | 0.5% of one core |
| Idle CPU, all processes, animated page | 3–4% of one core, with the screen off or the window hidden; see below |
| Chrome repaint (p50 / p95) | 1.5 / 2.7 ms (since then 1.05 / 2.0; see [below](#what-to-make-faster-next)) |
| Repaints a second, at most | 60 |
| Event-loop wake-ups a second, idle | 14.5 (63 before the loop slept between events) |
| navigate, large page | 80 ms |
| get_page_text / snapshot, large page | 54 / 24 ms |
| get_url (an MCP round trip) | 3 ms |
| screenshot | 0.22 s |
| Shut-down | 65 ms, no process left |

**Measure the animated page with the window in view.** Chromium throttles a
page it cannot see, so the animated page's CPU depends on the machine more
than on ferrox: on one night the same binary measured 2% with the screen
asleep and 35–48% with the window in view, all of it in WebView2's renderer
and GPU process (ferrox itself stayed under 1.5%). Compare runs taken one
after the other, with the screen in the same state, and alternate builds
when a difference matters — a single run against the baseline once made
WebView2's status bubble look like a 40% cost; alternating runs showed none.

## What ferrox runs and sends when idle

```bash
python tools/perf/idle.py                # two 60 s runs, new profile each
python tools/perf/idle.py --idle 900 --runs 1       # do late services start?
python tools/perf/idle.py --label x --browser-args=--some-switch
```

It leaves ferrox alone on a local page and reports its processes, the requests
in Chromium's net log, and the size of the profile. Measured 2027-01-01 on
WebView2 159:

- **Memory:** seven processes, about 83 MB. No switch tried removed a process
  or saved memory that could be told from noise.
- **Network:** ferrox itself opened no connection. A new profile fetches
  Edge's remote configuration at start (`config.edge.skype.com`). After a
  minute WebView2 checks for component updates (`edge.microsoft.com`) and
  downloads them from `msedge.b.tlu.dl.delivery.mp.microsoft.com`, some itself
  and some through Windows' BITS service, which the net log does not show.
- **Disk:** a new profile grows from 5 to 30 MB in 15 minutes, nearly all of
  it components (filter lists, speech and hyphenation data, certificate
  revocations).
- `--disable-background-networking` stops the first request and
  `--disable-component-update` the rest (none left in the net log).
  **Neither is used:** the first loses
  Microsoft's remote fixes, the second certificate revocation updates.
- **Unexplained:** in some runs the browser process opened one connection to a
  Microsoft 365 address that the net log does not show, with or without those
  switches.

The browser arguments are ferrox's own, `BROWSER_ARGS` in `engine.rs`.
SmartScreen is on: it asks Microsoft about each address visited, which is not
idle traffic and so not counted here.

## What profiling found, and what changed

- **Screenshots took 1.0–1.6 s**, nearly all of it inside WebView2's
  `CapturePreview` waiting for the compositor's next frame. Capturing through
  the DevTools protocol with `fromSurface: false` takes about 0.2–0.3 s every
  time and gives the same picture (`capture.rs`).
- **A chrome repaint took 6.6 ms** in a hand-written scalar rasteriser. egui
  went from 0.29 to 0.34 to use `egui_software_backend`, which rasterises
  with SIMD and redraws only what changed: 1.3 ms.
- **The chrome repainted 250–850 times a second while a page loaded.** The
  loading spinner asked for its next frame at once, and nothing held it back.
  Repaints are now one per 16 ms at most, which also took the CPU cost of an
  animated page from 13% of a core to about 3%.
- **An MCP command waited for the next 16 ms tick** to be picked up. The
  command bus now wakes the event loop (`CommandSender::with_wake`), and a
  round trip takes 3 ms.

### Why the chrome is not drawn on the GPU

Measured on a 1280×800 window with a row of egui buttons, the same three
ways (release builds, USS):

| Renderer | Memory |
|---|---:|
| softbuffer, CPU (what ferrox uses) | 7 MB |
| OpenGL (`glow`) | 90–100 MB |
| wgpu | 265–290 MB |

The GPU drivers' own allocations dwarf what a toolbar needs, so the chrome
stays on the CPU. A GPU would only earn its memory if ferrox drew something
large and animated itself, which it does not: the page is WebView2's.

## What to make faster next

In order of what it would buy:

- *Done:* the loop sleeps when nothing is in flight (idle wake-ups 63 →
  14.5 a second); hidden tabs are suspended; full-page screenshots render
  beyond the viewport instead of resizing the page. The last is slower (1–2 s
  on a long page against about 0.6 s) but the resize had been returning
  black below the first screenful since captures stopped reading the
  composited surface.
- *Done:* only what changed is copied to the window, and a frame that looks
  like the last is not drawn at all (`paint.rs`). Navigating and reading
  pages, four alternating runs each: `frame.present` 0.46 → 0.10 ms, `frame`
  1.55 → 1.18 ms on average.
- **Draw less when little changed.** `frame.raster` is now most of a repaint
  (0.75 ms): the whole buffer is cleared and blended again even for one
  changed button, because the renderer blends onto what is there.
