//! MCP client and server. Local extension calls use an in-memory MCP connection.
use crate::{
    Attach, Config, Ctx, Host, Op, OpError, OpResult, Output, Pie, Registry, StoreType,
    config::McpSource,
    tools::{Attachment, Export, Status, valid_tool_name},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::{
    ErrorData, RoleClient, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::{QuitReason, RequestContext, RunningService},
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tokio::time::timeout;

struct Mcp {
    tools: Vec<Tool>,
    pie: Mutex<Pie>,
}

fn catalog(registry: &Registry) -> Result<Vec<Tool>, String> {
    let mut tools = Vec::new();
    for reg in registry.operations() {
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
    Ok(tools)
}

pub async fn serve(pie: Pie) -> Result<(), String> {
    let server = Mcp {
        tools: catalog(&pie.registry)?,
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

type Client = RunningService<RoleClient, ()>;
type Connections = Mutex<HashMap<u64, Arc<Mutex<Option<Client>>>>>;
const STARTUP: Duration = Duration::from_secs(15);

struct Endpoint {
    id: u64,
    source: McpSource,
    local: Option<Registry>,
}

impl Endpoint {
    fn discover(&self) -> Result<Vec<Tool>, String> {
        if let Some(local) = &self.local {
            // The embedded server's tools/list is exactly this catalog.
            return catalog(local);
        }
        // A synchronous SDK constructor may itself be called from a Tokio runtime.
        let discover = async {
            let mut client = self.connect(None).await?;
            let result = client.list_all_tools().await.map_err(|e| e.to_string());
            let _ = client.close().await;
            result
        };
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| e.to_string())?
                        .block_on(async { timeout(STARTUP, discover).await })
                        .map_err(|_| "发现工具超时".to_string())?
                })
                .join()
                .map_err(|_| "MCP 初始化线程异常".to_string())?
        })
    }

    async fn connect(&self, ctx: Option<&Ctx>) -> Result<Client, String> {
        match &self.source {
            McpSource::Local(_) => {
                let ctx = ctx.ok_or("本地 MCP 需要会话")?;
                let mut config = (*ctx.config).clone();
                config.expose = Default::default();
                config.mcp.spec = None;
                let llm = crate::llm::LlmClient::new(&config).map_err(|e| e.to_string())?;
                let registry = self.local.clone().ok_or("缺少本地 MCP 扩展")?;
                let server = Mcp {
                    tools: catalog(&registry)?,
                    pie: Mutex::new(Attach::Temp.open(
                        Host::Inline,
                        &config,
                        &ctx.storage,
                        llm,
                        registry,
                    )?),
                };
                let (client, host) = tokio::io::duplex(64 * 1024);
                tokio::spawn(async move {
                    if let Ok(service) = server.serve(host).await {
                        let _ = service.waiting().await;
                    }
                });
                ().serve(client).await
            }
            McpSource::Stdio { command, args, .. } => {
                let mut cmd = tokio::process::Command::new(command);
                cmd.args(args).kill_on_drop(true);
                let (transport, _) = TokioChildProcess::builder(cmd)
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map_err(|e| e.to_string())?;
                ().serve(transport).await
            }
            McpSource::Http { url, token_env, .. } => {
                let uri = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
                if uri.scheme() != "https"
                    && !(uri.scheme() == "http"
                        && matches!(uri.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
                {
                    return Err("MCP 远端地址需要 HTTPS".into());
                }
                #[allow(deprecated)]
                let _ = rustls::crypto::ring::default_provider().install_default();
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|e| e.to_string())?;
                let mut options = StreamableHttpClientTransportConfig::with_uri(url.clone());
                if let Some(var) = token_env {
                    let token = std::env::var(var)
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| format!("未设置环境变量 {var}"))?;
                    options = options.auth_header(token);
                }
                ().serve(StreamableHttpClientTransport::with_client(client, options))
                    .await
            }
        }
        .map_err(|e| e.to_string())
    }

    async fn call(&self, name: String, args: Value, ctx: &Ctx) -> OpResult {
        let Value::Object(arguments) = args else {
            return Err(OpError("MCP 参数必须是对象".into()));
        };
        let pool = ctx.state.get_or_init(Connections::default);
        let slot = pool.lock().await.entry(self.id).or_default().clone();
        let peer = {
            let mut slot = slot.lock().await;
            if slot.as_ref().is_none_or(Client::is_closed) {
                let service = timeout(STARTUP, self.connect(Some(ctx)))
                    .await
                    .map_err(|_| OpError("MCP 连接超时".into()))?
                    .map_err(OpError)?;
                *slot = Some(service);
            }
            slot.as_ref().unwrap().peer().clone()
        };
        let params = CallToolRequestParams::new(name).with_arguments(arguments);
        // rmcp sends notifications/cancelled when this request future is dropped.
        let limit = Duration::try_from_secs_f64(ctx.config.timeout_seconds.max(1.0))
            .map_err(|_| OpError("无效的 timeout_seconds".into()))?;
        let reply = timeout(limit, peer.call_tool(params))
            .await
            .map_err(|_| OpError("MCP 工具调用超时".into()))?
            .map_err(|e| OpError(e.to_string()))?;
        output(ctx, reply)
    }
}

