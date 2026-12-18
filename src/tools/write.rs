//! The tools that change a design: through the plugin (props, create, delete, exec)
//! or through the REST API (comments).

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

use crate::figma::http::{Http, parse};
use crate::figma::refs::{parse_file_key, parse_node_id};
use crate::format::js;
use crate::tools::plugin::{change, plugin_for_change};
use crate::tools::respond::{ToolResult, failure, file_arg, open_file, text};
use crate::tools::{Ctx, Tool, handler};

pub fn tools() -> Vec<Tool> {
    vec![props(), create(), comment(), delete(), exec()]
}

const PROPS_DESCRIPTION: &str = r##"Any of: name, visible, locked, x, y, width, height, rotation, opacity, text, fontSize, fontName {family,style}, textAlignHorizontal, textAutoResize, lineHeight, letterSpacing, textCase, textRanges ([{text (each occurrence; first: true for one) or start/end, fontName, fontSize, fills, textDecoration, textCase, letterSpacing, hyperlink}] for mixed styles), fills/strokes (hex "#RRGGBB[AA]" or Figma paints, gradients included), image (file path or URL, or {src, scaleMode: FILL|FIT|CROP|TILE}; PNG/JPEG/GIF), strokeWeight, strokeAlign, cornerRadius, effects ([{type: drop|inner|glow|blur|background-blur, color, x, y, radius, spread}]), fillStyle/strokeStyle/textStyle/effectStyle (style name), layoutMode, itemSpacing, padding (n or [t,r,b,l]), primaryAxisAlignItems, counterAxisAlignItems, layoutSizingHorizontal/Vertical, layoutWrap, layoutGrow, layoutPositioning, clipsContent, constraints, arcData, componentProperties, component (true: turn the node into a component), select (true: select it and bring it into view), parent (node id), index. width/height stay fixed under auto layout unless a sizing mode is given"##;

fn props_arg() -> Value {
    json!({ "type": "object", "description": PROPS_DESCRIPTION })
}

/// Node id as the plugin wants it, from an id or a Figma URL: `80-5478` becomes `80:5478`.
fn plugin_id(id: &str) -> Result<String, String> {
    parse_node_id(id).ok_or_else(|| format!("not a node id: {id}"))
}

// ---- images ----

/// Figma refuses bigger images; checked before anything is sent.
const MAX_IMAGE: usize = 20 * 1024 * 1024;

/// PNG, JPEG and GIF: what figma.createImage accepts.
fn is_image(data: &[u8]) -> bool {
    data.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])
        || data.starts_with(&[0xff, 0xd8, 0xff])
        || data.starts_with(b"GIF8")
}

async fn load(src: &str, http: &dyn Http) -> Result<Vec<u8>, String> {
    let lower = src.get(..8).unwrap_or(src).to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return http
            .bytes(src, MAX_IMAGE)
            .await
            .map(|d| d.data)
            .map_err(|e| format!("cannot download {src}: {}", e.message));
    }
    let path = match src.strip_prefix("~/") {
        #[allow(deprecated)] // Correct on every platform since Rust 1.85.
        Some(rest) => std::env::home_dir().unwrap_or_default().join(rest),
        None => std::path::absolute(src).unwrap_or_else(|_| PathBuf::from(src)),
    };
    tokio::fs::read(&path)
        .await
        .map_err(|e| format!("cannot read {}: {e}", path.display()))
}

/// Replaces every `image` prop in a props tree (`image: "path or URL"` or
/// `image: { src, scaleMode }`) with the bytes the plugin needs, because the plugin
/// itself has no file or network access. Fails on the first bad image, so nothing is sent.
fn embed_images<'a>(
    value: Value,
    http: &'a dyn Http,
) -> crate::figma::http::BoxFuture<'a, Result<Value, String>> {
    Box::pin(async move {
        match value {
            Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(embed_images(item, http).await?);
                }
                Ok(Value::Array(out))
            }
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, inner) in map {
                    if key != "image" {
                        out.insert(key, embed_images(inner, http).await?);
                        continue;
                    }
                    let (src, scale_mode) = match &inner {
                        Value::String(s) => (Some(s.as_str()), None),
                        Value::Object(spec) => (
                            spec.get("src").and_then(Value::as_str),
                            spec.get("scaleMode").and_then(Value::as_str),
                        ),
                        _ => (None, None),
                    };
                    let src = src.ok_or("image needs a file path or an http(s) URL")?;
                    let data = load(src, http).await?;
                    if data.len() > MAX_IMAGE {
                        let mb = js::round(data.len() as f64 / 1024.0 / 1024.0);
                        return Err(format!(
                            "{src} is {} MB; Figma takes up to 20 MB",
                            js::num(mb)
                        ));
                    }
                    if !is_image(&data) {
                        return Err(format!("{src} is not a PNG, JPEG or GIF"));
                    }
                    out.insert(key, json!({ "data": STANDARD.encode(&data), "scaleMode": scale_mode.unwrap_or("FILL") }));
                }
                Ok(Value::Object(out))
            }
            other => Ok(other),
        }
    })
}

