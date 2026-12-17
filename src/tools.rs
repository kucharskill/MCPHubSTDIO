use crate::{catalog, hub::Hub};
use reqwest::{Method, Url};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, JsonObject,
        ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
        Tool, ToolAnnotations,
    },
    service::RequestContext,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::time::timeout;
use uuid::Uuid;

fn reply_timeout() -> Duration {
    Duration::from_millis(crate::hub::timeout_ms("MCPHUB_STDIO_REPLY_TIMEOUT_MS", 7_400_000).into())
}

pub struct Gateway {
    pub hub: Hub,
    pub session: Uuid,
}

#[derive(Deserialize)]
struct Target {
    server: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Query {
    Prefix(Prefixes),
    Tools(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Prefixes {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    tool: String,
    #[serde(default)]
    arguments: JsonObject,
}

#[derive(Deserialize)]
struct Add {
    server: String,
    source: String,
    description: String,
}

fn parse<T: serde::de::DeserializeOwned>(arguments: Option<JsonObject>) -> Result<T, String> {
    serde_json::from_value(Value::Object(arguments.unwrap_or_default()))
        .map_err(|error| error.to_string())
}

fn server_name(name: &str) -> Result<&str, String> {
    if name.len() <= 80
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return Ok(name);
    }
    Err("Use a server name of up to 80 ASCII letters, digits, hyphens or underscores".into())
}

fn package(value: &str, scoped: bool) -> bool {
    let tail = value.strip_prefix('@').filter(|_| scoped).unwrap_or(value);
    let (name, version) = tail.split_once('@').unwrap_or((tail, ""));
    let component = |part: &str| {
        part.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    };
    let valid_name = if value.starts_with('@') {
        scoped
            && name
                .split_once('/')
                .is_some_and(|(scope, name)| component(scope) && component(name))
    } else {
        component(name)
    };
    valid_name && value.len() <= 256 && (!tail.contains('@') || component(version))
}

fn descriptor(hub: &Hub, input: &Add) -> Result<Value, String> {
    let source = input.source.as_str();
    let mut config = if let Some(alias) = source.strip_prefix("local:") {
        hub.profile
            .source(server_name(alias)?)
            .map_err(|e| e.to_string())?
            .filter(Value::is_object)
            .ok_or_else(|| "No such local source in sources.json".to_owned())?
    } else if let Some(spec) = source.strip_prefix("npm:") {
        if !package(spec, true) {
            return Err(
                "Use an npm registry package name with an optional @version or @tag".into(),
            );
        }
        json!({"type": "stdio", "command": "npx", "args": ["-y", "--prefer-online", spec]})
    } else if let Some(spec) = source.strip_prefix("uvx:") {
        if !package(spec, false) {
            return Err("Use a Python registry package name with an optional @version".into());
        }
        json!({"type": "stdio", "command": "uvx", "args": [spec]})
    } else {
        let url =
            Url::parse(source).map_err(|_| "Use npm:, uvx:, local: or a Streamable HTTP URL")?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(
                "Use a Streamable HTTP URL without inline credentials or a fragment".into(),
            );
        }
        json!({"type": "streamable-http", "url": url.as_str()})
    };
    if input.description.trim().is_empty() || input.description.len() > 512 {
        return Err("Provide a short server description (1 to 512 characters)".into());
    }
    if config["type"] == "stdio" || config.get("command").is_some() {
        config["startOnDemand"] = json!(true);
    }
    config["enabled"] = json!(true);
    config["description"] = json!(input.description);
    Ok(config)
}

fn tool(name: &'static str, desc: impl Into<String>, properties: Value, required: &[&str]) -> Tool {
    Tool::new(name, desc.into(), Arc::new(json!({
        "type": "object", "properties": properties, "required": required, "additionalProperties": false
    }).as_object().expect("tool schema object").clone()))
}

fn split_name(name: &str) -> Result<(&str, &str), String> {
    let (prefix, tool) = name
        .split_once('.')
        .filter(|(_, t)| !t.is_empty())
        .ok_or("Use prefix.tool")?;
    Ok((server_name(prefix)?, tool))
}

fn numbered(lines: Vec<String>) -> String {
    let count = lines.len();
    lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| format!("[{:02}] {line}", count - i))
        .collect::<Vec<_>>()
        .join("\n")
}

