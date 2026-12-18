# Developing kit

`CLAUDE.md` holds the architecture, the token budget rules and the sign-in and
bridge rules. Read it before changing behaviour.

## Commands

kit is a Rust crate (stable Rust, 1.89 or newer). The plugin tests need
Node.js 22.12 or newer, without `npm install`.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                              # unit tests and the replay, no network
node --test 'tests/plugin/*.test.mjs'   # plugin/code.js on a fake Figma
cargo build --release                   # target/release/kit
```

Run them before every commit. CI (`.github/workflows/ci.yml`) runs the same on
every push to `main` and `stable` and on pull requests, with `cargo test` on
Linux, macOS and Windows.

## Replay and golden files

`tests/golden/tools.json` is the released `tools/list`: names, descriptions,
schemas and annotations are a contract with clients' approval rules and with
every model prompt, so a change there is deliberate.

`tests/golden/transcripts.json` holds every tool call of
`tests/golden/scenarios.json`, as the TypeScript kit 1.2.1 answered it: the
answer, the Figma requests (against a fake API serving `sample-file.json` or
`rich-file.json` by path) and the requests to a scripted plugin over the real
bridge. `src/replay.rs` replays them; the scripted plugin's answers live in
`plugin_answer` there. A change that alters an answer edits the step's
recorded answer by hand, in the same commit.

## Trying the plugin by hand

`plugin/ui.html` in the repository has a placeholder instead of the bridge
key, so Figma cannot use the repository folder directly. Build, then run

```sh
target/release/kit plugin
```

to write the plugin with your key to `~/.kit/plugin` (the path Figma imports),
and point your MCP client at `target/release/kit` instead of the installed
`kit`. The plugin files are embedded in the executable: after changing
`plugin/`, build, run `kit plugin` again and relaunch the plugin in Figma. Try
every change of `plugin/code.js` in a scratch file:
`tests/plugin/fake-figma.mjs` keeps only the rules kit depends on.

## Measuring tools/list

The tool list costs context on every request. Measure it after changing a
description or a schema:

```sh
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"size","version":"0"}}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  | FIGMA_TOKEN=x target/release/kit 2>/dev/null | tail -1 | wc -c
```

## Branches

| Branch | Purpose |
|---|---|
| `main` | Development. All work happens here. |
| `stable` | The default branch: the released state. Only the release workflow moves it. |

## Releasing

1. Bump `version` in `Cargo.toml` (the only place it lives: `kit --version`
   and `serverInfo.version` read it) and run `cargo build` so `Cargo.lock`
   follows. Turn `## Unreleased` in `CHANGELOG.md` into
   `## X.Y.Z — YYYY-MM-DD` (the workflow looks for `^## X.Y.Z — `).
2. If a plugin method or its parameters changed, bump `PROTOCOL` in both
   `src/bridge/mod.rs` and `plugin/code.js` (a test checks they match).
3. Commit on `main`, tag `vX.Y.Z`, push both.
4. The `release` workflow checks that the tag matches `Cargo.toml` and the
   changelog, runs the CI checks on the tag, builds the five binaries and
   `kit.mcpb` (`mcpb/build.sh`), starts the bundle on macOS and Linux
   (`mcpb/smoke.sh`), publishes a GitHub Release with the files, `SHA256SUMS`
   and the changelog section, moves `stable` to the release, then publishes
   `server.json` to the MCP Registry with the new version, bundle URL and
   checksum.
5. `cargo publish` puts the crate `kit-mcp` on crates.io (needs the crates.io
   sign-in; not automated).
6. Glama: put the release commit (`git rev-parse 'vX.Y.Z^{commit}'`) in
   **Pinned commit SHA** on the Glama admin page, save, then build and release
   (see below).

`mcpb/smoke.sh <kit.mcpb>` unpacks the bundle with every file 0600 (and the
quarantine flag on macOS), starts it through `launch.sh` with
`FIGMA_TOKEN=placeholder`, no OAuth settings and a throwaway `HOME`, and
expects `tools/list` to equal `tests/golden/tools.json` without `auth_login`,
which is registered only with an OAuth app.

`mcpb/manifest.json` is the bundle's manifest (the settings Claude Desktop
asks for); the build adds the version and the tool list. On macOS and Linux
the bundle starts `/bin/sh server/launch.sh`, never the binary directly
(mcpb issue #294: files extracted without the execute bit, quarantine flag
kept).

Asset names (`kit-linux-x64`, `kit-linux-arm64`, `kit-macos-x64`,
`kit-macos-arm64`, `kit-windows-x64.exe`, plus `kit.mcpb` and `SHA256SUMS`)
are a contract with `install.sh`, `install.ps1` and the Mamami installer:
never rename them. Linux builds are static (musl); aws-lc (TLS) compiles C, so
the musl jobs install `musl-tools` and build with `CC_<target>=musl-gcc`
(clang with the host's glibc headers fails to link aws-lc).

Version and name places: `Cargo.toml` (version, crate `kit-mcp`), the
changelog heading and the tag. `server.json` and `mcpb/manifest.json` carry
`0.0.0` placeholders the workflow fills in; `MCP_PUBLISHER_VERSION` in
`release.yml` and the mcpb version in `mcpb/build.sh` are bumped by hand.

## Install scripts

`install.sh` (Linux, macOS) and `install.ps1` (Windows PowerShell 5.1+)
download a release file, check it against `SHA256SUMS`, install it, and say
to run `kit plugin`. Users run them from `main`:

```sh
curl -fsSL https://raw.githubusercontent.com/RedFoxxo/kit/main/install.sh | sh
irm https://raw.githubusercontent.com/RedFoxxo/kit/main/install.ps1 | iex
```

Default folders: `~/.local/bin`, or `%LOCALAPPDATA%\Programs\kit` on
Windows. `KIT_VERSION`, `KIT_INSTALL_DIR` and `KIT_NO_MODIFY_PATH` are a
contract with the Mamami installer. CI runs both against the latest release
on Linux, macOS and Windows, twice each.

## Glama

Glama lists kit from `stable`. It does not build the repository's
`Dockerfile` (that one is for `docker build` users); its image comes from the
form at <https://glama.ai/mcp/servers/RedFoxxo/kit/admin/dockerfile>:

| Field | Value |
|---|---|
| Pinned commit SHA | `git rev-parse 'vX.Y.Z^{commit}'` |
| Placeholder parameters | `{"FIGMA_TOKEN": "placeholder"}` |
| CMD arguments | `["mcp-proxy", "--", "kit"]` |

Build steps:

```json
[
  "apt-get update && apt-get install -y --no-install-recommends build-essential ca-certificates curl && rm -rf /var/lib/apt/lists/*",
  "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --profile minimal",
  ". \"$HOME/.cargo/env\" && cargo build --release --locked",
  "install -m 0755 target/release/kit /usr/local/bin/kit"
]
```

Environment variables JSON schema (no `required`: kit needs `FIGMA_TOKEN` or
both OAuth values, and stops at startup without either):

```json
{
  "type": "object",
  "properties": {
    "FIGMA_TOKEN": { "type": "string", "description": "A Figma personal access token; or set FIGMA_CLIENT_ID and FIGMA_CLIENT_SECRET" },
    "FIGMA_CLIENT_ID": { "type": "string", "description": "Client id of your own Figma OAuth app, to sign in through the browser" },
    "FIGMA_CLIENT_SECRET": { "type": "string", "description": "Client secret of your own Figma OAuth app" },
    "KIT_CACHE_DIR": { "type": "string", "description": "Where file snapshots are kept (default ~/.kit/cache)" }
  }
}
```
