//! TUI 与 Server 共用的命令定义和参数规则。
use crate::config;
use std::path::Path;

/// 命令补全候选：(命令, 说明)。
///
/// 表内只放命令名，参数补全根据当前模型、会话和命令类型生成。
///
/// ⚠ 说明是**纯文本**：面板不解析 markdown，写 `**` / 反引号会原样显示成噪声。
/// 也别写太长 —— 超宽的会按显示宽度折行（续行缩进对齐），但折多了面板一样挤。
pub const COMMANDS: &[(&str, &str)] = &[
    ("/help", "显示帮助"),
    ("/status", "查看 token 用量"),
    ("/thinking", "查看思考深度；/thinking <level> 切换"),
    ("/model", "查看模型；/model <id> 切换"),
    ("/balance", "查一次账号余额"),
    ("/compact", "调用模型生成上下文摘要"),
    ("/clear", "归档较早的对话并向模型查询用量"),
    ("/cd", "切换工作目录（只换 cwd：数据目录、提示词都不变）"),
    (
        "/tab",
        "切正文视图：无参列出，/tab <id> 看它的轨迹；Esc 退出",
    ),
    (
        "/task",
        "起一个 subagent：/task [agent=… tools=… name=… mode=…] <描述>；无参 = 列出",
    ),
    ("/info", "看 agent 详情：无参 = 当前 tab，含它的子 agent"),
    (
        "/cancel",
        "打断当前回合（无参 = 当前 tab；支持 glob）；进程不退，可继续 /send",
    ),
    ("/send", "给 agent 递一句话（/send <id> <text>）"),
    ("/save", "保存会话"),
    ("/exit", "退出 pie；/exit <id> 结束那些 agent（支持 glob）"),
];

/// 已移除的旧命令 → 现在该用什么。
///
/// 「`/` 开头但不是已知命令」的输入本来是按普通消息发出去的（为了保护粘进来的绝对路径），
/// 但把 `/quit` 当成情给模型就很困惑了 —— 这几个名字拦一下，告诉用户改用什么。
pub const REMOVED: &[(&str, &str)] = &[
    (
        "reset",
        "/reset 已移除：历史是纯追加的（不再截断）；要开新窗口用 /clear",
    ),
    ("stop", "/stop 已移除：按 Esc 停止本回合"),
    (
        "paste",
        "/paste 已移除：按 Ctrl+G 把剪贴板图片路径插进输入框",
    ),
    ("quit", "/quit 已移除：用 /exit，或 Ctrl+C"),
];

/// 这条命令在**回合进行中**能不能用。
///
/// 判据只有一个：它要不要拿会话锁。`/task`（读账本）、`/help`、`/tab`、`/info`、`/exit`、
/// `/cancel`、`/send` 都不拿 —— 回合跑着时照样能用，而"看 task 跑到哪了"恰恰那时最需要。
pub fn allowed_while_busy(text: &str) -> bool {
    let name = text.split_whitespace().next().unwrap_or("");
    COMMANDS.iter().any(|(cmd, _)| *cmd == name)
        && !BUSY_BLOCKED
            .iter()
            .any(|b| b.split_whitespace().next() == Some(name))
}

/// **回合进行中**（会话锁被那一轮占着）用不了的命令。
///
/// 它们都要拿会话锁（`with_session*` / `session.lock().await`）—— 那时候只会回一句
/// 「此刻不可用」，面板干脆不列，省得用户选了又被拒。
///
/// `/balance` 也在里面：它要 `session.lock().await` 取 `llm`（`spawn_fetch_balance`），
/// 回合期间会一直等到回合结束才发出去 —— 与其"点了没反应"，不如当忙时不可用。
const BUSY_BLOCKED: &[&str] = &[
    "/status",
    "/thinking",
    "/model",
    "/compact",
    "/clear",
    "/cd",
    "/save",
    "/balance",
];