/// Runs a change after reading the images it names; a bad image stops the call before anything is sent.
async fn change_with_images(ctx: &Ctx, file: &str, method: &str, params: Value) -> ToolResult {
    match embed_images(params, &*ctx.http).await {
        Ok(embedded) => change(ctx, file, method, embedded).await,
        Err(e) => failure(format!("Not sent: {e}"), None),
    }
}

// ---- write_props ----

fn props() -> Tool {
    Tool {
        name: "write_props",
        description: "Change texts and properties of existing nodes, several in one call (one undo step). Answers with the changed nodes only. Needs the kit bridge plugin running in that file (read_bridge).",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "file": file_arg(),
                    "edits": {
                        "minItems": 1,
                        "type": "array",
                        "items": { "type": "object", "properties": { "id": { "type": "string" }, "props": props_arg() }, "required": ["id", "props"] },
                    },
                },
                "required": ["file", "edits"],
            })
        },
        handler: handler!(|ctx, args| {
            let mut edits: Vec<Value> = Vec::new();
            for e in args
                .get("edits")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                match plugin_id(e["id"].as_str().unwrap_or("")) {
                    Ok(id) => edits.push(json!({ "id": id, "props": e["props"].clone() })),
                    Err(problem) => return failure(format!("Not sent: {problem}"), None),
                }
            }
            change_with_images(ctx, args.str("file"), "props", json!({ "edits": edits })).await
        }),
    }
}

// ---- write_create ----

const NODE_TYPES: [&str; 8] = [
    "FRAME",
    "SECTION",
    "RECTANGLE",
    "ELLIPSE",
    "TEXT",
    "INSTANCE",
    "COMPONENT",
    "COMPONENT_SET",
];

/// A node spec with its keys in the schema's order, as the TypeScript build sent it.
fn node_spec(spec: &Value) -> Value {
    let mut out = Map::new();
    for key in ["type", "componentKey", "componentId", "props"] {
        if let Some(v) = spec.get(key).filter(|v| !v.is_null()) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(children) = spec.get("children").and_then(Value::as_array) {
        out.insert(
            "children".into(),
            Value::Array(children.iter().map(node_spec).collect()),
        );
    }
    Value::Object(out)
}

fn create() -> Tool {
    Tool {
        name: "write_create",
        description: "Create nodes under a parent (default: the current page): FRAME, SECTION, RECTANGLE, ELLIPSE, TEXT, COMPONENT, COMPONENT_SET (its children are COMPONENT variants named \"Prop=Value, Other=Value\"), or INSTANCE of a component (componentKey from read_styles, or componentId). Nest `children` to build a whole tree in one call. Needs the kit bridge plugin running in that file (read_bridge).",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "file": file_arg(),
                    "parent": { "description": "Parent node id", "type": "string" },
                    "nodes": { "minItems": 1, "type": "array", "items": { "$ref": "#/definitions/__schema0" } },
                },
                "required": ["file", "nodes"],
                "definitions": {
                    "__schema0": {
                        "type": "object",
                        "properties": {
                            "type": { "type": "string", "enum": NODE_TYPES },
                            "componentKey": { "type": "string" },
                            "componentId": { "type": "string" },
                            "props": props_arg(),
                            "children": { "description": "Nodes created inside this one", "type": "array", "items": { "$ref": "#/definitions/__schema0" } },
                        },
                        "required": ["type"],
                    },
                },
            })
        },
        handler: handler!(|ctx, args| {
            let mut params = Map::new();
            if let Some(parent) = args.opt_str("parent") {
                match plugin_id(parent) {
                    Ok(id) => params.insert("parent".into(), json!(id)),
                    Err(problem) => return failure(format!("Not sent: {problem}"), None),
                };
            }
            let nodes: Vec<Value> = args
                .get("nodes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(node_spec)
                .collect();
            params.insert("nodes".into(), Value::Array(nodes));
            change_with_images(ctx, args.str("file"), "create", Value::Object(params)).await
        }),
    }
}

// ---- write_comment ----

