//! How tools answer: plain text lines paged to the budget, an image only from
//! `read_render`, and failures as a summary with Figma's status and message.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::figma::http::Fail;
use crate::figma::refs::{parse_file_key, parse_node_id};
use crate::figma::store::{FigmaFile, Source};
use crate::format::{PAGE_CHARS, js, paginate};
use crate::tools::Ctx;

#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Text(String),
    Image { data: String, mime_type: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub content: Vec<Content>,
    pub is_error: bool,
}

impl ToolResult {
    pub fn to_json(&self) -> Value {
        let content: Vec<Value> = self
            .content
            .iter()
            .map(|c| match c {
                Content::Text(text) => json!({ "type": "text", "text": text }),
                Content::Image { data, mime_type } => {
                    json!({ "type": "image", "data": data, "mimeType": mime_type })
                }
            })
            .collect();
        let mut result = json!({ "content": content });
        if self.is_error {
            result["isError"] = json!(true);
        }
        result
    }
}

pub fn text(body: impl Into<String>) -> ToolResult {
    ToolResult {
        content: vec![Content::Text(body.into())],
        is_error: false,
    }
}

pub fn error(body: impl Into<String>) -> ToolResult {
    ToolResult {
        is_error: true,
        ..text(body)
    }
}

/// Lines, paged to the response budget.
pub fn lines(all: &[String], offset: usize) -> ToolResult {
    text(paginate(all, offset, PAGE_CHARS))
}

/// A summary, then Figma's status and message when a request failed.
pub fn failure(summary: impl Into<String>, fail: Option<&Fail>) -> ToolResult {
    let mut parts = vec![summary.into()];
    if let Some(f) = fail {
        parts.push(format!("status: {}", f.status));
        parts.push(format!("message: {}", f.message));
        if let Some(seconds) = f.retry_after {
            parts.push(format!("retryAfter: {}s", js::num(seconds)));
        }
    }
    error(parts.join("\n"))
}

/// Loads the file named by a URL or key, or explains why it cannot.
pub async fn open_file(ctx: &Ctx, file: &str) -> Result<Arc<FigmaFile>, ToolResult> {
    let Some(key) = parse_file_key(file) else {
        return Err(failure(
            format!("Not a Figma file URL or key: {file}"),
            None,
        ));
    };
    ctx.files
        .get(&key)
        .await
        .map_err(|e| failure(format!("Could not load file {key}"), Some(&e)))
}

/// Node ids from ids or URLs, checked against the file: the ids found, and a problem per other input.
pub fn resolve_ids(file: &FigmaFile, inputs: &[String]) -> (Vec<String>, Vec<String>) {
    let mut ids: Vec<String> = Vec::new();
    let mut problems = Vec::new();
    for input in inputs {
        match parse_node_id(input) {
            None => problems.push(format!("not a node id: {input}")),
            Some(id) if file.find(&id).is_none() => {
                problems.push(format!("no node {id} in \"{}\"", file.name))
            }
            Some(id) => {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    (ids, problems)
}

/// Header every file-level answer starts with, so the reader knows which snapshot it saw.
pub fn file_header(file: &FigmaFile) -> String {
    // Read live from the plugin, there is no saved version to name: "live" says it is the open file as it is now.
    let mut head = match file.source {
        Source::Live => format!("{} · key {} · live", file.name, file.key),
        Source::Rest => format!(
            "{} · key {} · version {} · modified {}",
            file.name, file.key, file.version, file.last_modified
        ),
    };
    if file.stale {
        head.push_str(
            "\n! Figma's API does not show your latest plugin edits yet; read again in a few seconds for them.",
        );
    }
    if let Some(notice) = &file.notice {
        head.push_str(&format!("\n! {notice}"));
    }
    head
}

pub const FILE_DESCRIPTION: &str = "Figma file URL or key";

/// `file`, as every file tool takes it.
pub fn file_arg() -> Value {
    json!({ "type": "string", "description": FILE_DESCRIPTION })
}

/// `offset`, from a `[more: …]` footer.
pub fn offset_arg() -> Value {
    json!({ "description": "From a [more: …] footer", "type": "integer", "minimum": 0 })
}
