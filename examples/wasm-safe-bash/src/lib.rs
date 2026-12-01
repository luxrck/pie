//! `safe_bash`：**跑 shell 命令，但遇到 `rm` 先问用户**。
//!
//! 这个例子同时演示 wasm 工具的**三样**能力（都是 v1 已有的 host import）：
//!
//! ```text
//! host::confirm(...)          ← 问用户（模态对话框；阻塞等回答，见 docs/wasm-extension.md §6.5）
//! host::call_tool("bash", ..) ← 调内置工具（等价 pi 的 executeTool；嵌套深度上限 4）
//! host::log(...)              ← 诊断（TUI 期间不能写 stdout/stderr）
//! ```
//!
//! 三条设计取舍：
//!
//! 1. **问不成就不执行**：没有 UI（`-p` / RPC 还没实现）、用户按 `Esc`、会话被取消 —— 一律**不跑**。
//!    安全工具宁可拒绝，也不该「问不到就默认执行」。
//! 2. **危险判据是「命令行里有 `rm` 这个词」**，不是真正的 shell 解析：按空白 / `; & | ( ) $` 切开，
//!    取每个 token 的文件名部分，等于 `rm` 就算命中（`sudo rm` / `$(rm -rf x)` / `/bin/rm` 都能抓）。
//!    保守（`git rm` 也会问），但**只看字面** —— `alias x=rm; x -rf /` 这种抓不到，这是示例不是审计工具。
//! 3. **转发 bash 的输出时把它自己的 `header!` 摘掉、只留正文**：那段头区是 bash 与宿主之间的话，
//!    留在正文里模型会看到一坨嵌套协议。`saved`（全文落盘路径）单独提出来附在正文末尾 —— 那个
//!    信息有用，不能丢。
//!
//! 名字 / 描述 / 参数 schema / 超时全在 `manifest()` 里（它自己报给宿主，等价 bin 工具的 `--schema`）——
//! **没有旁边的 json 文件**：拷漏一个文件不会默默退化。
//!
//! 编：
//!
//! ```sh
//! rustup target add wasm32-wasip2
//! cargo build --release --target wasm32-wasip2     # → target/wasm32-wasip2/release/wasm_safe_bash.wasm
//! cp target/wasm32-wasip2/release/wasm_safe_bash.wasm  ~/.pie/extensions/
//! ```

mod bindings {
    // WIT 是仓库根的那份（`wit/tool-v1.wit`）：**唯一事实来源**，别复制一份进来。
    wit_bindgen::generate!({ path: "../../wit", world: "tool" });
}

use bindings::pie::ext::host;
use serde::{Deserialize, Serialize};
use serde_json::Value;

struct Component;

/// 宿主送进来的载荷（`src/wasm.rs` 的 `run` 入参）。
#[derive(Deserialize)]
struct Input {
    #[serde(default)]
    args: Args,
}

#[derive(Default, Deserialize)]
struct Args {
    #[serde(default)]
    command: String,
    /// 转发给 `bash` 的超时（秒）
    #[serde(default)]
    timeout: Option<i64>,
}

/// 回执：正文 + 可选状态。`state` 这次不用（工具无状态），但留着说明形状。
#[derive(Serialize)]
struct Output {
    body: String,
}

impl Component {
    /// 命令行里有没有 `rm` 这个词。
    ///
    /// 按空白与 shell 分隔符切开，剥掉引号，取 token 的**文件名部分**（`/bin/rm` → `rm`）。
    /// 故意保守（`git rm`、`confirm` 里的 `rm` 不算 —— 后者因为要整 token 相等，不会被误判）。
    fn looks_dangerous(command: &str) -> bool {
        command
            .split(|c: char| {
                c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '`' | '$' | '>' | '<')
            })
            .map(|token| token.trim_matches(|c| c == '"' || c == '\'' || c == '\\'))
            .any(|token| token.rsplit('/').next().is_some_and(|name| name == "rm"))
    }

    /// `bash` 的输出文本 → `(正文, 落盘路径)`。
    ///
    /// bash 回的是 `header! { … }\n\n正文`；那段头区是它跟宿主说的话（`status` / `saved` / …），
    /// 直接拼进我的正文就成了**嵌套协议**，模型会当成正文读。所以：切掉头区块，只把 `saved`
    /// （全文落盘的路径）提出来附在末尾 —— 那个指针有用。
    fn split_bash_output(text: &str) -> (String, Option<String>) {
        let Some(rest) = text.strip_prefix("header!") else {
            return (text.to_string(), None);
        };
        let Some(close) = matching_brace(rest) else {
            return (text.to_string(), None);
        };
        let saved = field(&rest[..close], "saved");
        // 块后：`\n`（无正文）或 `\n\n` + 正文 —— 与 `src/header.rs` 的口径一致。
        let after = &rest[close + 1..];
        let after = after.strip_prefix("\r\n").or_else(|| after.strip_prefix('\n'));
        let body = after
            .map(|a| a.strip_prefix("\r\n").or_else(|| a.strip_prefix('\n')).unwrap_or(a))
            .unwrap_or("");
        (body.to_string(), saved)
    }
}

