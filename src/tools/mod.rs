//! The tools. The name prefix is the permission contract (`read_` looks, `write_`
//! and `delete_` change the design, `exec_` runs code in Figma, `auth_` is kit's own
//! sign-in); clients build approval rules on it.

pub mod auth;
pub mod live;
pub mod plugin;
pub mod read;
pub mod respond;
pub mod write;

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::bridge::Bridge;
use crate::figma::auth::OAuth;
use crate::figma::http::{BoxFuture, Http};
use crate::figma::store::FileStore;
pub use respond::ToolResult;

pub struct Ctx {
    pub http: Arc<dyn Http>,
    pub files: FileStore,
    pub bridge: Arc<Bridge>,
    /// Set when kit signs in with an OAuth app instead of FIGMA_TOKEN.
    pub oauth: Option<Arc<OAuth>>,
    /// How long a live read waits for the plugin before falling back to REST.
    pub live_timeout: std::time::Duration,
}

pub type Handler = for<'a> fn(&'a Ctx, Args) -> BoxFuture<'a, ToolResult>;

pub struct Tool {
    /// Registered without a `kit_` prefix; the tier prefix is the permission contract.
    pub name: &'static str,
    pub description: &'static str,
    /// The published input schema, which also validates every call.
    pub schema: fn() -> Value,
    pub handler: Handler,
}

/// A handler from a closure-like block: `handler!(|ctx, args| { ... })`.
macro_rules! handler {
    (|$ctx:ident, $args:ident| $body:block) => {{
        #[allow(unused_variables)]
        fn handle<'a>(
            $ctx: &'a $crate::tools::Ctx,
            $args: $crate::tools::Args,
        ) -> $crate::figma::http::BoxFuture<'a, $crate::tools::ToolResult> {
            Box::pin(async move $body)
        }
        handle
    }};
}
pub(crate) use handler;

/// Validated arguments. A `null` reads as not given.
pub struct Args(Map<String, Value>);

impl Args {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).filter(|v| !v.is_null())
    }

    /// A string the schema requires.
    pub fn str(&self, key: &str) -> &str {
        self.opt_str(key).unwrap_or("")
    }

    pub fn opt_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::as_str)
    }

    pub fn opt_num(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(Value::as_f64)
    }

    pub fn opt_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(Value::as_bool)
    }

    pub fn strings(&self, key: &str) -> Option<Vec<String>> {
        self.get(key).and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
    }

    /// `offset` from a `[more: …]` footer.
    pub fn offset(&self) -> usize {
        self.opt_num("offset").unwrap_or(0.0) as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Read,
    Write,
    Delete,
    Exec,
    Auth,
}

pub fn tier_of(name: &str) -> Option<Tier> {
    match name.split('_').next() {
        Some("read") => Some(Tier::Read),
        Some("write") => Some(Tier::Write),
        Some("delete") => Some(Tier::Delete),
        Some("exec") => Some(Tier::Exec),
        Some("auth") => Some(Tier::Auth),
        _ => None,
    }
}

/// Every tool kit registers, in order; `auth_login` only with an OAuth app. Keep the
/// list short: each tool costs prompt tokens on every request.
pub fn tools(oauth: bool) -> Vec<Tool> {
    let mut tools = read::tools();
    tools.extend(write::tools());
    if oauth {
        tools.push(auth::login());
    }
    for (i, tool) in tools.iter().enumerate() {
        assert!(
            tier_of(tool.name).is_some(),
            "Tool \"{}\" has no tier prefix (read_/write_/delete_/exec_/auth_)",
            tool.name
        );
        assert!(
            tools[..i].iter().all(|t| t.name != tool.name),
            "Tool \"{}\" is registered twice",
            tool.name
        );
    }
    tools
}

/// The `tools/list` answer. Reads are read-only, every design change may destroy
/// work (a comment only adds), and every tool reaches Figma (open world).
pub fn list(tools: &[Tool]) -> Value {
    let listed: Vec<Value> = tools
        .iter()
        .map(|t| {
            let tier = tier_of(t.name);
            json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": (t.schema)(),
                "annotations": {
                    "readOnlyHint": tier == Some(Tier::Read),
                    "destructiveHint": !matches!(tier, Some(Tier::Read | Tier::Auth)) && t.name != "write_comment",
                    "openWorldHint": true,
                },
            })
        })
        .collect();
    json!({ "tools": listed })
}

/// Validates the arguments and runs the tool. Never fails: every outcome is an answer.
pub async fn call(ctx: &Ctx, tools: &[Tool], name: &str, args: &Value) -> ToolResult {
    let Some(tool) = tools.iter().find(|t| t.name == name) else {
        return respond::error(format!("MCP error -32602: Tool {name} not found"));
    };
    // No arguments at all is an empty object.
    let args = if args.is_null() {
        json!({})
    } else {
        args.clone()
    };
    if let Err(problems) = crate::schema::validate(&(tool.schema)(), &args) {
        return respond::error(format!(
            "MCP error -32602: Input validation error: Invalid arguments for tool {name}: {problems}"
        ));
    }
    let Value::Object(map) = args else {
        unreachable!("validated as an object")
    };
    (tool.handler)(ctx, Args(map)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `tools/list` is a contract with the Mamami plugin (approval rules) and with every
    /// model prompt: a change is deliberate and updates the golden file.
    #[test]
    fn lists_the_released_tools() {
        let golden: Value =
            serde_json::from_str(include_str!("../../tests/golden/tools.json")).unwrap();
        let listed = list(&tools(true));
        let (want, got) = (
            golden.as_array().unwrap(),
            listed["tools"].as_array().unwrap(),
        );
        let names = |tools: &[Value]| -> Vec<String> {
            tools
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(names(got), names(want));
        for (g, w) in got.iter().zip(want) {
            assert_eq!(g, w, "{} differs", w["name"]);
        }
    }

    #[test]
    fn registers_auth_login_only_with_an_oauth_app() {
        assert!(tools(false).iter().all(|t| t.name != "auth_login"));
        assert_eq!(tools(true).last().map(|t| t.name), Some("auth_login"));
    }

    #[test]
    fn stays_small_in_the_prompt_without_schema_noise() {
        let listed = list(&tools(true));
        let prompt: String = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                format!(
                    "{}{}{}",
                    t["name"].as_str().unwrap(),
                    t["description"].as_str().unwrap(),
                    t["inputSchema"]
                )
            })
            .collect();
        for noise in [
            "$schema",
            "9007199254740991",
            "propertyNames",
            "\"additionalProperties\":{}",
        ] {
            assert!(!prompt.contains(noise), "{noise}");
        }
        // ~2.4K tokens: every request carries the tool list.
        assert!(
            crate::format::js::units(&prompt) < 10_000,
            "{}",
            prompt.len()
        );
    }
}
