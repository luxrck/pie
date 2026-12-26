//! TUI 与 Server 共用的命令定义和参数规则。
use std::path::PathBuf;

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
    (
        "/compact",
        "工具级 + 轮次级压缩（/compact [tools|turns|auto]）",
    ),
    ("/clear", "归档当前窗口，开新窗口"),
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
    !BUSY_BLOCKED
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
pub(crate) fn split_knobs(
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

/// `/cd` 的 `~` 展开：`~` / `~/x` → 主目录下；其余原样（相对路径按当前 cwd 解析）。
pub(crate) fn expand_tilde(arg: &str) -> PathBuf {
    if arg == "~" {
        return crate::config::home_dir();
    }
    match arg.strip_prefix("~/") {
        Some(rest) => crate::config::home_dir().join(rest),
        None => PathBuf::from(arg),
    }
}

#[cfg(feature = "cli")]
pub(crate) fn catalog() -> serde_json::Value {
    use serde_json::json;
    let commands: Vec<_> = COMMANDS.iter().map(|&(name, description)| {
        let (description, completion) = match name {
            "/exit" => ("保存并关闭当前会话，/exit <id> 结束子任务", "agent"),
            "/info" | "/send" | "/cancel" | "/tab" => (description, "agent"),
            "/model" => (description, "model"),
            "/thinking" => (description, "level"),
            "/compact" => (description, "mode"),
            _ => (description, ""),
        };
        json!({"name":name,"description":description,"completion":completion,"allow_busy":allowed_while_busy(name)})
    }).collect();
    let mut removed: std::collections::BTreeMap<_, _> = REMOVED.iter().copied().collect();
    removed.insert("paste", "请直接粘贴图片或点 ＋ 添加附件");
    removed.insert("quit", "请用 /exit 关闭当前会话");
    json!({"commands":commands,"removed":removed})
}
