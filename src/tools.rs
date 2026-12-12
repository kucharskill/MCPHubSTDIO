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

const REPLY_TIMEOUT: Duration = Duration::from_secs(3600);

pub struct Gateway {
    pub hub: Hub,
    pub session: Uuid,
}

#[derive(Deserialize)]
struct Target {
    server: String,
    tool: Option<String>,
}

#[derive(Deserialize)]
struct Invocation {
    server: String,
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

impl Gateway {
    fn inventory(&self, include_descriptions: bool) -> String {
        let Ok(mut servers) = self.hub.profile.servers() else {
            return "The local server directory could not be read.".into();
        };
        servers.retain(|_, server| server.enabled);
        if servers.is_empty() {
            return "No backend MCP servers are registered yet.".into();
        }
        if !include_descriptions {
            let count = servers.len();
            let names = servers.into_keys().collect::<Vec<_>>().join(", ");
            return format!("Available integrations ({count}), including: {names}.");
        }

        servers
            .into_iter()
            .enumerate()
            .map(|(index, (name, server))| {
                let entry = format!("{}. `{name}`", index + 1);
                let description = server
                    .description
                    .unwrap_or_default()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if description.is_empty() {
                    entry
                } else {
                    format!("{entry}: {description}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn modern(context: &RequestContext<RoleServer>) -> bool {
        context
            .protocol_version()
            .is_some_and(|v| !v.has_initialize())
    }

    fn definitions(context: &RequestContext<RoleServer>) -> Vec<Tool> {
        let server = json!({"type":"string","description":"Integration name"});
        let mut description = String::from(
            "Call get_tool_commands({}) to list integrations and their descriptions. Pass a server name to get its tools and argument schemas for call_tool.",
        );
        if Self::modern(context) {
            description.push_str(" Read tool schemas from response.structuredContent.tools.");
        }
        vec![
            tool("get_tool_commands", description,
                json!({"server":server,"tool":{"type":"string","description":"Optional exact name to return just one tool schema"}}), &[])
                .with_annotations(ToolAnnotations::new().read_only(true)),
            tool("call_tool", "Run one backend MCP tool using its exact name and argument schema from get_tool_commands.",
                json!({"server":server,"tool":{"type":"string"},"arguments":{"type":"object"}}), &["server","tool"]),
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

    async fn dispatch(
        &self,
        params: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, String> {
        match params.name.as_ref() {
            "get_tool_commands" => {
                if params.arguments.as_ref().is_none_or(JsonObject::is_empty) {
                    return Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                        ContentBlock::text(self.inventory(true)),
                    ])));
                }
                let target: Target = parse(params.arguments)?;
                let server = server_name(&target.server)?;
                let (mut tools, catalog_source) =
                    catalog::get(self.hub.clone(), self.session, server.into()).await?;
                if let Some(tool) = target.tool {
                    tools.retain(|candidate| candidate.name == tool);
                    if tools.is_empty() {
                        return Err("That tool is absent from the returned catalog".into());
                    }
                }
                let commands: Vec<_> = tools.iter().map(|tool| json!({
                    "tool":tool.name,"description":tool.description,"arguments":tool.input_schema,
                    "outputSchema":tool.output_schema,"annotations":tool.annotations
                })).collect();
                let catalog = json!({
                    "server":server,"callWith":"call_tool","catalogSource":catalog_source,"tools":commands
                });
                let result = if Self::modern(context) {
                    let names = tools.iter().map(|t| t.name.as_ref()).collect::<Vec<&str>>();
                    let summary = if names.is_empty() {
                        "No tools returned.".to_owned()
                    } else {
                        format!(
                            "Tools ({}): {}. Read response.structuredContent.tools for descriptions and argument schemas. Use entry.tool as the exact tool name in call_tool.",
                            names.len(),
                            names.join(", ")
                        )
                    };
                    let mut result = CallToolResult::success(vec![ContentBlock::text(summary)]);
                    result.structured_content = Some(catalog);
                    result
                } else {
                    CallToolResult::structured(catalog)
                };
                Ok(CallToolResponse::Complete(result))
            }
            "call_tool" => {
                let invocation: Invocation = parse(params.arguments)?;
                let server = server_name(&invocation.server)?;
                self.hub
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
                let mut request = CallToolRequestParams::new(invocation.tool)
                    .with_arguments(invocation.arguments);
                request.input_responses = params.input_responses;
                request.request_state = params.request_state;
                timeout(REPLY_TIMEOUT, client.peer().call_tool_once(request))
                    .await
                    .map_err(|_| {
                        "Backend tool response timed out. The outcome is unknown.".to_owned()
                    })?
                    .map_err(|_| {
                        "MCPHub did not return a tool result. The outcome is unknown.".into()
                    })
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
                self.hub
                    .api(
                        Method::POST,
                        &format!("/api/servers/{server}/reload"),
                        Some(json!({})),
                        catalog::HTTP_TIMEOUT,
                    )
                    .await?;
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
                "Call get_tool_commands({{}}) to list all integrations and their descriptions. {}",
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