/// `/task` 裸文本里的前置旋钮：`agent=case-fixer tools=core 修 xxx` → (`{agent, tools}`, `修 xxx`)。
///
/// 只吃**开头连续**的 `key=value`，且 key 在白名单里；遇到第一个不认识的 token 就停，
/// 剩下的整段都是任务描述（正文里出现 `=` 不会被吃掉）。
///
/// 第三个返回值：**看起来像旋钮但没接受**的第一个 token（`per=8`）—— 它留在正文里，
/// 但调用方要吭一声（悄悄塞进 prompt 是最难查的一类）。
pub fn split_knobs(
    arg: &str,
) -> (
    std::collections::HashMap<String, String>,
    &str,
    Option<String>,
) {
    const KNOBS: [&str; 4] = ["agent", "tools", "name", "mode"];
    let mut map = std::collections::HashMap::new();
    let mut rejected: Option<String> = None;
    let mut rest = arg.trim_start();
    loop {
        let token_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..token_end];
        let Some((key, value)) = token.split_once('=') else {
            break;
        };
        if !KNOBS.contains(&key) {
            // 打错的旋钮（`per=8`）：不当旋钮，但记下来让调用方提示
            rejected.get_or_insert_with(|| token.to_string());
            break;
        }
        if value.is_empty() {
            break;
        }
        map.insert(key.to_string(), value.to_string());
        rest = rest[token_end..].trim_start();
    }
    (map, rest, rejected)
}

pub fn catalog(registry: &crate::Registry) -> serde_json::Value {
    use serde_json::json;
    let commands: Vec<_> = registry.commands().iter().map(|(name, description)| {
        let (name,description)=(name.as_str(),description.as_str());
        let operation=registry.resolve("command",name).map(|r|r.name());
        let (description, completion) = match name {
            "/exit" => ("保存并关闭当前会话，/exit <id> 结束子任务", "agent"),
            "/info" | "/send" | "/cancel" | "/tab" => (description, "agent"),
            "/model" => (description, "model"),
            "/thinking" => (description, "level"),
            _ => (description, ""),
        };
        json!({"name":name,"description":description,"completion":completion,"operation":operation,"allow_busy":operation.is_none() && allowed_while_busy(name)})
    }).collect();
    let mut removed: std::collections::BTreeMap<_, _> = REMOVED.iter().copied().collect();
    removed.insert("paste", "请直接粘贴图片或点 ＋ 添加附件");
    removed.insert("quit", "请用 /exit 关闭当前会话");
    json!({"commands":commands,"removed":removed})
}

pub(crate) fn report_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        if let Some(share) = rest.strip_prefix(r"UNC\") {
            return format!(r"\\{share}");
        }
        if rest.as_bytes().get(1..3) == Some(b":\\") {
            return rest.to_owned();
        }
    }
    text.into_owned()
}

/// CLI、TUI、Server 和 Python 共用的会话状态文本。
pub fn status(pie: &crate::Pie) -> String {
    let limit = pie.config.context_budget();
    // 显示**生效值**（被服务端上限夹过的那个）：与 `context_budget()` 同一口径
    let reserved = match pie.config.reserved_tokens() {
        Some(n) => config::thousands(n as i64),
        None => "服务端默认".to_string(),
    };
    // 各角色**条数**（不是 token：不做估算，token 只有服务端上报那一个来源）
    let mut roles: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for m in pie.session.context().messages() {
        *roles.entry(m.role.clone()).or_default() += 1;
    }
    let roles_txt = roles
        .iter()
        .map(|(k, v)| format!("{k} {v}"))
        .collect::<Vec<_>>()
        .join(" | ");

    let mut parts: Vec<String> = Vec::new();
    let journal = pie.session.path.join(crate::entry::FILE);
    if journal.is_file() {
        parts.push(format!("会话文件：{}", report_path(&journal)));
    }
    // 工具 / 提示词真正用的目录（`config.cwd` > 进程 cwd）：状态栏只显示 basename，
    // 要全路径就看这里。
    parts.push(format!(
        "工作目录：{}",
        report_path(&pie.config.effective_cwd())
    ));
    match pie.session.usage.prompt_tokens {
        Some(reported) => {
            let pct = if limit > 0 {
                reported as f64 * 100.0 / limit as f64
            } else {
                0.0
            };
            parts.push(format!(
                "当前上下文占用（API 上报）：{} / {} tokens ({pct:.1}%)",
                config::thousands(reported),
                config::thousands(limit as i64)
            ));
        }
        None => parts.push("当前上下文占用：尚无 API 上报".to_string()),
    }
    parts.push(format!(
        "软阈值 {} ({:.0}%)",
        config::thousands(pie.config.soft_limit() as i64),
        pie.config.soft_ratio() * 100.0
    ));
    parts.push(format!(
        "输入预算 {} = 上下文窗口 {} − 输出预留 {reserved}",
        config::thousands(limit as i64),
        config::thousands(pie.config.context_window() as i64)
    ));
    parts.push(format!("各角色条数：{roles_txt}"));

    let records = pie.session.compactions();
    let windows = pie.session.windows().count();
    let folded = records.iter().map(|c| c.folded as i64).sum::<i64>();
    let bytes = records
        .iter()
        .filter_map(|c| std::fs::metadata(&c.path).ok())
        .map(|meta| meta.len() as i64)
        .sum::<i64>();
    parts.push(format!(
        "上下文压缩：语义摘要 {} 次，归档 {windows} 次，折叠原文 {} 条，落盘原文 {} 字节",
        records.len() - windows,
        config::thousands(folded),
        config::thousands(bytes)
    ));
    parts.push(format!(
        "API 用量：\n{}",
        serde_json::to_string_pretty(&pie.session.usage.snapshot()).unwrap_or_default()
    ));
    parts.join("\n")
}

