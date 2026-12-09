//! The stdio server and client setup, on `sylphx-mcp-kit`: rmcp (the
//! official Rust MCP SDK) speaks the protocol, so version negotiation,
//! cancellation, pagination, tools, resources, and prompts track the MCP spec
//! with the SDK instead of a hand-written JSON-RPC loop.

use mcp_kit::rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, GetPromptRequestParams,
    GetPromptResponse, GetPromptResult, Implementation, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, ServerCapabilities,
    ServerConfig,
};
use mcp_kit::rmcp::service::RequestContext;
use mcp_kit::rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde_json::{json, Value};
use sylphx::Transport;

use crate::{tool_error, Server, INSTRUCTIONS};

/// The name clients register the server under, and its npm package.
const NAME: &str = "sylphx";
const PACKAGE: &str = "@sylphx/mcp";

/// A [`Server`] speaking full MCP (tools, resources, resource templates, prompts) over rmcp.
struct Stdio<T>(Server<T>);

impl<T: Transport + Send + Sync + 'static> ServerHandler for Stdio<T> {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_prompts()
            .build();
        let mut info = ServerConfig::new(capabilities).with_instructions(INSTRUCTIONS);
        info.server_info = Implementation::new(NAME, env!("CARGO_PKG_VERSION"))
            .with_title("Sylphx")
            .with_website_url("https://sylphx.com/docs");
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        serde_json::from_value(json!({ "tools": self.0.tools() }))
            .map_err(|e| ErrorData::internal_error(format!("bad tool list: {e}"), None))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request
            .arguments
            .map(Value::Object)
            .unwrap_or_else(|| json!({}));
        let result = self
            .0
            .call_tool(request.name.as_ref(), args)
            .await
            .unwrap_or_else(|(_, message)| tool_error(&message));
        let parsed: CallToolResult = serde_json::from_value(result)
            .map_err(|e| ErrorData::internal_error(format!("bad tool result: {e}"), None))?;
        Ok(parsed.into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        serde_json::from_value(json!({ "resources": self.0.resources() }))
            .map_err(|e| ErrorData::internal_error(format!("bad resource list: {e}"), None))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        serde_json::from_value(json!({ "resourceTemplates": self.0.resource_templates() })).map_err(
            |e| ErrorData::internal_error(format!("bad resource template list: {e}"), None),
        )
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let value = self
            .0
            .read_resource(&request.uri)
            .map_err(|(_, msg)| ErrorData::resource_not_found(msg, None))?;
        let parsed: ReadResourceResult = serde_json::from_value(value)
            .map_err(|e| ErrorData::internal_error(format!("bad resource result: {e}"), None))?;
        Ok(parsed.into())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        serde_json::from_value(json!({ "prompts": self.0.prompts() }))
            .map_err(|e| ErrorData::internal_error(format!("bad prompt list: {e}"), None))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let value = self
            .0
            .get_prompt(&request.name, &args)
            .map_err(|(_, msg)| ErrorData::invalid_params(msg, None))?;
        let parsed: GetPromptResult = serde_json::from_value(value)
            .map_err(|e| ErrorData::internal_error(format!("bad prompt result: {e}"), None))?;
        Ok(parsed.into())
    }
}

/// Serves `server` over stdin/stdout until the client disconnects.
pub async fn serve_stdio<T: Transport + Send + Sync + 'static>(
    server: Server<T>,
) -> std::io::Result<()> {
    serve_transport(server, mcp_kit::rmcp::transport::stdio()).await
}

/// Serves `server` over any rmcp transport (a pipe in tests).
pub async fn serve_transport<T, IO, E, M>(server: Server<T>, transport: IO) -> std::io::Result<()>
where
    T: Transport + Send + Sync + 'static,
    IO: mcp_kit::rmcp::transport::IntoTransport<mcp_kit::rmcp::RoleServer, E, M>,
    E: std::error::Error + Send + Sync + 'static,
{
    let running = Stdio(server)
        .serve(transport)
        .await
        .map_err(std::io::Error::other)?;
    running.waiting().await.map_err(std::io::Error::other)?;
    Ok(())
}

/// What `sylphx mcp setup` changes.
#[derive(Clone, Debug, Default)]
pub struct SetupOptions {
    /// Print the changes without writing them.
    pub dry_run: bool,
    /// Remove the entry instead of adding it.
    pub remove: bool,
    /// Only these clients (`claude-code`, `codex`, `cursor`, `vscode`,
    /// `vscode-insiders`, `claude-desktop`, `windsurf`, `gemini`); all
    /// installed ones when `None`.
    pub clients: Option<Vec<String>>,
}

/// Registers the Sylphx MCP server (`npx -y @sylphx/mcp`) with the MCP
/// clients on this machine (Claude Code, Codex, Cursor, VS Code, Claude
/// Desktop, Windsurf, Gemini CLI). Safe to repeat. Returns how many client
/// configurations changed.
pub fn setup(options: &SetupOptions) -> std::io::Result<usize> {
    let server = mcp_kit::setup::Server {
        name: NAME.into(),
        package: PACKAGE.into(),
        args: Vec::new(),
    };
    mcp_kit::setup::run(
        &server,
        &mcp_kit::setup::Options {
            dry_run: options.dry_run,
            remove: options.remove,
            clients: options.clients.clone(),
        },
    )
    .map_err(std::io::Error::other)
}
