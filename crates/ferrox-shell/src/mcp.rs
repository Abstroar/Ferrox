//! MCP stdio server — lives inside ferrox-shell, runs on its own OS thread.
//!
//! Implements JSON-RPC 2.0 with Content-Length framing (LSP-style), which is
//! what Claude Desktop expects from an MCP stdio server.
//!
//! Flow per request:
//!   stdin → read_message() → handle_message() → CommandSender::send().await
//!         → BrowserState::dispatch_command() (main thread, AboutToWait poll)
//!         → oneshot response → write_message() → stdout

use ferrox_api::{BrowserCommand, BrowserResponse, CommandSender, ScrollDirection};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

// ── Entry point ───────────────────────────────────────────────────────────────

/// Run the MCP server on the current thread until stdin closes.
/// Call from a dedicated OS thread: `rt.block_on(serve(sender))`.
pub async fn serve(sender: CommandSender) {
    tracing::info!("MCP server started (stdio, Content-Length framing)");
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();

    loop {
        match read_message(&mut reader).await {
            Ok(Some(msg)) => {
                if let Some(reply) = handle_message(msg, &sender).await {
                    if let Err(e) = write_message(&mut stdout, &reply).await {
                        tracing::warn!("MCP write error: {e}");
                        break;
                    }
                }
            }
            Ok(None) => {
                tracing::info!("MCP: stdin closed — server stopping");
                break;
            }
            Err(e) => {
                tracing::warn!("MCP read error: {e}");
                break;
            }
        }
    }
}

// ── Framing ───────────────────────────────────────────────────────────────────

async fn read_message<R>(reader: &mut BufReader<R>) -> anyhow::Result<Option<Value>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    // Read headers until blank line
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(None); // EOF
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break; // blank line = end of headers
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length: ") {
            content_length = rest.trim().parse().ok();
        }
    }

    let len = content_length.ok_or_else(|| anyhow::anyhow!("missing Content-Length"))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;

    let val: Value = serde_json::from_slice(&body)?;
    tracing::debug!("MCP ← {}", serde_json::to_string(&val).unwrap_or_default());
    Ok(Some(val))
}

async fn write_message<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    msg: &Value,
) -> anyhow::Result<()> {
    let body = serde_json::to_string(msg)?;
    tracing::debug!("MCP → {body}");
    let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
    writer.write_all(frame.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

// ── Dispatcher ────────────────────────────────────────────────────────────────

async fn handle_message(msg: Value, sender: &CommandSender) -> Option<Value> {
    // id is None for notifications — send no response
    let id = match msg.get("id") {
        Some(v) if !v.is_null() => v.clone(),
        _ => return None,
    };
    let method = msg["method"].as_str().unwrap_or("").to_string();
    let params  = msg.get("params").cloned().unwrap_or(json!({}));

    let result: Result<Value, (i64, String)> = match method.as_str() {
        "initialize"     => Ok(initialize()),
        "tools/list"     => Ok(tools_list()),
        "tools/call"     => tools_call(&params, sender).await,
        "resources/list" => Ok(resources_list()),
        "resources/read" => resources_read(&params, sender).await,
        "ping"           => Ok(json!({})),
        other => Err((-32601, format!("method not found: {other}"))),
    };

    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, msg)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        }),
    })
}

// ── initialize ────────────────────────────────────────────────────────────────

fn initialize() -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "capabilities": {
            "tools":     {},
            "resources": { "subscribe": false }
        },
        "serverInfo": { "name": "ferrox", "version": "0.1.0" }
    })
}

// ── tools/list ────────────────────────────────────────────────────────────────

fn tools_list() -> Value {
    json!({ "tools": catalogue() })
}

fn t(name: &str, desc: &str, schema: Value) -> Value {
    json!({ "name": name, "description": desc, "inputSchema": schema })
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": required })
}