impl crate::Registry {
    /// Resolve only declared command exports. The public RPC never takes a raw Op.
    pub fn command(&self, line: &str) -> Result<Option<crate::Op>, String> {
        let line = line.trim();
        let Some((alias, op)) = self
            .operations()
            .filter_map(|op| {
                let alias = op.alias("command")?;
                let rest = line.strip_prefix(&alias)?;
                (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some((alias, op))
            })
            .max_by_key(|(a, _)| a.len())
        else {
            return Ok(None);
        };
        let rest = line[alias.len()..].trim();
        let schema = &op.definition.parameters;
        let props = &schema["properties"];
        let required = schema["required"].as_array().map_or(&[][..], Vec::as_slice);
        let mut args = serde_json::Map::new();
        if rest.starts_with('{') {
            args = serde_json::from_str(rest).map_err(|e| format!("参数需要 JSON 对象: {e}"))?;
        } else {
            let positional = match required {
                [key] if props[key.as_str().unwrap_or("")]["type"] == "string" => key.as_str(),
                _ => None,
            };
            let mut words = shlex::split(rest).ok_or("引号不匹配")?.into_iter();
            while let Some(word) = words.next() {
                let (key, value) = if let Some(key) = word.strip_prefix("--") {
                    (
                        key,
                        words.next().ok_or_else(|| format!("缺少 --{key} 的值"))?,
                    )
                } else {
                    (
                        positional.ok_or("请使用 --参数名 值 或 JSON 对象")?,
                        word.clone(),
                    )
                };
                let value = match props[key]["type"].as_str() {
                    Some("string") => value.into(),
                    _ => serde_json::from_str(&value)
                        .map_err(|_| format!("参数 {key} 需要 JSON 值"))?,
                };
                if args.insert(key.into(), value).is_some() {
                    return Err(format!("参数重复: {key}"));
                }
            }
        }
        for key in required.iter().filter_map(|v| v.as_str()) {
            if !args.contains_key(key) {
                return Err(format!("缺少 {key}"));
            }
        }
        for (key, v) in &args {
            let field = props
                .get(key)
                .filter(|_| !key.starts_with('_'))
                .ok_or_else(|| format!("未知参数: {key}"))?;
            let valid = match field["type"].as_str() {
                Some("string") => v.is_string(),
                Some("integer") => v.is_i64() || v.is_u64(),
                Some("number") => v.is_number(),
                Some("object") => v.is_object(),
                Some("array") => v.is_array(),
                Some("boolean") => v.is_boolean(),
                _ => true,
            };
            if !valid {
                return Err(format!("参数类型错误: {key}"));
            }
        }
        crate::Op::parse(op.name(), args.into()).map(Some)
    }
    pub fn commands(&self) -> Vec<(String, String)> {
        let mut commands: Vec<_> = COMMANDS
            .iter()
            .filter(|(n, _)| {
                !matches!(*n, "/clear" | "/compact") || self.resolve("command", n).is_some()
            })
            .map(|(name, desc)| (name.to_string(), desc.to_string()))
            .collect();
        commands.extend(
            self.operations()
                .filter_map(|op| Some((op.alias("command")?, op.definition.description.clone())))
                .filter(|(alias, _)| !COMMANDS.iter().any(|(name, _)| name == alias)),
        );
        commands
    }
}
