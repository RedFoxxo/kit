//! File keys and node ids from what users paste: URLs, keys, ids.

use std::sync::LazyLock;

use regex::Regex;

static FILE_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"figma\.com/(?:file|design|proto|board|slides)/([A-Za-z0-9]+)").unwrap()
});
static BRANCH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/branch/([A-Za-z0-9]+)").unwrap());
static BARE_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9]{10,}$").unwrap());
static NODE_PARAM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[?&]node-id=([^&#]+)").unwrap());
static NODE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^I?[0-9]+[:-][0-9]+(?:;[0-9]+[:-][0-9]+)*$").unwrap());

/// File key from a Figma URL (`/file/`, `/design/`, `/proto/`, `/board/`, `/slides/`) or a bare key.
pub fn parse_file_key(input: &str) -> Option<String> {
    let text = input.trim();
    if let Some(url) = FILE_URL.captures(text) {
        // Branch URLs: /design/KEY/branch/BRANCH_KEY/... — the branch is the file to read.
        let branch = BRANCH.captures(text).map(|c| c[1].to_string());
        return Some(branch.unwrap_or_else(|| url[1].to_string()));
    }
    BARE_KEY.is_match(text).then(|| text.to_string())
}

/// Node id from `80:5478`, `80-5478` (URL form), an instance id like `I1:2;3:4`, or a URL with `node-id`.
pub fn parse_node_id(input: &str) -> Option<String> {
    let mut text = input.trim().to_string();
    if let Some(param) = NODE_PARAM.captures(&text) {
        text = decode_component(&param[1])?;
    }
    NODE_ID.is_match(&text).then(|| text.replace('-', ":"))
}

/// `decodeURIComponent`: `%XX` sequences as UTF-8; none when they are malformed.
fn decode_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "Uf0Jb2M1xIqob6m37jDSrH";

    #[test]
    fn reads_keys_and_node_ids_from_the_urls_figma_shares() {
        let url = format!("https://www.figma.com/design/{KEY}/Sportemocracy-App?node-id=78-6673");
        assert_eq!(parse_file_key(&url).as_deref(), Some(KEY));
        let branch = format!("https://www.figma.com/design/{KEY}/X/branch/BrAnChKey12/Y");
        assert_eq!(parse_file_key(&branch).as_deref(), Some("BrAnChKey12"));
        assert_eq!(parse_file_key("not a url"), None);
        let node = format!("https://www.figma.com/design/{KEY}/X?node-id=78-6673&t=abc");
        assert_eq!(parse_node_id(&node).as_deref(), Some("78:6673"));
        assert_eq!(parse_node_id("I12:3;45:6").as_deref(), Some("I12:3;45:6"));
        assert_eq!(parse_node_id("Home"), None);
        assert_eq!(
            parse_node_id("x?node-id=78%3A6673").as_deref(),
            Some("78:6673")
        );
        assert_eq!(parse_node_id("x?node-id=78%G1"), None);
        // Only ASCII digits are ids.
        assert_eq!(parse_node_id("١:٢"), None);
    }
}
