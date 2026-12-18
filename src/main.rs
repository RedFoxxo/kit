//! kit: a token-lean MCP server for Figma.

mod bridge;
mod config;
mod doctor;
mod figma;
mod format;
mod mcp;
mod schema;
mod tools;

#[cfg(test)]
mod replay;

use std::sync::Arc;

use bridge::Bridge;
use bridge::setup::{bridge_key, install};
use config::{Credentials, bridge_key_file, environment, kit_dir, load_config};
use figma::auth::{Auth, CALLBACK_PORT, LOGIN_WAIT, OAuth, OAuthOptions, TokenAuth, open_browser};
use figma::http::{Api, Network, Transport};
use figma::store::FileStore;
use figma::system_clock;

const HELP: &str = "kit: token-lean MCP server for Figma, spoken over stdio by an MCP client.

Usage:
  kit             serve MCP on stdio, with the bridge for the kit bridge Figma plugin
  kit plugin      copy the kit bridge plugin to ~/.kit/plugin and print its manifest path
  kit doctor      check the setup for editing: plugin files, bridge key, sign-in, figma-linux
                  (--json: the problems as one JSON object)
  kit fix <id>    repair one problem kit doctor reported

Settings come from the environment:
  FIGMA_CLIENT_ID, FIGMA_CLIENT_SECRET  your own Figma OAuth app, to sign in through the browser
  FIGMA_TOKEN                           or a personal access token
  KIT_CACHE_DIR                         where file snapshots are kept (default ~/.kit/cache)

Options:
  --version   print the version
  --help      print this help

https://github.com/RedFoxxo/kit";

// One thread: kit waits on the network, stdio and the plugin; big files are parsed on a blocking thread.
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let second = args.get(1).map(String::as_str);
    match args.first().map(String::as_str) {
        None => serve().await,
        Some("plugin") => plugin(),
        Some("doctor") => std::process::exit(doctor::doctor_command(second)),
        Some("fix") => std::process::exit(doctor::fix_command(second)),
        Some("--version" | "-V") => println!("kit {}", env!("CARGO_PKG_VERSION")),
        Some("--help" | "-h") => println!("{HELP}"),
        Some(other) => {
            eprintln!(
                "kit: unknown command \"{other}\". Usage: kit (MCP server on stdio) | kit plugin | kit doctor | kit fix <id> | kit --help"
            );
            std::process::exit(1);
        }
    }
}

/// `kit plugin`: copies the Figma plugin to a fixed folder (~/.kit/plugin), so it is
/// imported in Figma once and survives updates. Prints the manifest path on stdout.
fn plugin() {
    let target = match install(&kit_dir()) {
        Ok(target) => target,
        Err(e) => {
            eprintln!("kit: fatal: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("In Figma desktop: Plugins → Development → Import plugin from manifest…, then pick:");
    println!("{}", target.join("manifest.json").display());
}

async fn serve() {
    let env = environment();
    let dir = kit_dir();
    let config = load_config(&env, &dir).unwrap_or_else(|message| {
        eprintln!("{message}");
        std::process::exit(1);
    });
    install_tls();

    let net: Arc<dyn Transport> = Arc::new(Network::new());
    let (auth, oauth): (Arc<dyn Auth>, Option<Arc<OAuth>>) = match config.credentials {
        Credentials::Token(token) => (Arc::new(TokenAuth(token)), None),
        Credentials::OAuth {
            client_id,
            client_secret,
        } => {
            let oauth = Arc::new(OAuth::new(OAuthOptions {
                client_id,
                client_secret,
                file: config.auth_file,
                api_base: config.api_base.clone(),
                authorize_url: "https://www.figma.com/oauth".into(),
                port: CALLBACK_PORT,
                net: net.clone(),
                open: Arc::new(open_browser),
                now: system_clock(),
                login_wait: LOGIN_WAIT,
            }));
            (oauth.clone(), Some(oauth))
        }
    };
    let http = Arc::new(Api::new(auth, config.api_base, net));

    let key_file = bridge_key_file(&dir);
    let bridge = match bridge_key(&key_file) {
        Ok(key) => {
            let bridge = Bridge::new(key);
            bridge.start(&bridge::PORTS).await;
            bridge
        }
        // Reading and comments work without the bridge.
        Err(e) => Bridge::off(format!("cannot read or create {}: {e}", key_file.display())),
    };
    match bridge.port() {
        Some(port) => eprintln!("kit: bridge on port {port}"),
        None => eprintln!("kit: bridge off: {}", bridge.problem().unwrap_or_default()),
    }

    let ctx = Arc::new(tools::Ctx {
        files: FileStore::new(http.clone(), config.cache_dir, system_clock()),
        http,
        bridge: Arc::new(bridge),
        oauth: oauth.clone(),
        live_timeout: tools::live::LIVE_TIMEOUT,
    });
    let tools = Arc::new(tools::tools(oauth.is_some()));
    eprintln!("kit: ready on stdio");
    mcp::serve(ctx, tools).await;
}

/// aws-lc-rs, with X25519MLKEM768 first in the key exchange (rustls `prefer-post-quantum`).
fn install_tls() {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("no other TLS provider is installed");
}

#[cfg(test)]
mod tests {
    #[test]
    fn tls_prefers_post_quantum_key_exchange() {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let first = provider.kx_groups.first().expect("a key exchange group");
        assert_eq!(first.name(), rustls::NamedGroup::X25519MLKEM768);
    }
}
