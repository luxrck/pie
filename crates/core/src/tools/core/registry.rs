//! 操作的规范名、所有者和各出口的独立映射。
use std::collections::HashMap;
use std::sync::Arc;

use futures_util::FutureExt as _;
use serde_json::{Value, json};

use super::bash::Bash;
use super::contract::{
    CallFn, Ctx, OpDef, OpResult, Operation, ToolHandle, erased, err, schema_of,
};
use super::contract::{Handler, OpError};
use super::edit::Edit;
use super::read::Read;
use super::writ::writ;
use crate::event::Topic;
use crate::tools::spec::toml_to_json;

pub use crate::declaration::{Export, Exports};

#[derive(Clone, Debug)]
pub struct Registration {
    pub owner: String,
    pub definition: Arc<OpDef>,
    pub exports: Exports,
}
impl Registration {
    pub fn name(&self) -> &str {
        &self.definition.name
    }
    pub fn alias(&self, kind: &str) -> Option<String> {
        let name = self.name();
        match self.exports.get(kind)? {
            Export::Alias(a) => Some(a.clone()),
            Export::Default => Some(match kind {
                "command" => format!("/{}", name.replace('/', " ")),
                "mcp" => name.replace('/', "__"),
                _ => name.replace('/', "_"),
            }),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Registry {
    pub(super) notes: super::notes::Notes,
    pub(crate) operations: Vec<Registration>,
    pub(crate) defaults: HashMap<String, toml::Table>,
    owners: HashMap<String, String>,
    namespace: Option<String>,
    pub(crate) selected: bool,
    #[cfg(feature = "wasm")]
    pub(crate) hotkeys: Vec<(String, crate::wasm::Guest, usize)>,
    pub(crate) listeners: Vec<crate::event::ListenerDef>,
}

impl Registry {
    pub fn new(name: &str) -> Self {
        Self {
            namespace: Some(name.into()),
            ..Default::default()
        }
    }
    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    pub fn empty(defaults: HashMap<String, toml::Table>) -> Self {
        Self {
            defaults,
            ..Default::default()
        }
    }
    pub fn operations(&self) -> impl Iterator<Item = &Registration> {
        self.operations.iter()
    }
    pub fn operation(&self, name: &str) -> Option<&Registration> {
        self.operations.iter().find(|r| r.name() == name)
    }
    pub fn resolve(&self, kind: &str, alias: &str) -> Option<&Registration> {
        self.operations
            .iter()
            .find(|r| r.alias(kind).as_deref() == Some(alias))
    }
    pub fn register(&mut self, op: fn(&mut Self) -> Result<(), String>) -> Result<(), String> {
        op(self)
    }

    pub fn typed<T: Operation>(&mut self, name: &str, exports: Exports) -> Result<(), String> {
        let (description, parameters) = schema_of::<T>();
        let name = self.define(
            name,
            &description,
            parameters,
            Arc::new(erased::<T>),
            exports,
        )?;
        self.notes.tools.insert(name, Arc::new(T::system_note));
        Ok(())
    }
    pub fn define(
        &mut self,
        name: &str,
        description: &str,
        parameters: Value,
        call: CallFn,
        exports: Exports,
    ) -> Result<String, String> {
        let local = name;
        let name = match &self.namespace {
            Some(ns) if !name.starts_with(&format!("{ns}/")) => format!("{ns}/{name}"),
            _ => name.into(),
        };
        let owner = self
            .namespace
            .clone()
            .unwrap_or_else(|| name.split('/').next().unwrap().into());
        if !name.split('/').all(crate::tools::valid_tool_name)
            || !crate::tools::valid_tool_name(&owner)
            || (self.namespace.is_some()
                && (crate::op::reserved(&owner) || local.trim().is_empty()))
            || crate::op::reserved(&owner) && name.contains('/')
        {
            return Err(format!("非法或保留操作名: {name}"));
        }
        let definition = Arc::new(OpDef {
            name: name.clone(),
            description: description.into(),
            parameters,
            handler: Handler::Context(call),
        });
        self.insert(Registration {
            owner,
            definition,
            exports,
        })?;
        Ok(name)
    }

    fn insert(&mut self, reg: Registration) -> Result<(), String> {
        if let Some(prev) = self.operation(reg.name()) {
            return Err(format!(
                "操作 {} 冲突: {} 与 {}",
                reg.name(),
                prev.owner,
                reg.owner
            ));
        }
        for kind in reg.exports.keys() {
            let alias = reg.alias(kind).unwrap();
            match kind.as_str() {
                "tool" | "mcp" if !crate::tools::valid_tool_name(&alias) => {
                    return Err(format!("非法 {kind} 别名: {alias}"));
                }
                "command"
                    if !alias.strip_prefix('/').is_some_and(|a| {
                        a.starts_with(|c: char| c.is_ascii_alphabetic())
                            && a.split(' ').all(crate::tools::valid_tool_name)
                    }) =>
                {
                    return Err(format!("非法命令: {alias}"));
                }
                "command"
                    if !matches!(
                        (reg.name(), alias.as_str()),
                        ("context/clear", "/clear") | ("context/compact", "/compact")
                    ) && crate::commands::COMMANDS
                        .iter()
                        .any(|(n, _)| Some(*n) == alias.split_whitespace().next()) =>
                {
                    return Err(format!("命令 {alias} 冲突: core 与 {}", reg.name()));
                }
                "tool" | "command" | "mcp" => (),
                _ => return Err(format!("未知出口 {kind}")),
            }
            if kind == "tool" && !matches!(reg.definition.handler, Handler::Context(_)) {
                return Err(format!("宿主操作 {} 不能导出为工具", reg.name()));
            }
            if let Some(prev) = self.resolve(kind, &alias) {
                return Err(format!(
                    "{kind} {alias} 冲突: {} ({}) 与 {} ({})",
                    prev.name(),
                    prev.owner,
                    reg.name(),
                    reg.owner
                ));
            }
        }
        if reg.owner != reg.name() {
            self.owners.insert(reg.name().into(), reg.owner.clone());
        }
        self.operations.push(reg);
        Ok(())
    }
    pub fn merge(&mut self, other: Self) -> Result<(), String> {
        let mut next = self.clone();
        for op in other.operations {
            next.insert(op)?;
        }
        #[cfg(feature = "wasm")]
        next.hotkeys.extend(other.hotkeys);
        next.listeners.extend(other.listeners);
        next.notes.tools.extend(other.notes.tools);
        next.notes.groups.extend(other.notes.groups);
        next.notes.extensions.extend(other.notes.extensions);
        next.defaults.extend(other.defaults);
        *self = next;
        Ok(())
    }
    /// Narrow a single export without removing the canonical operations.
    pub fn filter(&mut self, kind: &str, spec: &[String]) -> Result<(), String> {
        if !matches!(kind, "tool" | "mcp" | "command") {
            return Err(format!("未知出口 {kind}"));
        }
        let mut next = self.clone();
        next.operations.clear();
        next.selected |= kind == "tool";
        for mut op in self.operations.iter().cloned() {
            if op.exports.contains_key(kind) {
                let mut selected = None;
                for item in spec {
                    let (pat, alias) = match item.split_once(" as ") {
                        Some((pat, a)) => (pat.trim(), Some(a.trim())),
                        None => (item.trim(), None),
                    };
                    if pat == op.name()
                        || kind == "tool" && op.alias(kind).as_deref() == Some(pat)
                        || pat == "*"
                        || pat.strip_suffix("/*").is_some_and(|ns| {
                            op.name().split_once('/').is_some_and(|(n, _)| n == ns)
                        })
                        || (kind == "tool"
                            && pat == "core"
                            && !op.name().contains('/')
                            && !matches!(op.name(), "exec" | "task" | "cu"))
                    {
                        selected = Some(if let Some(a) = alias {
                            Export::Alias(if kind == "command" {
                                format!("/{}", a.trim_start_matches('/'))
                            } else {
                                a.into()
                            })
                        } else {
                            op.exports[kind].clone()
                        });
                    }
                }
                if let Some(export) = selected {
                    op.exports.insert(kind.into(), export);
                } else {
                    op.exports.remove(kind);
                }
            }
            next.insert(op)?;
        }
        *self = next;
        Ok(())
    }

    pub fn tool<T: Operation>(mut self, name: &str) -> Self {
        self.typed::<T>(name, [("tool".into(), Export::Default)].into())
            .expect("工具已存在或无效");
        self
    }
    pub fn dynamic(
        mut self,
        name: &str,
        description: &str,
        parameters: Value,
        call: CallFn,
    ) -> Self {
        self.define(
            name,
            description,
            parameters,
            call,
            [("tool".into(), Export::Default)].into(),
        )
        .expect("工具已存在或无效");
        self
    }
    pub fn owner(mut self, name: &str, owner: &str) -> Self {
        if let Some(reg) = self.operations.iter_mut().find(|r| r.name() == name) {
            reg.owner = owner.into();
        }
        self.owners.insert(name.into(), owner.into());
        self
    }
    pub fn owners(&self) -> &HashMap<String, String> {
        &self.owners
    }
    pub fn configure(&mut self, config: &crate::Config) -> Result<(), String> {
        let mut next = self.clone();
        next.install_core()?;
        // An explicit host selection (e.g. --tools) takes precedence. A raw SDK
        // registry can only be narrowed by configuration, never gain a tool.
        if !next.selected
            && let Some(spec) = &config.expose.tools
        {
            next = crate::tools::spec::apply_spec(&spec.join(","), next, false)?;
        }
        for (kind, options) in [
            ("mcp", &config.mcp.spec),
            ("command", &config.expose.commands),
        ] {
            if let Some(spec) = options {
                next.filter(kind, spec)?;
            }
        }
        *self = next;
        Ok(())
    }

    pub(crate) fn install_core(&mut self) -> Result<(), String> {
        if self.operation("turn/cancel").is_some() {
            return Ok(());
        }
        for &(name, host) in crate::op::CORE {
            let mut exports = Exports::new();
            let mut description = String::new();
            if matches!(name, "context/clear" | "context/compact") {
                let alias = format!("/{}", name.split_once('/').unwrap().1);
                description = crate::commands::COMMANDS
                    .iter()
                    .find(|(cmd, _)| *cmd == alias)
                    .unwrap()
                    .1
                    .into();
                exports.insert("command".into(), Export::Alias(alias));
            }
            self.insert(Registration {
                owner: "core".into(),
                definition: Arc::new(OpDef {
                    name: name.into(),
                    description,
                    parameters: json!({"type":"object"}),
                    handler: if host {
                        Handler::Host
                    } else {
                        Handler::Immediate
                    },
                }),
                exports,
            })?;
        }
        Ok(())
    }

    /// **默认**内置工具：`read` / `edit` / `writ` / `bash`。
    ///
    /// `exec`（持久 Python 解释器）**不在这儿**（默认集尽量小：它是长活解释器，不用的人不该在 schema 里
    /// 付这份预算）。要它得**显式点名**：`--tools read,edit,writ,bash,exec` / `p.tools("exec")`。
    pub fn builtins(defaults: HashMap<String, toml::Table>) -> Self {
        ["read", "edit", "writ", "bash"]
            .into_iter()
            .fold(Self::empty(defaults), with_builtin)
    }

    pub fn names(&self) -> Vec<String> {
        self.operations
            .iter()
            .filter_map(|r| r.alias("tool"))
            .collect()
    }
    pub fn specs(&self) -> Vec<Value> {
        self.operations.iter().filter_map(|r|{
            let name=r.alias("tool")?;
            let d=&r.definition;
            Some(json!({"type":"function","function":{"name":name,"description":d.description,"parameters":d.parameters}}))
        }).collect()
    }
    /// 某个工具的 `[tools.<name>]` 配置表（没有就是空表）。
    ///
    /// bin / wasm 工具用它：整张表原样进调用载荷的 `config`（私有参数**不需要** `_` 前缀 ——
    /// stdin 的 JSON 自带命名空间，不会跟模型给的参数撞）。宿主自己也从这儿读 `timeout_seconds`
    /// （以前叫 `_timeout`），那是它唯一自己消费的键。
    pub fn config(&self, name: &str) -> toml::Table {
        self.defaults.get(name).cloned().unwrap_or_default()
    }

    /// SDK 句柄与嵌套调用共享同一份注册表。
    pub fn handle(self: &Arc<Self>, name: &str, mut ctx: Ctx) -> Option<ToolHandle> {
        let tool = self.get(name)?;
        ctx.tools = Some(self.clone());
        ctx.call.origin = "sdk";
        ctx.call.name.clone_from(&tool.name);
        Some(ToolHandle {
            name: name.to_owned(),
            description: tool.description.clone(),
            parameters: tool.parameters.clone(),
            registry: self.clone(),
            ctx,
        })
    }

    /// 按注册名取一条（`None` = 没这个工具）。
    pub fn get(&self, name: &str) -> Option<&OpDef> {
        self.resolve("tool", name).map(|r| r.definition.as_ref())
    }

    /// 查找工具并补齐参数。开始事件和工具看到同一份参数，私有键只交给工具。
    pub async fn dispatch(&self, name: &str, args: &Value, ctx: Ctx) -> OpResult {
        let op = self.resolve("tool", name).ok_or_else(|| {
            OpError(format!(
                "未知工具: {name}（可用: {}）",
                self.names().join(", ")
            ))
        })?;
        self.invoke(op, args, ctx).await
    }
    pub(crate) async fn invoke(&self, reg: &Registration, args: &Value, mut ctx: Ctx) -> OpResult {
        let name = reg.name();
        let tool = &reg.definition;
        let Handler::Context(call) = &tool.handler else {
            return err("需要宿主执行");
        };
        if ctx.stack.len() >= crate::tools::MAX_TOOL_DEPTH as usize
            || ctx.stack.iter().any(|item| item == name)
        {
            return err(format!("递归操作: {name}"));
        }
        ctx.stack.push(name.into());
        ctx.state.owner.clone_from(&reg.owner);
        ctx.driver = None;
        if ctx.tools.is_none() {
            ctx.tools = Some(Arc::new(self.clone()));
        }
        let bus = ctx.ui.bus.clone();
        let origin = ctx.call.origin;
        // SDK 和扩展只发布事实。模型与恢复路径由 Turn 处理可改写的请求和结果。
        let direct = matches!(origin, "sdk" | "extension") && reg.exports.contains_key("tool");
        let public = direct || matches!(origin, "model" | "recovery");
        let parent = (direct && !ctx.call.id.is_empty()).then(|| ctx.call.id.clone());
        if direct && let Some(bus) = bus.get() {
            ctx.call.id = bus.id("c");
        }
        let id = ctx.call.id.clone();
        let emit = |topic, mut data: Value| {
            bus.emit(topic, || {
                data["name"] = json!(name);
                data["origin"] = json!(origin);
                data["call_id"] = json!(id);
                if direct {
                    data["parent_call_id"] = json!(parent);
                }
                data
            });
        };
        let interested = |topic| bus.get().is_some_and(|b| b.interested(topic));
        if direct && interested(Topic::ToolRequested) {
            emit(Topic::ToolRequested, json!({"arguments":args.to_string()}));
        }
        let result = {
            let mut args = args.clone();
            if let Some(defaults) = self.defaults.get(name) {
                inject_arg_defaults(name, defaults, &tool.parameters, &mut args);
            }
            if public && interested(Topic::ToolStarted) {
                let mut public = args.clone();
                if let Some(obj) = public.as_object_mut() {
                    obj.retain(|k, _| !k.starts_with('_'));
                }
                emit(Topic::ToolStarted, json!({"arguments":public}));
            }
            ctx.call.name = name.to_owned();
            catch_tool_panic(name, call, args, ctx).await
        };
        if direct && interested(Topic::ToolCompleted) {
            emit(
                Topic::ToolCompleted,
                match &result {
                    Ok(out) => json!({"text":out.body(),"status":out.status.label()}),
                    Err(e) => json!({"text":e.to_string(),"status":"failed"}),
                },
            );
        }
        result
    }
}

/// 把一次工具调用**兜成 `Err`**：panic 不再沿 future 往上冒，而是变成一条普通的工具错误
/// （调用方 `session` 那边和 `Err(e)` 走同一条路 → 文本化回给模型）。
///
/// 注册表分发和扩展持有的工具句柄共用同一层保护。
/// 内置工具（read/edit/writ/bash）、bin 工具、wasm host 回调的 panic 都从这一处过。
///
/// `AssertUnwindSafe` 是必须的：`CallFn` 的捕获状态（`Arc` 共享的东西）本来就不是 `UnwindSafe`，
/// 而这里是「崩了就丢掉这次调用的结果」，没有可观察的坏状态需要保护。
///
/// ⚠ 已知限制：`.cargo/config.toml` 的 `[unstable] build-std = ["std", "panic_abort"]` 只对
/// **非宿主** target（ohos）生效，那里 panic 直接 abort → `catch_unwind` 兜不住；宿主构建是
/// 正常 unwinding，行为如上。
async fn catch_tool_panic(name: &str, call: &CallFn, args: Value, ctx: Ctx) -> OpResult {
    // 闭包构造 Future 时也可能 panic。
    let fut = std::panic::AssertUnwindSafe(async move { call(args, ctx).await });
    match fut.catch_unwind().await {
        Ok(result) => result,
        Err(payload) => err(format!(
            "[工具 panic] {name}: {}",
            panic_payload_text(payload.as_ref())
        )),
    }
}

/// panic payload → 一句人话。`panic!("字面量")` 给的是 `&'static str`，`panic!("{x}")` /
/// `unwrap()` / `assert!` 给的是 `String`；别的类型（自定义 `panic_any`）没法通用地打印。
fn panic_payload_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "未知 panic（不是 str/String 载荷）".to_string()
    }
}

/// 注入**参数默认值**：`[tools.<name>]` 里的键 → 模型的 `args`（已经有了的不动）。
///
/// 两档（它们是同一个机制，差别只在要不要进 schema）：
///   - `_` 开头 = **私有参数**：不进 `parameters`（模型看不见），但永远注入 —— 工具用一个
///     `#[schemars(skip)] pub _xxx` 字段接住就完事（`_max_lines` / `_allow_cmds` 都走这条）；
///   - 其余键：**只有 schema 里真有这个参数时才注入** —— 配置里写错键名不该悄悄变成模型参数。
///     动态工具看不到的键仍会随整张表进调用载荷的 `config`（那是另一条路，见 `config`）。
fn inject_arg_defaults(name: &str, defaults: &toml::Table, schema: &Value, args: &mut Value) {
    let Some(map) = args.as_object_mut() else {
        return;
    };
    let props = schema.get("properties").and_then(Value::as_object);
    for (key, value) in defaults {
        let wanted = key.starts_with('_') || props.is_some_and(|p| p.contains_key(key));
        // The host's shell allowlist is a policy, never a caller-overridable default.
        if wanted && (key == "_allow_cmds" || !map.contains_key(key)) {
            map.insert(key.clone(), toml_to_json(value));
        }
    }
    // 旧键告警：`_timeout` / `_timeout_seconds` 现在是**公开参数** `timeout_seconds`（`_` 开头
    // 的私有参数）。不静默吞掉：写错了会安静地退回 120s，很难看出来。
    if props.is_some_and(|p| p.contains_key("timeout_seconds"))
        && !defaults.contains_key("timeout_seconds")
        && !map.contains_key("timeout_seconds")
        && ["_timeout", "_timeout_seconds"]
            .iter()
            .any(|k| defaults.contains_key(*k))
    {
        static WARNED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if WARNED.set(()).is_ok() {
            crate::notice::warn(format!(
                "{name}: `[tools.{name}] _timeout` / `_timeout_seconds` 不再生效 ——\
                 超时现在是公开参数，写 `timeout_seconds = N`"
            ));
        }
    }
}

/// 工具调用的一行摘要：从参数 JSON 里抠出最有信息量的那个字段（`read`/`writ`/`edit` 取
/// `path`、`bash` 取 `command`、`exec` 取 `code`）。
///
/// 只有这三个键可达 —— 内置工具的字符串参数就 `path` / `command` / `code` / `content` /
/// `edits`（`content` 是正文、`edits` 是数组，都不适合当摘要），没有哪些工具用 `file_path` /
/// `pattern` / `query` 这类键。以后加新工具再往这里补它的键。
///
/// 两个消费者：TUI 的工具行（`tui::pane`）与 chat 进度行（`Chat` 的状态区）。
/// 住 core 是因为 `tui` 模块带 feature gate，进度行不能依赖它。
pub fn tool_summary(arguments: &str) -> String {
    const KEYS: [&str; 3] = ["path", "command", "code"];
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) {
        for key in KEYS {
            if let Some(v) = value.get(key).and_then(|v| v.as_str()) {
                return one_line(v, 240);
            }
        }
    }
    one_line(arguments, 240)
}