fn catalogue() -> Value {
    json!([
        t("browser_navigate",
          "Navigate the active tab to a URL.",
          obj(json!({ "url": { "type": "string", "description": "Full URL to navigate to" } }),
              &["url"])),

        t("browser_get_url",
          "Return the URL of the current page.",
          json!({ "type": "object", "properties": {} })),

        t("browser_get_page_text",
          "Return the plain-text content of the current page body.",
          json!({ "type": "object", "properties": {} })),

        t("browser_get_page_html",
          "Return the full raw HTML of the current page.",
          json!({ "type": "object", "properties": {} })),

        t("browser_list_tabs",
          "List all open tabs with id, url, title, and active flag.",
          json!({ "type": "object", "properties": {} })),

        t("browser_new_tab",
          "Open a new browser tab, optionally navigating to a URL.",
          json!({ "type": "object", "properties": {
              "url": { "type": "string", "description": "Optional URL to load in the new tab" }
          }})),

        t("browser_close_tab",
          "Close a tab by its id (from browser_list_tabs).",
          obj(json!({ "tab_id": { "type": "string" } }), &["tab_id"])),

        t("browser_switch_tab",
          "Switch focus to a tab by its id.",
          obj(json!({ "tab_id": { "type": "string" } }), &["tab_id"])),

        t("browser_go_back",
          "Navigate backward in the active tab's history.",
          json!({ "type": "object", "properties": {} })),

        t("browser_go_forward",
          "Navigate forward in the active tab's history.",
          json!({ "type": "object", "properties": {} })),

        t("browser_reload",
          "Reload the current page.",
          json!({ "type": "object", "properties": {} })),

        t("browser_execute_js",
          "Execute JavaScript in the active tab and return the result as JSON.",
          obj(json!({ "code": { "type": "string", "description": "JavaScript expression or statements to execute" } }),
              &["code"])),

        t("browser_scroll",
          "Scroll the current page in the given direction.",
          obj(json!({
              "direction": {
                  "type": "string",
                  "enum": ["up", "down", "top", "bottom"],
                  "description": "Scroll direction"
              },
              "pixels": {
                  "type": "integer",
                  "description": "Pixels to scroll for up/down (default 200)"
              }
          }), &["direction"])),

        t("browser_find_text",
          "Highlight text on the current page using the browser's built-in find.",
          obj(json!({ "query": { "type": "string" } }), &["query"])),

        t("browser_get_history",
          "Return recent browser history entries.",
          json!({ "type": "object", "properties": {
              "limit": { "type": "integer", "description": "Max entries to return (default 50)" }
          }})),

        t("browser_get_bookmarks",
          "Return all saved bookmarks.",
          json!({ "type": "object", "properties": {} })),

        t("browser_add_bookmark",
          "Save a bookmark for the given URL.",
          obj(json!({
              "url":   { "type": "string" },
              "title": { "type": "string" }
          }), &["url", "title"])),
    ])
}

// ── tools/call ────────────────────────────────────────────────────────────────

async fn tools_call(params: &Value, sender: &CommandSender) -> Result<Value, (i64, String)> {
    let name = params["name"].as_str()
        .ok_or_else(|| (-32602i64, "missing tool name".to_string()))?;
    let args = params.get("arguments").cloned().unwrap_or(json!({}));

    let cmd = parse_command(name, &args)?;
    let resp = sender.send(cmd).await.map_err(|e| (-32000i64, e))?;

    Ok(match resp {
        BrowserResponse::Error(e) => json!({
            "content": [{ "type": "text", "text": e }],
            "isError": true
        }),
        other => json!({
            "content": [{ "type": "text", "text": response_text(other) }]
        }),
    })
}

