//! ferrox-dom — HTML parsing and DOM representation
//!
//! Responsible for:
//!   - Parsing raw HTML bytes into a tree of nodes
//!   - Exposing a simple Node type the rest of the engine can walk
//!   - Printing the tree (useful for debugging early on)
//!
//! Uses html5ever, Mozilla's spec-compliant HTML5 parser.
//! It handles malformed HTML the same way Chrome/Firefox do.

use anyhow::Result;
use html5ever::{
    parse_document,
    tendril::TendrilSink,
};
use markup5ever_rcdom::{Handle, NodeData, RcDom};

// ── Public DOM types ─────────────────────────────────────────────────────────

/// A simplified node — this is what the rest of ferrox works with.
/// We re-export the raw RcDom handle too so advanced callers can walk it.
#[derive(Debug, Clone)]
pub enum Node {
    Document(Vec<Node>),
    Element {
        tag:      String,
        attrs:    Vec<(String, String)>,
        children: Vec<Node>,
    },
    Text(String),
    Comment(String),
    Other,
}

// ── Parser ───────────────────────────────────────────────────────────────────

/// Parse a UTF-8 HTML string into a simplified Node tree.
pub fn parse(html: &str) -> Result<Node> {
    // html5ever works with Tendril byte streams
    let dom: RcDom = parse_document(RcDom::default(), Default::default())
        .from_utf8()
        .read_from(&mut html.as_bytes())?;

    Ok(convert_node(&dom.document))
}

/// Recursively convert an RcDom handle into our simplified Node type.
fn convert_node(handle: &Handle) -> Node {
    match &handle.data {
        NodeData::Document => {
            let children = handle
                .children
                .borrow()
                .iter()
                .map(convert_node)
                .collect();
            Node::Document(children)
        }

        NodeData::Element { name, attrs, .. } => {
            let tag = name.local.to_string();
            let attrs = attrs
                .borrow()
                .iter()
                .map(|a| (a.name.local.to_string(), a.value.to_string()))
                .collect();
            let children = handle
                .children
                .borrow()
                .iter()
                .map(convert_node)
                .collect();
            Node::Element { tag, attrs, children }
        }

        NodeData::Text { contents } => {
            let text = contents.borrow().to_string();
            Node::Text(text)
        }

        NodeData::Comment { contents } => {
            Node::Comment(contents.to_string())
        }

        _ => Node::Other,
    }
}

// ── Debug helpers ────────────────────────────────────────────────────────────

/// Pretty-print a Node tree to stdout.
/// Call this in early development to verify parsing works.
pub fn print_tree(node: &Node, depth: usize) {
    let indent = "  ".repeat(depth);
    match node {
        Node::Document(children) => {
            println!("{indent}[document]");
            for child in children {
                print_tree(child, depth + 1);
            }
        }
        Node::Element { tag, attrs, children } => {
            let attr_str: String = attrs
                .iter()
                .map(|(k, v)| format!(" {k}=\"{v}\""))
                .collect();
            println!("{indent}<{tag}{attr_str}>");
            for child in children {
                print_tree(child, depth + 1);
            }
        }
        Node::Text(t) => {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                println!("{indent}\"{trimmed}\"");
            }
        }
        Node::Comment(_) => {}
        Node::Other => {}
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_simple_html() {
        let html = r#"<!DOCTYPE html>
        <html>
          <head><title>Test</title></head>
          <body><h1>Hello</h1><p>World</p></body>
        </html>"#;

        let tree = parse(html).unwrap();
        // Root should be a document
        assert!(matches!(tree, Node::Document(_)));
    }

    #[test]
    fn parse_malformed_html() {
        // html5ever should handle this without panicking
        let html = "<p>Unclosed <b>bold";
        let tree = parse(html).unwrap();
        assert!(matches!(tree, Node::Document(_)));
    }
}
