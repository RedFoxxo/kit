//! The plugin running in the file a call names, and changes made through it.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::bridge::{Bridge, Connection, PROTOCOL, PluginInfo};
use crate::figma::refs::parse_file_key;
use crate::format::js;
use crate::tools::Ctx;
use crate::tools::respond::{ToolResult, failure, lines};

/// How long kit waits for a change: Figma runs plugin code on its main thread.
pub const CHANGE_TIMEOUT: Duration = Duration::from_secs(120);
const INFO_TIMEOUT: Duration = Duration::from_secs(5);

/// A change the plugin reports: the nodes it touched and per-item errors.
#[derive(Debug, Default, Deserialize)]
struct PluginChange {
    #[serde(default)]
    changed: Vec<Changed>,
    #[serde(default)]
    errors: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Changed {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    name: String,
    /// > 0 for nodes created inside another node of the same call.
    #[serde(default)]
    depth: Option<f64>,
}

/// Why no plugin shows although one may run: kit refused a client recently. Empty when it did not.
pub fn refused_note(bridge: &Bridge) -> String {
    if bridge.refused_recently() {
        " A connection was refused recently: a plugin copy older than kit's key check, or with another key (or something posing as the plugin). Run `kit plugin`, then close and relaunch the plugin in Figma.".to_string()
    } else {
        String::new()
    }
}

/// What a connection's plugin reports, asked for once.
async fn info_of(connection: &Connection) -> Option<PluginInfo> {
    if let Some(info) = connection.info() {
        return Some(info);
    }
    let answer = connection
        .request("info", Value::Object(Default::default()), INFO_TIMEOUT)
        .await
        .ok()?;
    let info: PluginInfo = serde_json::from_value(answer).ok()?;
    connection.set_info(info.clone());
    Some(info)
}

pub fn outdated(info: &PluginInfo) -> bool {
    info.protocol.unwrap_or(1.0) != PROTOCOL
}

/// The plugin connection running in the file named by `file`, with the file key.
/// Matched by file key; when the plugin cannot read the key, by the file name REST
/// reports. Never guesses between files.
pub async fn plugin_for(ctx: &Ctx, file: &str) -> Result<(Arc<Connection>, String), ToolResult> {
    let Some(key) = parse_file_key(file) else {
        return Err(failure(
            format!("Not a Figma file URL or key: {file}"),
            None,
        ));
    };
    let bridge = &ctx.bridge;
    if bridge.port().is_none() {
        let problem = bridge.problem().unwrap_or_else(|| "not started".into());
        return Err(failure(format!("Bridge not listening: {problem}"), None));
    }

    let mut open: Vec<(Arc<Connection>, PluginInfo)> = Vec::new();
    for connection in bridge.connections() {
        if let Some(info) = info_of(&connection).await {
            open.push((connection, info));
        }
    }
    let pick = |connection: &Arc<Connection>, info: &PluginInfo| {
        if outdated(info) {
            Err(failure(
                format!(
                    "The kit bridge plugin in \"{}\" is outdated (protocol {}, kit needs {}). Run `kit plugin`, then close and relaunch the plugin in Figma.",
                    info.file_name,
                    js::num(info.protocol.unwrap_or(1.0)),
                    js::num(PROTOCOL)
                ),
                None,
            ))
        } else {
            Ok((connection.clone(), key.clone()))
        }
    };
    if let Some((connection, info)) = open
        .iter()
        .find(|(_, i)| i.file_key.as_deref() == Some(key.as_str()))
    {
        return pick(connection, info);
    }

    let keyless: Vec<&(Arc<Connection>, PluginInfo)> =
        open.iter().filter(|(_, i)| i.file_key.is_none()).collect();
    if !keyless.is_empty()
        && let Some(name) = ctx.files.name(&key).await
    {
        let by_name: Vec<_> = keyless
            .iter()
            .filter(|(_, i)| i.file_name == name)
            .collect();
        if let [(connection, info)] = by_name.as_slice() {
            return pick(connection, info);
        }
    }

    let message = if open.is_empty() {
        format!(
            "No plugin connected. Open the file in Figma desktop and run Plugins → Development → kit bridge.{}",
            refused_note(bridge)
        )
    } else {
        let list: Vec<String> = open
            .iter()
            .map(|(_, i)| {
                format!(
                    "\"{}\" ({})",
                    i.file_name,
                    i.file_key.as_deref().unwrap_or("key not available")
                )
            })
            .collect();
        format!(
            "The kit bridge plugin is not running in file {key}. Running in: {}. Run the plugin in that file.",
            list.join(", ")
        )
    };
    Err(failure(message, None))
}

/// `plugin_for` for a tool that changes the file: when there is no plugin to use, it first
/// says whether the file is one the plugin cannot run in at all.
pub async fn plugin_for_change(
    ctx: &Ctx,
    file: &str,
) -> Result<(Arc<Connection>, String), ToolResult> {
    let refused = match plugin_for(ctx, file).await {
        Ok(target) => return Ok(target),
        Err(refused) => refused,
    };
    if let Some(key) = parse_file_key(file)
        && let Some(editor) = ctx.files.editor_type(&key).await
        && editor != "figma"
    {
        return Err(failure(
            format!(
                "File {key} is a {editor} file. kit can read it, but its tools only change Figma design files: the kit bridge plugin does not run in {editor} files."
            ),
            None,
        ));
    }
    Err(refused)
}

/// Runs a change in the plugin and reports it in a few lines. Clears the read cache when the file may have changed.
pub async fn change(ctx: &Ctx, file: &str, method: &str, params: Value) -> ToolResult {
    let (connection, key) = match plugin_for_change(ctx, file).await {
        Ok(target) => target,
        Err(answer) => return answer,
    };
    let result = match connection.request(method, params, CHANGE_TIMEOUT).await {
        Ok(value) => serde_json::from_value::<PluginChange>(value).unwrap_or_default(),
        Err(e) => {
            // A timeout or an error may come after part of the work was done.
            ctx.files.forget(&key);
            return failure(format!("Plugin error: {e}"), None);
        }
    };
    if !result.changed.is_empty() {
        ctx.files.forget(&key);
    }
    let verb = match method {
        "delete" => "deleted",
        "create" => "created",
        _ => "changed",
    };
    let file_name = connection.info().map(|i| i.file_name).unwrap_or(key);
    let mut out = vec![format!(
        "{} node(s) {verb} in \"{file_name}\" (one undo step):",
        result.changed.len()
    )];
    out.extend(result.changed.iter().map(|n| {
        let depth = n.depth.unwrap_or(0.0).max(0.0) as usize;
        format!("{}- {} {} \"{}\"", "  ".repeat(depth), n.id, n.kind, n.name)
    }));
    out.extend(result.errors.iter().map(|e| format!("! {e}")));
    let mut answer = lines(&out, 0);
    answer.is_error = result.changed.is_empty() && !result.errors.is_empty();
    answer
}
