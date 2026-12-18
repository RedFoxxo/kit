//! Settings from the environment, checked at startup.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub enum Credentials {
    /// Figma personal access token. Never logged or returned.
    Token(String),
    /// The user's own Figma OAuth app; kit signs in through the browser. The secret is never logged or returned.
    OAuth {
        client_id: String,
        client_secret: String,
    },
}

pub struct Config {
    pub credentials: Credentials,
    pub api_base: String,
    /// Where file snapshots and renders are cached, one folder per file key.
    pub cache_dir: PathBuf,
    /// Where the OAuth sign-in is kept.
    pub auth_file: PathBuf,
}

/// The user's home folder.
pub fn home() -> PathBuf {
    #[allow(deprecated)] // Correct on every platform since Rust 1.85.
    std::env::home_dir().unwrap_or_default()
}

/// kit's own folder: sign-in, bridge key, the plugin copy and the default cache.
pub fn kit_dir() -> PathBuf {
    home().join(".kit")
}

/// The secret the bridge plugin must send: read by `kit`, written into the plugin by `kit plugin`.
pub fn bridge_key_file(kit_dir: &Path) -> PathBuf {
    kit_dir.join("bridge.key")
}

/// Where the OAuth sign-in is kept.
pub fn auth_file(kit_dir: &Path) -> PathBuf {
    kit_dir.join("auth.json")
}

/// The environment variables that are valid text.
pub fn environment() -> HashMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

pub fn load_config(env: &HashMap<String, String>, kit_dir: &Path) -> Result<Config, String> {
    let get = |name: &str| {
        env.get(name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let (client_id, client_secret, token) = (
        get("FIGMA_CLIENT_ID"),
        get("FIGMA_CLIENT_SECRET"),
        get("FIGMA_TOKEN"),
    );
    let credentials = match (client_id, client_secret, token) {
        (Some(client_id), Some(client_secret), _) => Credentials::OAuth {
            client_id,
            client_secret,
        },
        (Some(_), None, _) | (None, Some(_), _) => {
            return Err(
                "kit: set both FIGMA_CLIENT_ID and FIGMA_CLIENT_SECRET, or neither.".into(),
            );
        }
        (None, None, Some(token)) => Credentials::Token(token),
        (None, None, None) => {
            return Err("kit: set FIGMA_CLIENT_ID and FIGMA_CLIENT_SECRET (a Figma OAuth app, to sign in through the browser), or FIGMA_TOKEN (a personal access token with the scopes file_content:read, file_metadata:read and file_comments:read, plus file_comments:write for write_comment).".into());
        }
    };
    Ok(Config {
        credentials,
        api_base: "https://api.figma.com".into(),
        cache_dir: get("KIT_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| kit_dir.join("cache")),
        auth_file: auth_file(kit_dir),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn prefers_the_oauth_app_to_a_personal_access_token() {
        let config = load_config(
            &env(&[
                ("FIGMA_CLIENT_ID", "id"),
                ("FIGMA_CLIENT_SECRET", " secret "),
                ("FIGMA_TOKEN", "figd_x"),
            ]),
            Path::new("/k"),
        )
        .unwrap();
        assert!(
            matches!(&config.credentials, Credentials::OAuth { client_id, client_secret } if client_id == "id" && client_secret == "secret")
        );
        assert_eq!(config.cache_dir, Path::new("/k/cache"));
    }

    #[test]
    fn refuses_half_an_oauth_app_and_no_credentials() {
        let half = load_config(
            &env(&[("FIGMA_CLIENT_ID", "id"), ("FIGMA_TOKEN", "figd_x")]),
            Path::new("/k"),
        );
        assert!(
            half.err()
                .unwrap()
                .contains("set both FIGMA_CLIENT_ID and FIGMA_CLIENT_SECRET")
        );
        let none = load_config(&env(&[("FIGMA_TOKEN", "  ")]), Path::new("/k"));
        assert!(none.err().unwrap().contains("or FIGMA_TOKEN"));
    }

    #[test]
    fn takes_a_token_and_a_cache_folder() {
        let config = load_config(
            &env(&[("FIGMA_TOKEN", "figd_x"), ("KIT_CACHE_DIR", "/tmp/c")]),
            Path::new("/k"),
        )
        .unwrap();
        assert!(matches!(&config.credentials, Credentials::Token(t) if t == "figd_x"));
        assert_eq!(config.cache_dir, Path::new("/tmp/c"));
    }
}