fn parse_command(name: &str, args: &Value) -> Result<BrowserCommand, (i64, String)> {
    let cmd = match name {
        "browser_navigate" => BrowserCommand::Navigate {
            url: req_str(args, "url")?,
        },
        "browser_get_url"       => BrowserCommand::GetUrl,
        "browser_get_page_text" => BrowserCommand::GetPageText,
        "browser_get_page_html" => BrowserCommand::GetPageHtml,
        "browser_list_tabs"     => BrowserCommand::ListTabs,
        "browser_new_tab"       => BrowserCommand::NewTab {
            url: args["url"].as_str().map(String::from),
        },
        "browser_close_tab"  => BrowserCommand::CloseTab  { tab_id: req_str(args, "tab_id")? },
        "browser_switch_tab" => BrowserCommand::SwitchTab { tab_id: req_str(args, "tab_id")? },
        "browser_go_back"    => BrowserCommand::GoBack,
        "browser_go_forward" => BrowserCommand::GoForward,
        "browser_reload"     => BrowserCommand::Reload,
        "browser_execute_js" => BrowserCommand::ExecuteJs { code: req_str(args, "code")? },
        "browser_scroll"     => {
            let dir = match args["direction"].as_str().unwrap_or("down") {
                "up"     => ScrollDirection::Up,
                "down"   => ScrollDirection::Down,
                "top"    => ScrollDirection::Top,
                "bottom" => ScrollDirection::Bottom,
                other    => return Err((-32602, format!("unknown direction: {other}"))),
            };
            BrowserCommand::Scroll {
                direction: dir,
                pixels: args["pixels"].as_u64().map(|n| n as u32),
            }
        }
        "browser_find_text"    => BrowserCommand::FindText    { query: req_str(args, "query")? },
        "browser_get_history"  => BrowserCommand::GetHistory  {
            limit: args["limit"].as_u64().map(|n| n as usize),
        },
        "browser_get_bookmarks" => BrowserCommand::GetBookmarks,
        "browser_add_bookmark" => BrowserCommand::AddBookmark {
            url:   req_str(args, "url")?,
            title: req_str(args, "title")?,
        },
        other => return Err((-32602, format!("unknown tool: {other}"))),
    };
    Ok(cmd)
}

fn response_text(resp: BrowserResponse) -> String {
    match resp {
        BrowserResponse::Ok           => "OK".to_string(),
        BrowserResponse::Url(u)       => u,
        BrowserResponse::Text(t)      => t,
        BrowserResponse::Html(h)      => h,
        BrowserResponse::TabId(id)    => id,
        BrowserResponse::Error(e)     => e,
        BrowserResponse::Tabs(v)      => serde_json::to_string(&v).unwrap_or_default(),
        BrowserResponse::History(v)   => serde_json::to_string(&v).unwrap_or_default(),
        BrowserResponse::Bookmarks(v) => serde_json::to_string(&v).unwrap_or_default(),
        BrowserResponse::JsResult(v)  => v.to_string(),
        BrowserResponse::Screenshot(b)=> format!("[PNG {} bytes]", b.len()),
    }
}

// ── resources ─────────────────────────────────────────────────────────────────

fn resources_list() -> Value {
    json!({ "resources": [
        { "uri": "browser://current-page", "name": "Current Page",
          "description": "URL and text content of the active tab",
          "mimeType": "application/json" },
        { "uri": "browser://tabs",       "name": "Open Tabs",
          "description": "Snapshot of all open tabs",
          "mimeType": "application/json" },
        { "uri": "browser://bookmarks",  "name": "Bookmarks",
          "description": "All saved bookmarks",
          "mimeType": "application/json" },
    ]})
}

async fn resources_read(params: &Value, sender: &CommandSender) -> Result<Value, (i64, String)> {
    let uri = params["uri"].as_str()
        .ok_or_else(|| (-32602i64, "missing uri".to_string()))?;

    let text = match uri {
        "browser://current-page" => {
            let url  = send_text(sender, BrowserCommand::GetUrl).await?;
            let text = send_text(sender, BrowserCommand::GetPageText).await?;
            json!({ "url": url, "text": text }).to_string()
        }
        "browser://tabs"      => send_text(sender, BrowserCommand::ListTabs).await?,
        "browser://bookmarks" => send_text(sender, BrowserCommand::GetBookmarks).await?,
        _ => return Err((-32002, format!("unknown resource: {uri}"))),
    };

    Ok(json!({ "contents": [{ "uri": uri, "mimeType": "application/json", "text": text }] }))
}

async fn send_text(sender: &CommandSender, cmd: BrowserCommand) -> Result<String, (i64, String)> {
    let r = sender.send(cmd).await.map_err(|e| (-32000i64, e))?;
    Ok(response_text(r))
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn req_str(args: &Value, key: &str) -> Result<String, (i64, String)> {
    args[key]
        .as_str()
        .map(String::from)
        .ok_or_else(|| (-32602i64, format!("missing required argument: {key}")))
}
