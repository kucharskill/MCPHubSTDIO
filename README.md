# MCPHubSTDIO

Connect a stdio MCP client to one shared, local [MCPHub](https://github.com/samanhappy/mcphub). The Rust starter handles MCP 2026-07-28 discovery, legacy initialization and ping, and `tools/list` locally. Discovery lists the available integration prefixes.

Each Windows user gets a local profile. The first starter launches MCPHub through `npx`, and later starters use the running instance. MCPHub talks to backend servers and can keep stdio backends idle between calls. It uses JSON settings and listens only on loopback.

## Install

Install from PowerShell on Windows x64 with Node.js 22 or later and `npx` on PATH.

```powershell
irm https://raw.githubusercontent.com/kucharskill/MCPHubSTDIO/main/install.ps1 | iex
```

The installed starter checks GitHub Releases in the background at startup, at most once every 10 minutes per installation. It skips checks for the first 10 minutes after installation. New processes use the updated executable. Run the same command to update immediately or reinstall.

For local builds, place `mcphub-stdio.json` beside the executable with `{"updatePath":"C:/build/mcphub-stdio.exe"}`. Each startup checks that file instead of GitHub.

MCPHub resolves its latest npm version whenever the shared hub starts.

In Codex, point one stdio MCP entry at the installed executable under your Windows profile.

```toml
[mcp_servers.mcphub]
command = 'C:\Users\you\AppData\Local\Programs\MCPHubSTDIO\mcphub-stdio.exe'
tool_timeout_sec = 7500
```

## Tool timeouts

The starter waits up to 7,400 seconds for a tool reply. When it starts MCPHub, it sets a default of 7,200 seconds per backend request. Set the client timeout higher than both to allow time for startup.

To override these defaults, set values from 1 to 2,147,483,647 in whole milliseconds in the starter's environment. `MCPHUB_STDIO_REPLY_TIMEOUT_MS` applies to each new starter. `DEFAULT_REQUEST_TIMEOUT` takes effect when the shared hub next starts. An integration's `options.timeout` overrides the hub default. Idle shutdown and the starter's 120-second catalog timeout are separate.

## Use

- `get_tools({})` lists enabled integration prefixes and descriptions from the local profile.
- `get_tools({"prefix":"echo"})` lists tool names and descriptions. Use `get_tools({"prefix":["echo","notes"]})` for several integrations.
- `get_tools({"tools":["echo.repeat","notes.search"]})` returns the selected definitions with input schemas in request order. Use a one-element array for a single tool.
- `call({"tool":"echo.repeat","arguments":{"text":"hello"}})` runs the selected tool. Replace `echo.repeat` with a name returned by `get_tools`. For recognized argument errors, the starter includes the cached input schema if available.
- `add_mcp_as_integration` registers an MCP integration and checks its live tool catalog. Supply `server` as the integration name, along with `description` and a `source` such as `npm:@scope/package`, `uvx:package`, `https://example.com/mcp`, or `local:alias`.
- `reload_integration` reconnects a selected integration and refreshes its catalog. `remove_integration` removes its registration. Both accept the integration name in `server`.

Changing only `options.timeout` or `options.maxTotalTimeout` preserves the cached catalog. When a refresh takes more than 300 ms, it can return that snapshot as `catalogSource: last_known` and update it when MCPHub replies. Tool calls use the live hub. On first use, fetching an uncached catalog waits for the hub. Startup may also prompt MCPHub to populate its own missing backend catalogs.

The default profile is `%LOCALAPPDATA%\MCPHubSTDIO`, using port `31321`. It contains `mcp_settings.json`, the catalog cache, and `hub.log`. For a separate instance, pass both `--profile-dir` and a free `--port`. The hub stays up when a client closes its stdio connection. Its logs can include backend diagnostics, and its profile holds the local hub credentials.

To register an MCP with custom process arguments or credentials, define an alias in `sources.json` in the profile directory. The descriptor uses [MCPHub server configuration](https://github.com/samanhappy/mcphub) fields. Give the agent the alias and a short description of the backend's purpose.

```json
{
  "my-server": {
    "type": "stdio",
    "command": "node",
    "args": ["C:/tools/my-server/mcp.js"]
  }
}
```

Clients connected to the starter can add npm or Python packages and run their code as the current Windows user. Use packages you trust.

## CLI Hub

Add local commands in `cli_settings.json` beside `mcp_settings.json`. The launcher reads the file on each lookup. Existing MCP registrations reserve their prefixes, including disabled ones.

```json
{
  "node-info": {
    "description": "Check the local Node.js installation",
    "command": "node",
    "commands": {
      "version": { "description": "Show the Node.js version", "args": ["--version"], "cacheTtlSec": 600 },
      "help": { "description": "Show Node.js help", "args": ["--help"] }
    }
  }
}
```

Use `get_tools({"prefix":"node-info"})` to see the commands. Call `call({"tool":"node-info.version"})` to get JSON text with `exitCode`, `stdout` and `stderr`. A successful call returns exit code 0 and a version such as `v24.22.0`. A nonzero exit sets `isError`.

- Set integration-level `args` for fixed leading arguments, for example a script path for Node.js or `["-y","--prefer-online","your-package@latest"]` for `npx`. On Windows, use Node.js with bundled npm on PATH. Pass each argument as a separate string.
- Enable `"nativeCli": true` only for trusted clients. This exposes `prefix.native_cli` with a required `args` array. It always runs live. Interpreters, package runners and environment overrides can execute arbitrary code as your user.
- For a package with several programs, set `"nativeCli": {"description":"Run FFmpeg","args":["ffmpeg"]}` and add `"ffprobe_native_cli": {"description":"Run FFprobe","args":["ffprobe"],"native":true}` inside `commands`. Both append the caller’s `args` after the fixed arguments and always run live.
- Set an absolute `cwd`, string-valued `env` map and `timeoutMs` on the integration or override them per call. Calls also accept UTF-8 `stdin`. The default timeout is 120,000 ms and the maximum is 7,400,000 ms. Output is limited to 4 MiB per stream. Use files for binary output.
- Only named commands with positive `cacheTtlSec` cache successful results. Reserve this for stable, read-only output. The profile's `cli-cache` key includes the command, arguments, working directory, explicit environment and stdin. Timeouts, inherited environment changes and binary updates do not invalidate cached results.

## Diagnostics

Call `logs({})` for the profile's log folder and the 10 latest events across launcher processes. Use `logs({"hours":24,"limit":100})` for the last day. Filter by exact integration with `logs({"prefix":"node-info"})` or by command with `logs({"tool":"node-info.version"})`. The launcher searches summary files in the profile log folder and its subfolders. Pass `nextBefore` as `before` with the same time range to read older events.

By default, each launcher writes JSONL summaries and full traces under `%TEMP%\mcphub-stdio\logs\<profile hash>`. Traces include environment variables and MCP messages and may contain private data or secrets despite field masking. Set `MCPHUB_STDIO_LOG=summary` to record only summaries or `MCPHUB_STDIO_LOG=off` to disable recording. Delete traces after troubleshooting.

## Build

```powershell
cargo build --release --locked
node --test tests/stdio.test.mjs
```

Set `HUB_TEST_LIVE=1` to also test the real MCPHub npm package and a fixture stdio backend. GitHub Actions publishes the tested Windows EXE as a release asset after a successful push to `main`.
