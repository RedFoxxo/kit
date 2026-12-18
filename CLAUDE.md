# CLAUDE.md

Guidance for working in this repository.

## What this is

**kit** is an MCP server for Figma that keeps the assistant's context small.
It runs on the user's machine (stdio), reads files through Figma's REST API
with a browser sign-in (the user's own OAuth app) or a personal access token,
and edits them through the "kit bridge" Figma
plugin (`plugin/`) connected over a loopback WebSocket, because the REST API
cannot change nodes.

kit is generic: it must not mention or depend on any other plugin, tool or
company workflow.

Status: the Rust rewrite of the TypeScript 1.2.1 with the same
tools and answers. Released as one executable (GitHub Release binaries,
install scripts, Claude Desktop bundle, crates.io `kit-mcp`); clients run
`kit`. The Figma plugin in `plugin/` stays JavaScript and is embedded in the
executable.

## Token budget rules

These are the reason kit exists. Every change must keep them:

- **Few tools.** The tool list is sent with every request. `tools::list`
  serves it without schema noise (draft URL, safe-integer bounds, record
  keywords); a test in `src/tools/mod.rs` caps names, descriptions and schemas
  at 10,000 characters, and `tests/golden/tools.json` pins the list.
- **Text first.** Answers are plain text lines, not JSON trees. A page is at
  most `PAGE_CHARS` (20,000) characters; longer answers end with a
  `[more: …; offset=N]` footer, never a cut in the middle of a line.
- **Pictures last.** `read_render` is the only tool returning an image. It is
  size-capped and states its token cost.
- **Download once.** `read_render` over REST asks only for the node it renders
  (`FileStore::node_info`); `FileStore` checks the version with `/meta` (at most once
  a minute per file) and downloads the file only when the version changed;
  snapshots and renders are cached on disk by version.

## Stack

Rust (edition 2024, stable, 1.89 or newer): `tokio` (current-thread runtime;
big files are parsed on a blocking thread), `reqwest` with rustls and aws-lc-rs (post-quantum key exchange first),
`aws-lc-rs` (PKCE, WebSocket handshake, random keys), `serde`/`serde_json` (with
`preserve_order`) and `indexmap`, `regex`, `unicode-normalization`, `base64`,
`url`, and `mcp-den` (the shared MCP stdio layer). `src/bridge/ws.rs` is a
minimal WebSocket server. Add a crate only for a
concrete need these cannot meet.

The version lives only in `Cargo.toml`. Commands, trying the plugin by hand
and releasing: `DEVELOPMENT.md`.

## Configuration

Environment variables are listed in `README.md` (Settings); `src/config.rs`
checks them. `FIGMA_TOKEN`, `FIGMA_CLIENT_SECRET` and the OAuth tokens must
**never** be logged or returned: `Auth::secrets()` lists them and
`figma/http.rs`/`figma/auth.rs` redact them from errors. Everything kit keeps
lives in `~/.kit`: `auth.json` and `bridge.key` (mode 600), `plugin/`, and
`cache/` (folders mode 700). The TypeScript kit used the same files, so both
can run on one machine.

## Answers match the TypeScript build

Answers are text the model reads, and the port kept them byte for byte.
`src/format/js.rs` does what JavaScript did where Rust differs: number to
text, `Math.round`, `toFixed` (exact ties round up), lengths and cuts in
UTF-16 units, `\s` and `trim`, accent folding, `localeCompare` for style
names. Use it for every number or cut that reaches an answer. `FigmaFile`
keeps nodes in the order the TypeScript map held them (a stack walk, last
child first), which is the order `read_search` lists matches in.

Figma files are parsed into typed nodes with only the fields kit reads
(`figma/types.rs`), so a big file costs memory only for those; a field of an
unexpected type reads as absent instead of failing the file (nested ones too).
Parsing runs on a big-stack thread with serde_json's depth limit off, so deeply
nested designs read. One download per file at a time (`FileStore` lock per key);
GET requests retry twice on 429/502/503/504 (`Retry-After` up to 10 s). The disk cache
keeps the downloaded bytes as they came.

## Sign-in rules

- Figma requires the client secret on token exchange and refresh, so kit
  never ships one: the user brings their own app.
- The callback listens on `127.0.0.1:7390` (`CALLBACK_PORT`), outside the
  bridge's 7380–7389; the app's redirect URL must match it exactly.
- Refresh is `POST /v1/oauth/token` with `grant_type=refresh_token`; only a 404 or
  an unsupported-grant answer sends kit once to the legacy `/v1/oauth/refresh`.
- Figma keeps one access token per user and app, and a refresh kills the old
  one. Several kit sessions share `auth.json`: before refreshing, and when
  Figma refuses a token, re-read the file first.
- A 403 also means "this token can't open that file". Refresh only when
  `/v1/me` refuses the token too.
- A refused refresh (4xx other than 408/429) deletes `auth.json`; a busy or
  failing Figma keeps it, and the token is used until it expires.
- The callback accepts one answer per sign-in (`state` checked first);
  repeated requests must not exchange the code again.

## Architecture

```
src/
  main.rs           `kit` (stdio server, starts the bridge), `kit plugin` (writes the embedded plugin with the bridge key to ~/.kit/plugin), `kit doctor`, `kit fix`, --version, --help
  doctor.rs         `kit doctor [--json]` (plugin files, bridge key, sign-in, figma-linux's plugin list) and `kit fix <id>`; figma-linux's settings are copied to a backup before a change
  mcp.rs            the `mcp-den` wiring: `Kit` implements `den::Handler` (runs `tools::call`), `den::Server` with the tool list; den serves both protocol eras (initialize, per-request _meta 2026-07-28, server/discover), ping, concurrent calls and `notifications/cancelled`
  schema.rs         arguments checked against the published input schema; unknown names refused
  config.rs         env loading, the home folder, ~/.kit, the bridge key and sign-in paths
  figma/
    auth.rs         TokenAuth (FIGMA_TOKEN) and OAuth: browser sign-in with PKCE and a loopback callback, shared token file, refresh
    guard.rs        which addresses an image URL may reach (public and loopback only); the resolver that enforces it at connection time
    http.rs         Transport (the network; tests fake Figma there), Http (what tools call; the replay fakes it), Api: auth header, one retry after a refresh, redaction
    refs.rs         file keys and node ids from URLs
    store.rs        FileStore (version check, disk cache) and FigmaFile (flat node list, parent index, screen of a node)
    types.rs        the subset of Figma's REST shapes kit reads, parsed leniently
  format/
    mod.rs          paging, colors, sizes, text in reading order
    js.rs           JavaScript's number, string and sort behaviour (see above)
  tools/
    mod.rs          Ctx, tool registration, tier check, MCP annotations, the compact tools/list, call
    respond.rs      text and image answers, failures, open_file, resolve_ids, file_header
    plugin.rs       pick the plugin running in the named file (refuses an outdated one), run a change, report it
    live.rs         live reads: ask the plugin's `read` method, build a FigmaFile from its REST-shaped answer, fall back to REST in the same call
    read.rs         read_outline, read_frame_text, read_search, read_comments, read_structure,
                    read_styles (variables through the plugin), read_render (live through the plugin when it runs in the file), read_bridge (with the selection)
    write.rs        write_props, write_create (nested children, components, variant sets), write_comment (REST), delete_nodes, exec_run;
                    image props read from files and URLs into base64 for the plugin
    auth.rs         auth_login, registered only with an OAuth app
  bridge/
    ws.rs           minimal RFC 6455 server: loopback only, loopback Host, origin "null" or none, 10 s to send the handshake, a `?key=` in the address refused (outdated plugin), text frames up to 64 MB
    mod.rs          ports 7380–7389 (first free), connections, request/response by id with timeout, count of refused handshakes
    setup.rs        bridge_key (~/.kit/bridge.key, created once) and install_plugin (writes the key into ui.html)
    testing.rs      (test) a fake plugin over a real WebSocket, raw handshakes
  replay.rs         (test) replays tests/golden/transcripts.json against the tools
plugin/             the Figma plugin, plain JS: manifest.json, code.js (Plugin API methods), ui.html (WebSocket)
tests/golden/       tools.json (the released tools/list), transcripts.json (recorded calls with their answers), the fixture files
tests/plugin/       plugin/code.js run in Node on a fake `figma` (node --test, no npm)
```

## Bridge rules

- The plugin connects to every port in the range, so several kit sessions can
  share one Figma. A kit session edits only the plugin whose file key (or,
  when Figma hides it, file name) matches the file in the call. Never guess.
- Every plugin method that changes the document ends with `figma.commitUndo()`,
  so one tool call is one undo step, and answers with `{ changed, errors }`.
- After a change, `FileStore::forget` drops the in-memory snapshot. Figma's REST
  API shows plugin edits only seconds later, so until it reports a newer
  version, reads are marked `stale` and the answer header says so.
- `PROTOCOL` in `src/bridge/mod.rs` and in `plugin/code.js` must match. Bump
  both whenever a plugin method or its parameters change: kit then refuses the
  old plugin and tells the user to run `kit plugin` and relaunch it.
- `PORTS` in `src/bridge/mod.rs`, `PORTS` in `plugin/ui.html` and
  `devAllowedDomains` in `plugin/manifest.json` must list the same ports (a
  test in `src/bridge/setup.rs` checks both rules).
- The plugin must hold the key from `~/.kit/bridge.key`: origin "null" alone
  does not identify it, since a sandboxed iframe on any website sends it too.
  The key never travels. After the WebSocket opens, kit sends a nonce, the
  plugin answers with its own nonce and `HMAC-SHA256(key, "plugin:port:kitNonce:pluginNonce")`,
  and kit answers with `HMAC-SHA256(key, "server:port:pluginNonce:kitNonce")`
  (`proof` in `src/bridge/mod.rs`, `hmacHex` in `plugin/ui.html`, one shared
  test vector). Neither side acts on the other's messages before its proof is
  checked; a connection that has not answered in 10 s is closed, and at most 16
  wait at once. A plugin copy that still sends `?key=` is refused and counted,
  so `read_bridge` tells the user to run `kit plugin`. `plugin/ui.html` keeps
  the placeholder `const KEY = 'KIT_BRIDGE_KEY'`, which `install_plugin`
  replaces; never commit a real key. A process that listens on a port first
  never learns the key and cannot drive the plugin.
- **Live reads.** `plugin/code.js` `read({ detail, ids, depth })` answers in the
  shape of Figma's REST file JSON (only the fields `figma/types.rs` reads,
  Figma's defaults left out), so `FigmaFile::new` and the tools are the same for
  both sources; the header says `live` (`Source::Live`) instead of version and
  date. `detail`: `pages` (names, nothing loaded), `outline` (screens, no
  contents), `text` (search, frame text) or `full` (structure). Only the pages
  of the requested nodes are loaded (`loadAsync`), each node comes with the
  chain of parents above it, and more than `READ_LIMIT` nodes is an error.
  `tools/live.rs` falls back to REST for *every* failure (no bridge, plugin in
  another file, outdated, timeout `Ctx.live_timeout`, plugin error or closure,
  an answer that does not parse). A new tool that reads a file should go
  through `live::open` when the plugin can serve it, and its live answer must
  equal its REST answer (`tools/live.rs` tests compare them on the fixtures).
  The plugin's parameters belong to `PROTOCOL`.
- Plugin requests run one at a time (`queue` in `plugin/code.js`), so a call's
  selection and undo step are its own. `exec_run` ends its undo step even when
  the code throws.
- `plugin/code.js` runs inside Figma. `tests/plugin/fake-figma.mjs` runs it in Node
  against a fake `figma` that keeps the rules kit depends on (fonts loaded
  before text changes, removed nodes, variants must be components); still try
  a change by hand in a scratch file before relying on it.
- The plugin has no file or network access: the server reads images and sends
  their bytes. An image URL is fetched through `Network`'s guarded client
  (`figma/guard.rs`): http(s) only, public hosts and loopback, no private,
  link-local, unique-local or metadata address, at most 5 redirects with every
  hop checked, names resolved by kit itself so rebinding is refused.
- Figma runs plugin code on its main thread: one call that creates hundreds of
  nodes can take over a minute. Requests time out after 120 s, but the work
  may still finish; the timeout message says to check the file before retrying.

Tool names carry their tier as prefix (`read_`, `write_`, `delete_`, `exec_`,
`auth_` for kit's own sign-in, which changes no design).
Clients build approval rules on it, so a tool's prefix must match what it does.

A "screen" is a node directly on a page or in a section (or slide row) that is
not a container itself (`FigmaFile::frame_of`). Slides and FigJam files are read
like design files (slides are screens, notes and shapes with text carry their
text); the plugin cannot run there, so write tools say so.

## Tests

`cargo test` runs everything without network. `src/replay.rs` replays
`tests/golden/transcripts.json`: every tool call the TypeScript kit answered,
recorded through a real MCP client with a fake Figma API (routes by path) and
a scripted plugin over the real bridge. Each answer, Figma request and plugin
request must match; `DEVIATIONS` there lists the only allowed difference.
A tool change that changes an answer updates the transcript on purpose: add
or edit a step in `tests/golden/scenarios.json` and write the new answer
into `transcripts.json` by hand (the TypeScript recorder is gone).

Unit tests sit next to the code: sign-in (`figma/auth.rs`) against a fake
`Transport` with a temporary `auth.json` and a real loopback callback, one
port per test in 47395–47449 (a started sign-in holds its port); the bridge
(`bridge/`) with a fake plugin on ports 47380–47389; live reads (`tools/live.rs`) on 47450–47479; the replay on 47500+,
one per scenario. Tests run in parallel threads of one process: keep the
ranges apart.
Plugin tests (`node --test 'tests/plugin/*.test.mjs'`) run `plugin/code.js`
on `tests/plugin/fake-figma.mjs`. Tests check behavior a user would notice:
what an answer contains, what is left out, paging, which plugin gets a
change, what ends up in the document, and how many requests are made.
