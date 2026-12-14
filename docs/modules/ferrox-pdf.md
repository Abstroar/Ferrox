# ferrox-pdf

**PDF text extraction. Dormant — nothing in the workspace depends on it.**

141 lines. `lopdf` for text extraction, optional `pdfium-render` behind a
`pdfium` feature for pixel rendering.

## Status

This crate is not used by anything. `ferrox-shell` does not depend on it and no
code path constructs a `PdfDocument`.

It was also, until recently, **unbuildable**: it sat inside the workspace
directory without being listed in `workspace.members` or `workspace.exclude`, so
`cargo` refused to build it either standalone or as part of the workspace. It has
been added to `members`, so it now compiles and its test runs — but it remains
dead code that compiles.

## Why it stopped being needed

Phase 1 ferrox fetched PDFs itself and had to display them. WebView2 has a
built-in PDF viewer, so navigating to a `.pdf` URL now just works, with proper
rendering, search, and printing, and ferrox does nothing.

## Why it has not been deleted

Text extraction is still the cheapest way to get PDF content into an AI prompt.
The AI sidebar extracts context by walking the page's DOM (`content.js`), which returns
**nothing useful for a PDF** — the viewer is a plugin surface, not a DOM of the
document text. So today, asking Claude about an open PDF gives it no page
context at all, silently.

Wiring this crate back in would fix that: on a PDF navigation, fetch the bytes
with `ferrox-net`, run `extract_text()`, and use that as the sidebar's context
instead of the DOM text.

## Decision needed

Two honest options:

1. **Wire it up.** Restores real PDF support for the AI sidebar and for MCP's
   `browser_get_page_text`. Roughly a day's work: detect PDF navigations, fetch,
   extract, cache per tab.
2. **Delete it.** If PDFs are not a use case worth supporting, the crate is 141
   lines and two dependencies of pure liability.

Leaving it dormant is the one option that costs something and buys nothing. See
[roadmap.md](../roadmap.md).

## API

```rust
let doc = PdfDocument::from_bytes(&bytes)?;
doc.page_count()                 -> u32
doc.title()                      -> Option<String>   // from PDF metadata
doc.extract_text()               -> Result<Vec<PdfPage>>   // { page_number, text }
doc.render_page(index, scale)    -> Result<RenderedPage>   // needs `pdfium`
```

`render_page` returns an error explaining how to enable the feature unless the
crate is built with `--features pdfium` **and** `pdfium.dll` (or the platform
equivalent) sits next to the binary. That feature has never been exercised in
this workspace; treat it as unverified.

`extract_text` gives plain text with no layout — no columns, no tables, no
reading order guarantees. Adequate for AI context, not for display.

## Testing

One test: invalid bytes are rejected. There is no fixture PDF in the repository,
so extraction itself is untested.