fn summary(name: &str, description: &str) -> String {
    let desc = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if desc.is_empty() {
        format!("`{name}`")
    } else {
        format!("`{name}`: {desc}")
    }
}

fn text(message: String) -> CallToolResponse {
    CallToolResponse::Complete(CallToolResult::success(vec![ContentBlock::text(message)]))
}

impl Gateway {
    fn inventory(&self, include_descriptions: bool) -> String {
        let Ok(servers) = self.hub.profile.servers() else {
            return "Cannot read integration prefixes.".into();
        };
        let count = servers.len();
        let lines = servers
            .into_iter()
            .map(|(name, config)| {
                summary(
                    &name,
                    if include_descriptions {
                        config["description"].as_str().unwrap_or_default()
                    } else {
                        ""
                    },
                )
            })
            .collect();
        format!(
            "Available integration prefixes ({count})\n{}",
            numbered(lines)
        )
    }

    fn modern(context: &RequestContext<RoleServer>) -> bool {
        context
            .protocol_version()
            .is_some_and(|v| !v.has_initialize())
    }

    fn definitions(context: &RequestContext<RoleServer>) -> Vec<Tool> {
        let server = json!({"type":"string","description":"Integration name"});
        let mut description = String::from(
            "Pass known prefixes directly in prefix (string or array) to list tool names and descriptions. Skip get_tools({}) unless you need integration descriptions or an updated list. Pass tools (array of prefix.name strings) for just the schemas you need.",
        );
        if Self::modern(context) {
            description.push_str(" For targeted schemas read response.structuredContent.tools.");
        }
        let names = json!({"type":"array","minItems":1,"items":{"type":"string","minLength":1}});
        let mut discovery = tool(
            "get_tools",
            description,
            json!({
                "prefix":{"anyOf":[server,names]},
                "tools":names
            }),
            &[],
        )
        .with_annotations(ToolAnnotations::new().read_only(true));
        Arc::make_mut(&mut discovery.input_schema)
            .insert("not".into(), json!({"required":["prefix","tools"]}));
        vec![
            discovery,
            tool("call","Run a tool by its full name (prefix.name) with arguments from get_tools.",json!({"tool":{"type":"string"},"arguments":{"type":"object"}}),&["tool"]),
            tool("add_mcp_as_integration", "Register an MCP integration and verify its live tool catalog. npm: and uvx: install and run the specified package. local: uses a source configured in the profile.",
                json!({"server":server,"source":{"type":"string","description":"npm:<package>, uvx:<package>, local:<alias> or Streamable HTTP URL"},"description":{"type":"string"}}), &["server","source","description"])
                .with_annotations(ToolAnnotations::new().destructive(false)),
            tool("reload_integration", "Reconnect a registered integration and fetch its current tool catalog.",
                json!({"server":server}), &["server"]),
            tool("remove_integration", "Remove a registered integration from this hub profile.",
                json!({"server":server}), &["server"])
                .with_annotations(ToolAnnotations::new().destructive(true)),
        ]
    }