impl bindings::Guest for Component {
    /// 组件自报的 manifest（`export manifest: func() -> string`）。
    ///
    /// 它就是原来那个 `safe_bash.json` 的内容 —— 但住进了**代码里**：名字、描述、参数 schema、
    /// 超时跟真正跑这份东西的实现同生共死，不会因为改名 / 拷漏一个文件而**静默降级**。
    fn manifest() -> String {
        serde_json::json!({
            "contract": 1,
            "tools": [{
                "name": "safe_bash",
                "description": "跑 shell 命令；命令里出现 `rm` 时**先问用户**要不要执行（用户拒绝或问不到就不跑）。\
                                其它命令与 `bash` 等价。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "要执行的 shell 命令" },
                        "timeout": { "type": "integer", "description": "超时秒数（可选；不给就用 bash 的默认）" }
                    },
                    "required": ["command"],
                    "additionalProperties": false
                },
                "timeout_seconds": 300
            }]
        })
        .to_string()
    }

    fn run(input: String) -> String {
        let input: Input = match serde_json::from_str(&input) {
            Ok(input) => input,
            Err(e) => {
                return reply(format!("[safe_bash] 载荷不是合法 JSON: {e}"));
            }
        };
        let command = input.args.command.trim().to_string();
        if command.is_empty() {
            return reply("[safe_bash] 需要 command".to_string());
        }

        // ① 危险命令先问用户。**问不到就不跑**（没有 UI / Esc / 会话取消）。
        if Component::looks_dangerous(&command) {
            let ok = host::confirm(
                "要执行这条 `rm` 命令吗？",
                Some(&truncate(&command, 300)),
            );
            match ok {
                Ok(true) => {}
                Ok(false) => {
                    return reply(format!("用户拒绝执行，命令没有运行：\n{command}"));
                }
                Err(reason) => {
                    return reply(format!(
                        "没能确认（{reason}），命令**没有执行**。\
                         没有 UI 的环境（`-p`）里这个工具不会替你决定 —— 要跑危险命令请用 `bash`。"
                    ));
                }
            }
        }

        // ② 转给内置 `bash`（嵌套调用：新实例，不存在重入问题）。
        let mut args = serde_json::json!({ "command": command });
        if let Some(timeout) = input.args.timeout {
            args["timeout"] = Value::from(timeout);
        }
        let text = match host::call_tool("bash", &args.to_string()) {
            Ok(text) => text,
            // 失败也回正文（`call-tool` 的 `Err` 才是「没调成」，工具自己的失败在文本里）
            Err(e) => return reply(format!("[safe_bash] 调 `bash` 失败: {e}")),
        };

        let (body, saved) = Component::split_bash_output(&text);
        let body = match saved {
            // 全文落过盘：把指针交回去（模型可以 `read` 它）
            Some(path) => format!("{body}\n\n（完整输出见 {path}）"),
            None => body,
        };
        reply(body)
    }
}

fn reply(body: String) -> String {
    serde_json::to_string(&Output { body }).unwrap_or_else(|e| {
        format!(
            r#"{{"body":"[safe_bash] 回执序列化失败: {}"}}"#,
            e.to_string().replace('"', "'")
        )
    })
}

/// `rest` 从 `header!` 之后开始：找到与开头配对的 `}`（跳过字符串里的花括号与转义）。
fn matching_brace(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let open = text.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, byte) in bytes.iter().enumerate().skip(open) {
        if in_string {
            match byte {
                b'\\' if !escaped => escaped = true,
                b'"' if !escaped => in_string = false,
                _ => escaped = false,
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// 从头区文本里取一个字符串字段（`"saved": "…"`）—— 只够这份用例用，不是通用 JSON 解析。
fn field(header: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = header.find(&needle)? + needle.len();
    let rest = header[start..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push_str(" …（已截断）");
    out
}

bindings::export!(Component with_types_in bindings);
