//! One stdio connection owns one ephemeral Pie and its extension state.
use base64::{Engine, engine::general_purpose::STANDARD};
use pie_core::{Op, Output, Pie, tools::Status};
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::{QuitReason, RequestContext},
};
use serde_json::Value;
use tokio::sync::Mutex;

struct Mcp {
    tools: Vec<Tool>,
    pie: Mutex<Pie>,
}

pub async fn serve(pie: Pie) -> Result<(), String> {
    let mut tools = Vec::new();
    for reg in pie.registry.operations() {
        let Some(name) = reg.alias("mcp") else {
            continue;
        };
        let schema = reg
            .definition
            .parameters
            .as_object()
            .ok_or_else(|| format!("无效的 MCP 工具参数定义 {name}"))?;
        tools.push(Tool::new(
            name,
            reg.definition.description.clone(),
            schema.clone(),
        ));
    }
    let server = Mcp {
        tools,
        pie: Mutex::new(pie),
    };
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| e.to_string())?;
    match service.waiting().await.map_err(|e| e.to_string())? {
        QuitReason::JoinError(e) => Err(e.to_string()),
        _ => Ok(()),
    }
}

impl ServerHandler for Mcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("pie", env!("CARGO_PKG_VERSION")))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|t| t.name == name).cloned()
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        if request.is_some_and(|p| p.cursor.is_some()) {
            return Err(ErrorData::invalid_params("无效的分页游标", None));
        }
        Ok(ListToolsResult::with_all_items(self.tools.clone()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Serialise calls sharing a snapshot. Cancelling a queued request must
        // never interrupt the active operation.
        let mut pie = tokio::select! {
            biased;
            _ = ctx.ct.cancelled() => return Err(ErrorData::internal_error("已取消", None)),
            pie = self.pie.lock() => pie,
        };
        let reg = pie
            .registry
            .resolve("mcp", &request.name)
            .ok_or_else(|| ErrorData::invalid_params("未知的 MCP 工具", None))?;
        let op = Op {
            method: reg.name().into(),
            params: Value::Object(request.arguments.unwrap_or_default()),
        };
        pie.cancel.reset();
        let cancel = pie.cancel.clone();
        let work = pie.apply(op);
        tokio::pin!(work);
        let output = tokio::select! {
            biased;
            _ = ctx.ct.cancelled() => {
                cancel.cancel();
                work.await
            }
            result = &mut work => result,
        };
        Ok(match output {
            Ok(out) => result(out),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(e.to_string())]),
        }
        .into())
    }
}

fn result(out: Output) -> CallToolResult {
    let mut content = vec![ContentBlock::text(out.body().into_owned())];
    let mut failed = out.status != Status::Success;
    for file in out.attachments {
        if !file.mime.starts_with("image/") {
            content.push(ContentBlock::text(format!("附件：{}", file.name)));
            continue;
        }
        match file.bytes() {
            Ok(data) => content.push(ContentBlock::image(STANDARD.encode(data), file.mime)),
            Err(e) => {
                failed = true;
                content.push(ContentBlock::text(format!("无法读取工具图片：{e}")));
            }
        }
    }
    let mut reply = if failed {
        CallToolResult::error(content)
    } else {
        CallToolResult::success(content)
    };
    if out.content.is_object() {
        reply.structured_content = Some(out.content);
    }
    reply
}