    async fn discover(
        &self,
        query: Query,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, String> {
        let (prefixes, requested) = match query {
            Query::Prefix(Prefixes::One(p)) => (vec![p], vec![]),
            Query::Prefix(Prefixes::Many(ps)) => (ps, vec![]),
            Query::Tools(names) => {
                let mut ps = Vec::new();
                for name in &names {
                    let (prefix, _) = split_name(name)?;
                    if !ps.iter().any(|p| p == prefix) {
                        ps.push(prefix.to_owned());
                    }
                }
                (ps, names)
            }
        };
        if prefixes.is_empty() {
            return Err("Provide at least one prefix or tool name".into());
        }
        let mut pending = tokio::task::JoinSet::new();
        let mut catalogs = std::collections::BTreeMap::new();
        let enabled = self.hub.profile.servers().map_err(|e| e.to_string())?;
        for prefix in &prefixes {
            if !enabled.contains_key(server_name(prefix)?) {
                return Err(format!("Missing or disabled integration: {prefix}"));
            }
            if catalogs.insert(prefix.clone(), Vec::new()).is_some() {
                return Err("Duplicate prefix".into());
            }
        }
        for prefix in catalogs.keys().cloned() {
            let hub = self.hub.clone();
            let session = self.session;
            pending.spawn(async move {
                let result = catalog::get(hub, session, prefix.clone()).await;
                (prefix, result)
            });
        }
        let mut sources = serde_json::Map::new();
        while let Some(done) = pending.join_next().await {
            let (prefix, result) = done.map_err(|_| "Catalog lookup stopped")?;
            let (mut entries, source) = result.map_err(|e| format!("{prefix}: {e}"))?;
            for t in &mut entries {
                t.name = format!("{prefix}.{}", t.name).into();
            }
            sources.insert(prefix.clone(), json!(source));
            catalogs.insert(prefix, entries);
        }
        let source = if prefixes.len() == 1 {
            sources.remove(&prefixes[0]).unwrap()
        } else {
            Value::Object(sources)
        };
        if requested.is_empty() {
            let lines: Vec<_> = prefixes
                .iter()
                .flat_map(|p| &catalogs[p])
                .map(|t| summary(&t.name, t.description.as_deref().unwrap_or_default()))
                .collect();
            return Ok(text(format!(
                "Tools ({}, {})\n{}",
                lines.len(),
                source
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| source.to_string()),
                numbered(lines)
            )));
        }
        let mut tools = Vec::new();
        for name in requested {
            let (prefix, _) = split_name(&name)?;
            let t = catalogs[prefix]
                .iter()
                .find(|t| t.name == name)
                .ok_or_else(|| format!("{name} is absent from the returned catalog"))?;
            tools.push(t);
        }
        let catalog = json!({"callWith":"call","catalogSource":source,"tools":tools});
        let result = if Self::modern(context) {
            let names = tools.iter().map(|t| t.name.as_ref()).collect::<Vec<&str>>();
            let summary = format!(
                "Tools ({}): {}. Read response.structuredContent.tools for descriptions and inputSchema. Pass entry.name as tool in call.",
                names.len(),
                names.join(", ")
            );
            let mut result = CallToolResult::success(vec![ContentBlock::text(summary)]);
            result.structured_content = Some(catalog);
            result
        } else {
            CallToolResult::structured(catalog)
        };
        Ok(CallToolResponse::Complete(result))
    }
    async fn dispatch(
        &self,
        params: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, String> {
        match params.name.as_ref() {
            "get_tools" => {
                if params.arguments.as_ref().is_none_or(JsonObject::is_empty) {
                    return Ok(text(self.inventory(true)));
                }
                self.discover(parse(params.arguments)?, context).await
            }
            "call" => {
                let invocation: Invocation = parse(params.arguments)?;
                let (server, name) = split_name(&invocation.tool)?;
                let key = self
                    .hub
                    .profile
                    .catalog_key(server)
                    .map_err(|e| e.to_string())?;
                self.hub.ready().await?;
                let client = timeout(
                    catalog::HTTP_TIMEOUT,
                    catalog::connect(&self.hub, self.session, server),
                )
                .await
                .map_err(|_| "Timed out connecting to the selected MCP endpoint".to_owned())??;
                let mut request = CallToolRequestParams::new(name.to_owned())
                    .with_arguments(invocation.arguments);
                request.input_responses = params.input_responses;
                request.request_state = params.request_state;
                let mut response = timeout(reply_timeout(), client.peer().call_tool_once(request))
                    .await
                    .map_err(|_| {
                        "Backend tool response timed out. The outcome is unknown.".to_owned()
                    })?
                    .map_err(|_| {
                        "MCPHub did not return a tool result. The outcome is unknown.".to_owned()
                    })?;
                if let CallToolResponse::Complete(result) = &mut response
                    && result.is_error == Some(true)
                    && result
                        .content
                        .iter()
                        .filter_map(|block| block.as_text())
                        .any(|block| {
                            let message = block.text.to_ascii_lowercase();
                            [
                                "invalid arguments",
                                "invalid params",
                                "missing required argument",
                                "input validation error",
                            ]
                            .iter()
                            .any(|marker| message.contains(marker))
                        })
                    && let Some(tool) = catalog::snapshot(&self.hub, &key)
                        .and_then(|tools| tools.into_iter().find(|t| t.name == name))
                {
                    result.content.push(ContentBlock::text(format!(
                        "Last known inputSchema for {}: {}",
                        invocation.tool,
                        json!(tool.input_schema)
                    )));
                }
                Ok(response)
            }
            "add_mcp_as_integration" => {
                let input: Add = parse(params.arguments)?;
                let server = server_name(&input.server)?;
                let config = descriptor(&self.hub, &input)?;
                self.hub.ready().await?;
                self.hub
                    .api(
                        Method::POST,
                        "/api/servers",
                        Some(json!({"name":server,"config":config})),
                        catalog::HTTP_TIMEOUT,
                    )
                    .await?;
                self.verify_change(server, "added").await
            }
            "reload_integration" => {
                let target: Target = parse(params.arguments)?;
                let server = server_name(&target.server)?;
                self.hub.ready().await?;
                let mut config = self
                    .hub
                    .profile
                    .servers()
                    .map_err(|e| e.to_string())?
                    .remove(server)
                    .ok_or("The requested MCP is missing or disabled")?;
                if config["startOnDemand"] == true
                    && config["command"].is_string()
                    && (config["type"].is_null() || config["type"] == "stdio")
                {
                    // MCPHub restores the previous tool snapshot on a plain on-demand
                    // reconnect. Change the launch fingerprint so it discovers tools again.
                    if !config["env"].is_null() && !config["env"].is_object() {
                        return Err("Invalid integration environment".into());
                    }
                    config["env"]["MCPHUB_RELOAD_ID"] = json!(Uuid::new_v4().to_string());
                    self.hub
                        .api(
                            Method::PUT,
                            &format!("/api/servers/{server}"),
                            Some(json!({"config":config})),
                            catalog::HTTP_TIMEOUT,
                        )
                        .await?;
                } else {
                    catalog::reload(&self.hub, server).await?;
                }
                self.verify_change(server, "reloaded").await
            }
            "remove_integration" => {
                let target: Target = parse(params.arguments)?;
                let server = server_name(&target.server)?;
                self.hub.ready().await?;
                self.hub
                    .api(
                        Method::DELETE,
                        &format!("/api/servers/{server}"),
                        None,
                        catalog::HTTP_TIMEOUT,
                    )
                    .await?;
                Ok(CallToolResponse::Complete(CallToolResult::structured(
                    json!({"server":server,"status":"removed","directory":self.inventory(true)}),
                )))
            }
            _ => Err("Unknown or unavailable MCPHubSTDIO tool".into()),
        }
    }

    async fn verify_change(&self, server: &str, status: &str) -> Result<CallToolResponse, String> {
        let catalog = match catalog::live(&self.hub, self.session, server).await {
            Ok(catalog) => catalog,
            Err(error) => {
                return Err(format!(
                    "{server} was {status}, but live verification failed: {error}"
                ));
            }
        };
        let count = catalog.tools.len();
        catalog::store(&self.hub, server, catalog)?;
        Ok(CallToolResponse::Complete(CallToolResult::structured(
            json!({
                "server":server,"status":status,"liveTools":count,"directory":self.inventory(true)
            }),
        )))
    }
}

impl ServerHandler for Gateway {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::LATEST)
            .with_instructions(format!(
                "get_tools({{}}) result at startup (prefixes only, {:.0})\n{}",
                jiff::Timestamp::now(),
                self.inventory(false)
            ))
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(Self::definitions(&context)))
    }

    async fn call_tool(
        &self,
        params: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let result = tokio::select! {
            result = self.dispatch(params, &context) => result,
            _ = context.ct.cancelled() => Err("Request cancelled by the client".into()),
        };
        Ok(result.unwrap_or_else(|error| {
            CallToolResponse::Complete(CallToolResult::error(vec![ContentBlock::text(error)]))
        }))
    }
}