fn output(ctx: &Ctx, reply: CallToolResult) -> OpResult {
    let mut text = Vec::new();
    let mut attachments = Vec::new();
    for item in reply.content {
        match item {
            ContentBlock::Text(t) => text.push(t.text),
            ContentBlock::Image(image) => {
                let ext = crate::config::image_ext(&image.mime_type);
                if ext.is_empty() {
                    return Err(OpError("MCP 返回了不支持的图片格式".into()));
                }
                let data = STANDARD
                    .decode(image.data)
                    .map_err(|e| OpError(e.to_string()))?;
                let file = ctx
                    .storage
                    .store(ctx.session.dir(), StoreType::Blob { data: &data, ext })
                    .and_then(Attachment::from)
                    .map_err(|e| OpError(e.to_string()))?;
                attachments.push(file);
            }
            ContentBlock::Audio(_) => text.push("[音频]".into()),
            other => text.push(serde_json::to_string(&other).map_err(|e| OpError(e.to_string()))?),
        }
    }
    let mut out = Output::from(
        reply
            .structured_content
            .unwrap_or_else(|| Value::String(text.join("\n"))),
    );
    out.attachments = attachments;
    if reply.is_error == Some(true) {
        out.status = Status::Failed;
    }
    Ok(out)
}

/// Import tools after applying the native tool selection. Imported tools are never re-exported.
pub fn install(mut registry: Registry, config: &Config) -> Result<Registry, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if config.expose.mcp.is_empty() {
        return Ok(registry);
    }
    let original = registry.clone();
    let mut seen = std::collections::HashSet::new();
    for source in &config.expose.mcp {
        let name = match source {
            McpSource::Local(n)
            | McpSource::Stdio { name: n, .. }
            | McpSource::Http { name: n, .. } => n,
        };
        if !valid_tool_name(name) || !seen.insert(name) {
            return Err(format!("无效或重复的 MCP 服务名 {name:?}"));
        }
        let local = if matches!(source, McpSource::Local(_)) {
            let mut local = original.clone();
            local.filter("mcp", &[format!("{name}/*")])?;
            local.filter("tool", &[])?;
            Some(local)
        } else {
            None
        };
        let endpoint = Arc::new(Endpoint {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            source: source.clone(),
            local,
        });
        let tools = endpoint
            .discover()
            .map_err(|e| format!("MCP {name}: {e}"))?;
        if tools.is_empty() {
            return Err(format!("MCP {name} 没有可用工具"));
        }
        for tool in tools {
            let remote = tool.name.into_owned();
            let key = remote
                .strip_prefix(&format!("{name}__"))
                .unwrap_or(&remote)
                .replace('.', "_");
            let alias = format!("{name}__{key}");
            let op = format!("mcp/{name}/{key}");
            let endpoint = endpoint.clone();
            if let Some(defaults) = config.tools.defaults.get(&alias) {
                registry.defaults.insert(op.clone(), defaults.clone());
            }
            registry.define(
                &op,
                tool.description.as_deref().unwrap_or(&key),
                Value::Object((*tool.input_schema).clone()),
                Arc::new(move |args, ctx| {
                    let endpoint = endpoint.clone();
                    let remote = remote.clone();
                    Box::pin(async move {
                        tokio::select! {
                            biased;
                            _ = ctx.cancelled() => Ok(Output::text(crate::cancel::CANCEL_TEXT).cancelled()),
                            result = endpoint.call(remote,args,&ctx) => result,
                        }
                    })
                }),
                [("tool".into(), Export::Alias(alias))].into(),
            )?;
        }
    }
    Ok(registry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Storage, cancel::Cancel};
    use serde_json::json;

    #[tokio::test]
    async fn local_cancellation_releases_the_connection() {
        let started = Arc::new(tokio::sync::Notify::new());
        let notify = started.clone();
        let mut ext = Registry::new("fixture");
        ext.define(
            "work",
            "Wait until cancelled",
            json!({"type":"object"}),
            Arc::new(move |args, ctx| {
                let notify = notify.clone();
                Box::pin(async move {
                    if args["wait"] == true {
                        notify.notify_one();
                        ctx.cancelled().await;
                    }
                    Ok(Output::text("done"))
                })
            }),
            [("mcp".into(), Export::Default)].into(),
        )
        .unwrap();
        let mut registry = Registry::default();
        registry.merge(ext).unwrap();
        let mut config = Config::default();
        config.expose.mcp.push(McpSource::Local("fixture".into()));
        let registry = install(registry, &config).unwrap();
        let ctx = Ctx {
            cancel: Some(Cancel::new()),
            storage: Storage::at(
                std::env::temp_dir().join(format!("pie-local-mcp-{}", std::process::id())),
            ),
            ..Default::default()
        };
        timeout(Duration::from_secs(5), async {
            let cancel = ctx.cancel.as_ref().unwrap();
            let args = json!({"wait":true});
            let (out, ()) = tokio::join!(
                registry.dispatch("fixture__work", &args, ctx.clone()),
                async {
                    started.notified().await;
                    cancel.cancel();
                }
            );
            assert_eq!(out.unwrap().status, Status::Cancelled);
            cancel.reset();
            let next = registry
                .dispatch("fixture__work", &json!({}), ctx)
                .await
                .unwrap();
            assert_eq!(next.content, "done");
        })
        .await
        .unwrap();
    }

    #[test]
    fn images_are_stored_separately_from_structured_results() {
        let dir = std::env::temp_dir().join(format!("pie-mcp-image-{}", std::process::id()));
        let ctx = Ctx {
            storage: Storage::at(&dir),
            ..Default::default()
        };
        let mut reply = CallToolResult::success(vec![
            ContentBlock::text("duplicate"),
            ContentBlock::image(STANDARD.encode(b"fixture"), "image/png"),
        ]);
        reply.structured_content = Some(json!({"n":1}));
        let out = output(&ctx, reply).unwrap();
        assert_eq!(out.content, json!({"n":1}));
        assert_eq!(out.attachments[0].bytes().unwrap(), b"fixture");
        let _ = std::fs::remove_dir_all(dir);
    }
}
