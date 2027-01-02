# ferrox-pdf

**The text of a PDF, read by a separate program.** A leaf crate: it depends on
no other ferrox crate. The browser's side of the feature is in
[ferrox-shell](ferrox-shell.md#pdf-text).

## Why a separate program

A PDF from the web is hostile input to a large parser. A few hundred bytes can
overflow its stack or send it round a cycle; a megabyte can inflate to a
gigabyte. Nothing inside a process can stop those, so the parsing happens in
`ferrox-pdf-worker.exe`, the second binary of the root package
(`src/pdf_worker.rs`), which ships beside `ferrox.exe`. It holds no browser
code, and `ferrox.exe` does not grow by the PDF library or write the worker's
protocol on its own stdout.

## The worker

`worker_main`:

1. puts itself in a Windows job object that caps its committed memory at
   512 MiB, before reading anything, and exits if it cannot;
2. starts a watchdog that exits with status 3 after 20 s, so a worker never
   outlives a ferrox that has closed;
3. reads the PDF from stdin and writes one JSON line per page to stdout
   (`total`, `page` …, `end`, or `encrypted` / `damaged`), flushed, so the
   pages read before a crash are kept.

An empty password is tried first, which opens files that only restrict
printing or copying. A page that fails or panics becomes
`[page N could not be read]`.

The library is [`pdf_oxide`](https://crates.io/crates/pdf_oxide), pinned at
`=0.3.82` with `legacy-crypto` (RC4 and AES-128 files). It is pre-1.0; only
`worker.rs` (`read_pages`) names it.

## The parent

```rust
pub fn extract(worker_exe: &Path, pdf: &[u8], cancel: &AtomicBool)
    -> Result<PdfText, PdfError>;
pub fn render(text: &PdfText, from_page: u32, max: usize,
              cost: impl Fn(&str) -> usize) -> Rendered;
```

`extract` blocks: call it from `spawn_blocking`. It starts the worker with no
console window and all three stdio handles set, writes stdin on its own thread,
and kills the worker at the deadline, or within about 50 ms of `cancel` being
set. The worker may have been taken over by its PDF, so what it sends is
bounded too: `MAX_OUTPUT` bytes in all (about 12 MB), and 300 characters of a
reason for failing. `PdfError`'s messages are written for the
user and the model: password protected, no text layer (probably scanned),
damaged, too large, stopped, worker missing.

`render` returns whole pages with `--- page N ---` markers while their cost, by
the caller's token estimate, stays within `max`; one page larger than that is
cut and says so. `Rendered::next_page` is where to continue.

## Limits

| Constant | Value |
|---|---|
| `MAX_BYTES` | 32 MiB of PDF |
| `MAX_PAGES` | 500 |
| `MAX_CHARS` | 2,000,000 characters of text |
| `DEADLINE` | 20 s |
| `MAX_MEMORY` | 512 MiB committed by the worker |

## Tests

In the crate: paging and notes, a hung worker killed at the deadline, partial
results, a cancelled read, a worker that never stops writing, a missing worker, and the memory limit (the test binary run again as a
limited process). `tests/pdf_worker.rs` in the root package runs the real
worker on PDFs generated in the test: locked, scanned, truncated, garbage, a
form that draws itself, a `/Parent` cycle, a page inflating to a gigabyte, and
a parent that stops writing. It takes about 20 s: two
of them wait out the real deadline, at the same time.
