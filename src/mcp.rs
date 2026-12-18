//! MCP over stdio through the shared `mcp-den` crate: den speaks the protocol (both eras,
//! cancellation, panic safety); kit supplies the tool list and runs the calls.

use std::sync::Arc;

use den::{Call, Handler, Reply};

use crate::tools::{self, Ctx, Tool};

/// The tools and what they run on, as den calls them.
struct Kit {
    ctx: Arc<Ctx>,
    tools: Arc<Vec<Tool>>,
}

impl Handler for Kit {
    async fn call(self: Arc<Self>, call: Call) -> Reply {
        tools::call(&self.ctx, &self.tools, &call.name, &call.arguments)
            .await
            .to_json()
            .into()
    }
}

fn server(tools: &[Tool]) -> den::Server {
    // The list is built once and says the same on every request.
    den::Server::new("kit", env!("CARGO_PKG_VERSION"), tools::list(tools))
}

/// Serves until stdin closes, then waits for the calls still running.
pub async fn serve(ctx: Arc<Ctx>, tools: Arc<Vec<Tool>>) {
    let handler = Arc::new(Kit {
        ctx,
        tools: tools.clone(),
    });
    server(&tools).serve(handler).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::Bridge;
    use crate::figma::http::{BoxFuture, Download, Http, Res, fail};
    use crate::figma::store::FileStore;
    use crate::figma::system_clock;
    use serde_json::{Value, json};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Figma that cannot be reached.
    struct Down;

    impl Http for Down {
        fn get<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, Res<Vec<u8>>> {
            Box::pin(async { Err(fail(0, "connection refused")) })
        }
        fn post<'a>(&'a self, _path: &'a str, _body: &'a Value) -> BoxFuture<'a, Res<Vec<u8>>> {
            Box::pin(async { Err(fail(0, "connection refused")) })
        }
        fn bytes<'a>(&'a self, _url: &'a str, _max: usize) -> BoxFuture<'a, Res<Download>> {
            Box::pin(async { Err(fail(0, "connection refused")) })
        }
    }

    /// Figma whose answers never come.
    struct Hanging;

    impl Http for Hanging {
        fn get<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, Res<Vec<u8>>> {
            Box::pin(std::future::pending())
        }
        fn post<'a>(&'a self, _path: &'a str, _body: &'a Value) -> BoxFuture<'a, Res<Vec<u8>>> {
            Box::pin(std::future::pending())
        }
        fn bytes<'a>(&'a self, _url: &'a str, _max: usize) -> BoxFuture<'a, Res<Download>> {
            Box::pin(std::future::pending())
        }
    }

    fn kit_on(http: Arc<dyn Http>, cache: &str) -> (Arc<Kit>, Arc<Vec<Tool>>) {
        let ctx = Arc::new(Ctx {
            files: FileStore::new(
                http.clone(),
                std::env::temp_dir().join(cache),
                system_clock(),
            ),
            http,
            bridge: Arc::new(Bridge::off("off in tests".into())),
            oauth: None,
            live_timeout: crate::tools::live::LIVE_TIMEOUT,
        });
        let tools = Arc::new(tools::tools(false));
        (
            Arc::new(Kit {
                ctx,
                tools: tools.clone(),
            }),
            tools,
        )
    }

    /// Writes `requests`, one per line, and returns the answers in id order.
    async fn exchange(requests: &[Value]) -> Vec<Value> {
        let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
        let (kit, tools) = kit_on(Arc::new(Down), "kit-mcp-test");
        let (output, mut written) = tokio::io::duplex(1 << 20);
        server(&tools).serve_on(input.as_bytes(), output, kit).await;
        let mut text = String::new();
        written.read_to_string(&mut text).await.unwrap();
        let mut answers: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        answers.sort_by_key(|a| a["id"].as_u64());
        answers
    }

    #[tokio::test]
    async fn the_server_is_kit_and_lists_its_tools() {
        let answers = exchange(&[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        ])
        .await;
        assert_eq!(answers[0]["result"]["serverInfo"]["name"], "kit");
        assert_eq!(
            answers[0]["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(answers[1]["result"], tools::list(&tools::tools(false)));
    }

    #[tokio::test]
    async fn a_call_runs_the_tool_and_an_unknown_one_is_an_error_answer() {
        let answers = exchange(&[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"no_such_tool","arguments":{}}}),
        ])
        .await;
        assert_eq!(answers[0]["result"]["isError"], true);
        assert_eq!(
            answers[0]["result"]["content"][0]["text"],
            "MCP error -32602: Tool no_such_tool not found"
        );
    }

    #[tokio::test]
    async fn a_cancelled_call_stops_and_gets_no_answer() {
        let (kit, tools) = kit_on(Arc::new(Hanging), "kit-mcp-cancel-test");
        let key = "Uf0Jb2M1xIqob6m37jDSrH";
        let (mut client, input) = tokio::io::duplex(1 << 16);
        let (output, mut written) = tokio::io::duplex(1 << 20);
        let server =
            tokio::spawn(async move { self::server(&tools).serve_on(input, output, kit).await });
        let send = |message: Value| format!("{message}\n");
        let call = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"read_outline","arguments":{"file":key}}});
        client.write_all(send(call).as_bytes()).await.unwrap();
        // Another request that is not cancelled still answers.
        let ping = json!({"jsonrpc":"2.0","id":8,"method":"ping"});
        client.write_all(send(ping).as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let cancel =
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}});
        client.write_all(send(cancel).as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the server ends once the cancelled call is gone")
            .unwrap();
        let mut text = String::new();
        written.read_to_string(&mut text).await.unwrap();
        let answers: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(answers.len(), 1, "{text}");
        assert_eq!(answers[0]["id"], 8);
    }
}