/// 多行/带控制字符的文字 → 一行（超长截断加 `…`）。
fn one_line(text: &str, max: usize) -> String {
    let flattened: String = text
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    if flattened.chars().count() > max {
        format!("{}…", flattened.chars().take(max).collect::<String>())
    } else {
        flattened
    }
}

/// 按名字装一个**内置**工具（`tools_from_spec` 的三条路径共用）。
pub(crate) fn with_builtin(reg: Registry, name: &str) -> Registry {
    match name {
        "read" => reg.tool::<Read>("read"),
        "edit" => reg.tool::<Edit>("edit"),
        "writ" => {
            let mut reg = reg;
            reg.register(writ).expect("builtin writ");
            reg
        }
        "exec" => crate::tools::exec::register(reg, "exec"),
        _ => reg.tool::<Bash>("bash"),
    }
}

/// 按名字装一个**可选**工具（`tools_from_spec` 的两条路径共用：`core` 的全量路径与正常重建路径）。
///
/// 名字对不上就**不装**（不再像以前那样兜底成 `board`：拼错一个名字的代价不该是多给一个工具，
/// `spec` 那边已经把已删的名字挑出来单独提醒了）。
pub(crate) fn with_extra_tool(reg: Registry, name: &str) -> Registry {
    match name {
        "task" => reg.tool::<crate::tools::task::Task>("task"),
        _ => reg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::core::{Output, Status};

    use schemars::JsonSchema;
    use serde::Deserialize;

    fn builtin() -> Registry {
        Registry::builtins(HashMap::new())
    }

    /// 默认内置工具的注册名与顺序（`writ` / `bash` 是用户点名改的名，别再改回去）。
    ///
    /// `exec` **不在默认集里**（默认只装四件）：要它得在 `--tools` 名单里点名。
    #[test]
    fn builtin_tool_names() {
        assert_eq!(builtin().names(), vec!["read", "edit", "writ", "bash"]);
    }

    /// `read` 的独有能力（图片走多模态）只写在它自己的 description 里
    /// （`prompts/system.md` 只给工具轮廓，细节以 description 为准 → 这里丢了模型就不知道能读图）。
    #[test]
    fn read_description_mentions_images() {
        let specs = builtin().specs();
        let read = specs
            .iter()
            .find(|s| s["function"]["name"] == "read")
            .expect("read 未注册");
        let desc = read["function"]["description"].as_str().unwrap_or_default();
        assert!(desc.contains("多模态图像"), "{desc}");
        assert!(desc.contains("next"), "{desc}");
        // 文档那条也得说清楚（模型得知道 `read` 一个 pdf 是能拿到内容的）
        assert!(desc.contains("PDF"), "{desc}");
        assert!(desc.contains("Markdown"), "{desc}");
    }

    // 自测工具（非内置）：验证 `.tool` 这条公开路径。
    /// 自测工具
    #[derive(Deserialize, JsonSchema)]
    struct Demo {
        /// 要回显的文本
        text: String,
        /// 可选计数
        count: Option<i64>,
        /// 私有参数，不进 schema
        #[schemars(skip)]
        hidden: Option<i64>,
    }

    impl Operation for Demo {
        async fn call(self, _ctx: Ctx) -> OpResult {
            Ok(Output::text(format!(
                "{}:{}:{}",
                self.text,
                self.count.unwrap_or(0),
                self.hidden.is_some()
            )))
        }
    }

    #[tokio::test]
    async fn with_tool_registers_and_dispatches() {
        let reg = Registry::empty(HashMap::new()).tool::<Demo>("demo");
        assert_eq!(reg.names(), vec!["demo"]);

        let spec = reg.specs().remove(0);
        assert_eq!(spec["function"]["name"], "demo");
        // 结构体 doc 注释 → function.description
        assert_eq!(spec["function"]["description"], "自测工具");
        // 非 Option 即必填
        assert_eq!(spec["function"]["parameters"]["required"], json!(["text"]));
        assert_eq!(
            spec["function"]["parameters"]["properties"]["count"]["type"],
            "integer"
        );
        // 私有参数不进 schema
        assert!(
            spec["function"]["parameters"]["properties"]
                .get("hidden")
                .is_none()
        );

        // 分发：JSON → 结构体 → call
        let out = reg
            .dispatch(
                "demo",
                &json!({"text": "hi", "count": 2, "hidden": 1}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(out.to_text(), "hi:2:true");

        // 未知工具：带上可用列表（对模型有用）
        let e = reg
            .dispatch("nope", &json!({}), Ctx::default())
            .await
            .unwrap_err();
        assert!(e.0.contains("未知工具"), "{}", e.0);
        assert!(e.0.contains("可用: demo"), "{}", e.0);
    }

    /// 重名注册是编程错误 → 直接 panic。
    #[test]
    #[should_panic(expected = "工具已存在")]
    fn with_tool_rejects_duplicate_name() {
        let _ = Registry::empty(HashMap::new())
            .tool::<Demo>("demo")
            .tool::<Demo>("demo");
    }

    /// 注入 = **给参数一个默认值**：`[tools.bash] timeout_seconds = 1` 就是给 bash 的公开参数
    /// 一个默认值（端到端：真跑一个 2s 的命令，1s 就被杀）。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // cwd 串行锁必须覆盖 bash 的 await（见 `cwd_guard`）
    async fn bash_timeout_seconds_can_come_from_config() {
        let _cwd = crate::config::cwd_guard(); // 子 shell 继承进程 cwd，见 `cwd_guard`
        let mut defaults: HashMap<String, toml::Table> = HashMap::new();
        let mut table = toml::Table::new();
        table.insert("timeout_seconds".into(), toml::Value::Integer(1));
        defaults.insert("bash".into(), table);

        let out = Registry::builtins(defaults)
            .dispatch("bash", &json!({"command": "sleep 2"}), Ctx::default())
            .await
            .unwrap();
        assert!(
            matches!(out.status, Status::Timeout { secs: 1 }),
            "配置注入的 1s 该生效：{:?} {out}",
            out.status
        );
    }

    /// `[tools] defaults.bash._shells`（候选 shell）：走私有参数注入进 `bash`（`_` 开头→
    /// 一律注入、不进 schema）；配置成只用一个**认得的、但装不上的** shell 时，启动报错里
    /// 能看出用的是它，而不是平台默认候选（证明真注入进去了）。
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // cwd 串行锁必须覆盖 bash 的 await（见 `cwd_guard`）
    async fn bash_shells_can_come_from_config() {
        let _cwd = crate::config::cwd_guard();
        let mut defaults: HashMap<String, toml::Table> = HashMap::new();
        let mut table = toml::Table::new();
        table.insert(
            "_shells".into(),
            toml::Value::Array(vec![toml::Value::String("cmd".into())]),
        );
        defaults.insert("bash".into(), table);
        let reg = Registry::builtins(defaults);

        // 模型看到的 schema 里没有 `_shells`
        let spec = reg
            .specs()
            .into_iter()
            .find(|s| s["function"]["name"] == "bash")
            .expect("有 bash");
        assert!(
            spec["function"]["parameters"]["properties"]
                .get("_shells")
                .is_none(),
            "私有参数不进 schema"
        );

        // `cmd` 在 unix 上起不来 → 报错带上它的名字（配置生效了，没回退到平台默认的 bash）
        let e = reg
            .dispatch("bash", &json!({"command": "echo hi"}), Ctx::default())
            .await
            .unwrap_err();
        assert!(e.0.contains("cmd"), "配置的 `_shells` 该生效：{e}");
    }

    /// 注入 = **给参数一个默认值**：`_` 开头的私有参数永远注入（不进 schema），其余只在 schema
    /// 真声明了这个参数时注入；模型显式给的永远优先。
    #[test]
    fn inject_defaults_treats_schema_params_and_private_keys_alike() {
        let mut defaults: HashMap<String, toml::Table> = HashMap::new();
        let mut table = toml::Table::new();
        table.insert("_max_lines".into(), toml::Value::Integer(7)); // 私有参数：不在 schema 里
        table.insert("limit".into(), toml::Value::Integer(99)); // 公开参数：schema 里有
        table.insert("nope".into(), toml::Value::Integer(1)); // 谁都不认识 → 不注入
        defaults.insert("read".into(), table);
        let reg = Registry::builtins(defaults);
        let schema = &reg.get("read").unwrap().parameters;
        let defaults = &reg.defaults["read"];

        let mut args = json!({"path": "x"});
        inject_arg_defaults("read", defaults, schema, &mut args);
        assert_eq!(args["_max_lines"], 7, "私有参数照样注入");
        assert_eq!(args["limit"], 99, "schema 里的参数也能给默认值");
        assert!(args.get("nope").is_none(), "schema 里没有的键不注入");

        // 模型显式给的优先（两种参数都一样）
        let mut args = json!({"path": "x", "limit": 3, "_max_lines": 5});
        inject_arg_defaults("read", defaults, schema, &mut args);
        assert_eq!(args["limit"], 3);
        assert_eq!(args["_max_lines"], 5);

        let mut policy = toml::Table::new();
        policy.insert("_allow_cmds".into(), toml::Value::Array(vec!["ls".into()]));
        let mut args = json!({"_allow_cmds":[]});
        inject_arg_defaults(
            "bash",
            &policy,
            &reg.get("bash").unwrap().parameters,
            &mut args,
        );
        assert_eq!(args["_allow_cmds"], json!(["ls"]));

        // 没有配置项的工具：什么都不注入
        let mut args = json!({"path": "x"});
        inject_arg_defaults(
            "bash",
            &reg.config("bash"),
            &reg.get("bash").unwrap().parameters,
            &mut args,
        );
        assert_eq!(args, json!({"path": "x"}));
    }

    /// 一个 `call` 里直接 panic 的工具（模拟内置 / bin / wasm 工具的实现 bug）。
    fn panicking(name: &str) -> Registry {
        Registry::empty(HashMap::new()).dynamic(
            name,
            "自测：一调就 panic",
            json!({"type": "object"}),
            Arc::new(|_args, _ctx| Box::pin(async { panic!("boom") })),
        )
    }

    /// 工具 panic → `Err`（不是把回合炸掉）：文本里带工具名（日志里能看出是谁炸的）与 payload，
    /// 而测试自己不崩就说明 future 上的 panic 真被兜住了。
    #[tokio::test]
    async fn both_call_paths_catch_panics_before_polling() {
        let reg = panicking("later").dynamic(
            "early",
            "",
            json!({}),
            Arc::new(|_, _| panic!("before poll")),
        );
        let ctx = Ctx::default();
        let e = reg
            .dispatch("early", &json!({}), ctx.clone())
            .await
            .unwrap_err();
        assert!(e.0.contains("before poll"));
        let reg = Arc::new(reg);
        for name in ["early", "later"] {
            let handle = reg.handle(name, ctx.clone()).unwrap();
            assert!(handle.call(json!({})).await.unwrap_err().0.contains(name));
        }
    }

    #[tokio::test]
    async fn nested_tool_sees_its_own_name() {
        let reg = Registry::empty(HashMap::new()).dynamic(
            "inner",
            "",
            json!({}),
            Arc::new(|_, ctx| {
                Box::pin(async move { Ok(crate::tools::Output::text(ctx.call.name)) })
            }),
        );
        let mut ctx = Ctx::default();
        ctx.call.name = "outer".into();
        assert_eq!(
            reg.dispatch("inner", &json!({}), ctx).await.unwrap().body(),
            "inner"
        );
    }

    #[tokio::test]
    async fn dispatch_turns_tool_panic_into_error() {
        let e = panicking("exploder")
            .dispatch("exploder", &json!({}), Ctx::default())
            .await
            .unwrap_err();
        assert_eq!(e.0, "[工具 panic] exploder: boom");
    }

    /// 崩溃**不污染注册表**：同一个 `Registry` 上的别的工具照常能调，再调那个坏的也还是 `Err`。
    #[tokio::test]
    async fn registry_survives_a_tool_panic() {
        let reg = panicking("exploder").tool::<Demo>("demo");

        assert!(
            reg.dispatch("exploder", &json!({}), Ctx::default())
                .await
                .is_err()
        );
        let out = reg
            .dispatch("demo", &json!({"text": "hi"}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(out.to_text(), "hi:0:false");
        // 坏的那个仍在表里，也只是继续返回 `Err`
        assert!(
            reg.dispatch("exploder", &json!({}), Ctx::default())
                .await
                .is_err()
        );
    }
}
