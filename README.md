# MCPHubSTDIO

Connect a stdio MCP client to one shared, local [MCPHub](https://github.com/samanhappy/mcphub). The Rust starter handles MCP 2026-07-28 discovery, legacy initialization and ping, and `tools/list` locally. The tool description includes the names and descriptions of configured backends so the agent can pick one before fetching its tool schemas.

Each Windows user gets a local profile. The first starter launches MCPHub through `npx`, and later starters use the running instance. MCPHub talks to backend servers and can keep stdio backends idle between calls. It uses JSON settings and listens only on loopback.

## Install

Use Windows x64 and Node.js 22 or later with `npx` on PATH. Run in PowerShell:

```powershell
irm https://raw.githubusercontent.com/kucharskill/MCPHubSTDIO/main/install.ps1 | iex
```

Run the same command to update the starter. MCPHub resolves its latest npm version whenever the shared hub starts.

For Codex, point one stdio MCP entry at the installed executable. Replace the username with yours:

```toml
[mcp_servers.mcphub]
command = 'C:\Users\you\AppData\Local\Programs\MCPHubSTDIO\mcphub-stdio.exe'
args = ['--allow-admin']
tool_timeout_sec = 300
```

In another stdio MCP client use the same command and arguments. Omit `--allow-admin` for clients that should only discover and call tools.

## Use

- `get_tool_commands` shows the server directory with no arguments. Pass `server` to get that MCP's tool names, descriptions and schemas. Add an exact `tool` name to get a single schema.
- `call_tool` takes the server name, exact tool name and its `arguments`. It returns the backend tool result.
- `add_mcp` registers a server and checks its live tool catalog. Supply `server`, `description`, and a `source` such as `npm:@scope/package`, `uvx:package`, `https://example.com/mcp`, or `local:alias`.
- `reload_mcp` reconnects a selected server and refreshes its catalog. `remove_mcp` removes its registration. Both accept `server`.

The starter stores the last verified catalog for each server configuration. When a refresh takes more than 300 ms, it can return that snapshot as `catalogSource: last_known` and update it when MCPHub replies. Tool calls use the live hub. On first use, fetching an uncached catalog waits for the hub. Startup may also prompt MCPHub to populate its own missing backend catalogs.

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

An agent allowed to add an npm or Python package can run its code as the current Windows user. Use repositories you trust and enable management only for clients you want to grant that access.

## Build

```powershell
cargo build --release --locked
node --test tests/stdio.test.mjs
```

Set `HUB_TEST_LIVE=1` to also test the real MCPHub npm package and a fixture stdio backend. GitHub Actions publishes the tested Windows EXE as a release asset after a successful push to `main`.
