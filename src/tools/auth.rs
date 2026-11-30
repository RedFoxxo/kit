//! `auth_login`: kit's own browser sign-in; changes no design.

use serde_json::json;

use crate::tools::respond::{failure, text};
use crate::tools::{Tool, handler};

/// Registered only when kit runs with an OAuth app (FIGMA_CLIENT_ID, FIGMA_CLIENT_SECRET).
pub fn login() -> Tool {
    Tool {
        name: "auth_login",
        description: "Sign in to Figma in the browser: opens Figma's sign-in page and answers once the user is back (or with the link, if they are not). Call it when a tool says the user is not signed in or the sign-in expired.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "force": { "description": "Sign in again even when signed in, e.g. to switch account", "type": "boolean" },
                },
            })
        },
        handler: handler!(|ctx, args| {
            let Some(oauth) = &ctx.oauth else {
                return failure(
                    "kit uses FIGMA_TOKEN; browser sign-in needs FIGMA_CLIENT_ID and FIGMA_CLIENT_SECRET.",
                    None,
                );
            };
            text(oauth.login(args.opt_bool("force").unwrap_or(false)).await)
        }),
    }
}