fn comment() -> Tool {
    Tool {
        name: "write_comment",
        description: "Post a comment on a file, pinned to a node, or reply to a thread. Works without the plugin. Needs the file_comments:write token scope.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "file": file_arg(),
                    "message": { "type": "string", "minLength": 1 },
                    "node": { "description": "Node id or URL to pin the comment to", "type": "string" },
                    "replyTo": { "description": "Comment id (#123 in read_comments) to reply to", "type": "string" },
                },
                "required": ["file", "message"],
            })
        },
        handler: handler!(|ctx, args| {
            let node = args.opt_str("node").filter(|n| !n.is_empty());
            let reply_to = args.opt_str("replyTo").filter(|r| !r.is_empty());
            // The file is downloaded only to check a node id against it.
            let (key, checked) = if node.is_some() && reply_to.is_none() {
                match open_file(ctx, args.str("file")).await {
                    Ok(f) => (f.key.clone(), Some(f)),
                    Err(answer) => return answer,
                }
            } else {
                match parse_file_key(args.str("file")) {
                    Some(key) => (key, None),
                    None => {
                        return failure(
                            format!("Not a Figma file URL or key: {}", args.str("file")),
                            None,
                        );
                    }
                }
            };
            let mut body = Map::new();
            body.insert("message".into(), json!(args.str("message")));
            let mut reply_id = String::new();
            if let Some(r) = reply_to {
                reply_id = r.strip_prefix('#').unwrap_or(r).to_string();
                body.insert("comment_id".into(), json!(reply_id));
            } else if let (Some(n), Some(f)) = (node, &checked) {
                let Some(id) = parse_node_id(n).filter(|id| f.find(id).is_some()) else {
                    return failure(format!("No node {n} in \"{}\"", f.name), None);
                };
                body.insert(
                    "client_meta".into(),
                    json!({ "node_id": id, "node_offset": { "x": 0, "y": 0 } }),
                );
            }
            let body = Value::Object(body);
            let posted = match ctx
                .http
                .post(&format!("/v1/files/{key}/comments"), &body)
                .await
                .and_then(|b| parse::<Value>(&b))
            {
                Ok(p) => p,
                Err(e) => return failure("Comment not posted", Some(&e)),
            };
            let id = match &posted["id"] {
                Value::String(s) => s.clone(),
                Value::Number(n) => js::num(n.as_f64().unwrap_or(0.0)),
                other => other.to_string(),
            };
            let place = match (reply_to, node) {
                (Some(_), _) => format!(" in reply to #{reply_id}"),
                (None, Some(n)) => format!(" on {n}"),
                (None, None) => String::new(),
            };
            text(format!("Comment #{id} posted{place}."))
        }),
    }
}

// ---- delete_nodes ----

fn delete() -> Tool {
    Tool {
        name: "delete_nodes",
        description: "Delete nodes (one undo step in Figma). Needs the kit bridge plugin running in that file (read_bridge).",
        schema: || {
            json!({
                "type": "object",
                "properties": { "file": file_arg(), "ids": { "minItems": 1, "type": "array", "items": { "type": "string" } } },
                "required": ["file", "ids"],
            })
        },
        handler: handler!(|ctx, args| {
            let ids: Result<Vec<String>, String> = args
                .strings("ids")
                .unwrap_or_default()
                .iter()
                .map(|id| plugin_id(id))
                .collect();
            let ids = match ids {
                Ok(ids) => ids,
                Err(problem) => return failure(format!("Not sent: {problem}"), None),
            };
            change(ctx, args.str("file"), "delete", json!({ "ids": ids })).await
        }),
    }
}

// ---- exec_run ----

/// Longest exec answer; the code is not re-run to page through it.
const EXEC_CHARS: usize = 20_000;

fn exec() -> Tool {
    Tool {
        name: "exec_run",
        description: "Run JavaScript in the plugin with the full Figma Plugin API (`figma`), for what the other tools cannot do. It can read and change anything in the file, on every page. The body of an async function: `return` a small JSON-serializable value, not nodes. Keep each call small (a few hundred nodes); build big designs in several calls. Needs the kit bridge plugin running in that file (read_bridge).",
        schema: || {
            json!({
                "type": "object",
                "properties": { "file": file_arg(), "code": { "type": "string", "minLength": 1 } },
                "required": ["file", "code"],
            })
        },
        handler: handler!(|ctx, args| {
            let (connection, key) = match plugin_for_change(ctx, args.str("file")).await {
                Ok(target) => target,
                Err(answer) => return answer,
            };
            match connection
                .request(
                    "exec",
                    json!({ "code": args.str("code") }),
                    Duration::from_secs(120),
                )
                .await
            {
                Ok(answer) => {
                    ctx.files.forget(&key);
                    let json = answer.get("value").unwrap_or(&Value::Null).to_string();
                    let length = js::units(&json);
                    if length > EXEC_CHARS {
                        text(format!(
                            "{}… [{length} chars; return less]",
                            js::slice_units(&json, EXEC_CHARS)
                        ))
                    } else {
                        text(json)
                    }
                }
                Err(e) => {
                    ctx.files.forget(&key);
                    failure(format!("Plugin error: {e}"), None)
                }
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_png_jpeg_and_gif_only() {
        assert!(is_image(&[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 7
        ]));
        assert!(is_image(&[0xff, 0xd8, 0xff, 0xe0]));
        assert!(is_image(b"GIF89a"));
        assert!(!is_image(b"hello"));
    }
}
