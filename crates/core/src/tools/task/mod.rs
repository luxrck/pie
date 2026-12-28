//! `task`：派一个 **subagent**（独立的 `pie` 子进程），再用句柄管它。
//!
//! 为什么是子进程而不是同进程 fork：隔离（崩了/死循环不影响父）、能 kill、能换 `--tools`
//! 与 `-w`，而且**不需要给 `Ctx` 塞 Pie 句柄**。代价是递话只能走文件 —— 那正是
//! `mail` / `Pie::send` 跨进程那条路（`<会话目录>/inbox.jsonl` → 对方的 `drain_inbox_file`）。
//!
//! | action | 干什么 |
//! | --- | --- |
//! | `spawn` | 起一个 `pie -s <dir> --mode json -- <prompt>` 子进程，**立刻返回 id**（不阻塞） |
//! | `list` | 手上所有 task：状态 / 耗时 / 来源 / 任务摘要（含排队数与池子上限） |
//! | `info` | 读它的轨迹尾巴：最近调了什么工具、说了什么（**被动观测**，不打扰它） |
//! | `send` | 往它的 `inbox.jsonl` 递一句话（下一个回合边界变成一条 user 消息）；`ids` 多个 = **每个都递一份** |
//! | `wait` | 等它到“下一步”：`once` = 等退出（返回答案 + 用量）；`resident` = 等下一轮回答；**不给 `ids` = 等任意一条** |
//! | `cancel` | **打断**这几条的当前回合（`killpg` SIGINT）；还在排队的 = 出队 |
//! | `exit` | **结束**这几条（`killpg` SIGKILL）；还在排队的 = 出队 |
//!
//! ## 池子（`[tools.task] _max_workers`，默认 8）
//!
//! `spawn` 满了**排队**而不是失败：对调用方（多半是模型）来说，排队的代价是时间（还能取消），
//! 失败的代价是**一个回合**去参悟“我是不是该重试” —— 资源保护不该变成 prompt 里的调度逻辑。
//! `wait`（不给 ids）+ 池子 = 一个最朴素的 worker pool：`spawn` N 条，然后一条条收。
//!
//! ⚠ 排队项**只在内存里**（没建目录、没花过 token）：父进程重启后不会自己起来。这是故意的 ——
//! 写进账本会留下一个“只有半个 runtime 记录”的目录，`scan()` 会把它当 ended，列表就开始骗人。
//! ⚠ 池子是**每个 agent 进程各自一份**（`Tasks` 住 `SessionState`）：子 agent 再 fan-out 不受父的
//! 上限约束。整棵树的账本仍是一个目录（`children/`），所以 `/task` 看得到别人的 task。
//! ⚠ `resident` 也占槽位（它是活进程），要 `cancel` 才让位。
//!
//! 两种生命周期（`mode`）：
//!
//! - `once`（默认）：跑完就退出 → `wait` 拿结果。
//! - `resident`：跑完首轮**不退出**，继续等 `inbox` 消息（`pie --resident`）。谁都能递：
//!   父 agent 的 `task send` / `mail` / 你在 TUI 里 `/task send` / 外部脚本往
//!   `<会话目录>/inbox.jsonl` 追加一行。它的**每一轮回答都落在 `session.jsonl`**，
//!   订阅方用 `/tab task:<id>`（或 tail）看；要程序化拿回复就 `send` 后 `wait`（等“下一轮回答”，
//!   默认 600s）。
//!
//! 子进程的会话目录默认在 `<当前会话目录>/children/<name>`（与 `Pie::fork(.., Name::Id(..))` 同一形状），
//! 所以那个 task 事后可以 `pie -r <目录>` 接管。
//!
//! ⚠ 子进程**不随父进程退出而死**（没有 kill_on_drop）：父被打断时让它跑完、自己落盘更安全。
//!
//! ## 这个目录的分工
//!
//! 原来是一整份 `task.rs`（3600 行）。现在按“派 / 盯 / 排版 / 收结果”分开，**路径不变**
//! （外面照旧 `crate::tools::task::…`）：
//!
//! | 文件 | 管什么 |
//! | --- | --- |
//! | `pool` | 句柄表与池子：`State` / `Handle` / `Tasks` / `enqueue` / `pump` |
//! | `spawn` | 真起一条子进程：定名字、归档旧会话、argv、`config.toml` / `agent-system.md` |
//! | `scan` | 只读磁盘：从 `children/*/` 恢复出 task、轨迹尾巴、判活（租约）、`wait` 用的基线 |
//! | `render` | 排版：列表（TUI 面板 / 工具回执）/ `info` 详情 |
//! | `ops` | 七个动作的实现：`list` / `info` / `send` / `wait` / `cancel` / `exit` |
//! | [`agents`] | 角色定义（`<作用域根>/agents/*.md`）的解析与查找 |

mod ops;
mod pool;
mod render;
mod scan;
mod spawn;

#[cfg(test)]
mod tests;

pub mod agents;

// 子模块平铺进 `task` 这一个命名空间：外面的 `crate::tools::task::Tasks`（等等）不变，
// 子模块之间也用不着写长路径。
pub(crate) use ops::*;
pub(crate) use pool::*;
pub(crate) use render::*;
pub(crate) use scan::*;
// `.idle` 标记要给 bin（`main.rs` 写、这里读）用
pub use scan::IDLE_MARKER;
pub(crate) use spawn::*;

// Shared task operations for pie-tui and pie-server.
pub use ops::{Host, Sent, cancel_many, exit_many, send_to, signal};
pub use pool::{Tasks, ledger_root};
pub use render::{Row, collect, counts, detail, snapshot_rows};
pub use spawn::{Spawn, logical_id, spawn};

use std::sync::Arc;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::core::{Ctx, Status, Tool, ToolOutput, ToolResult};

/// 轮询间隔（`wait` 用；子进程结束没有事件通知，只能轮）。
const POLL: Duration = Duration::from_millis(50);

/// 列表里任务描述列最多几个字符（`/task` 一行要装下 id / state / time / src）。
const WHAT_MAX: usize = 48;

/// 常驻 agent 的 `wait` 默认等多久（“等下一轮回答”，不是等进程死）。
///
/// 它必须**有界**：一个 idle 的常驻 agent 不会自己动，不限时就会把调用方挂到死。
const RESIDENT_WAIT_SECS: u64 = 600;

/// 池子上限的默认值（`[tools.task] _max_workers` 可以改）。
///
/// 8 这个数的来历：一个 subagent 就是一条模型流 + 一个子进程；再往上加，瓶颈立刻变成网关
/// 与磁盘（`odata run --parallel 70` 那次白等就是同一类错误）。
const DEFAULT_MAX_WORKERS: usize = 8;

/// 把一个目标**拆成几块互不相干的活、同时推进** —— 这是它存在的理由：并行加速。
///
/// 什么时候值得：几块活之间**没有先后依赖**（不同文件 / 不同目录 / 各自独立的验证）。
/// 必须串行依赖、或者一两步就收尾的，自己做更快 —— 派出去再干等不加速，上下文还得你自己交代一遍。
///
/// 动作：`spawn`（立刻返回 id；池子满了排队，不失败）/ `list` / `info`（看它跑到哪了）/
/// `wait`（等它到下一步并拿到回答）/ `cancel`（打断当前回合，进程不退）/ `exit`（结束进程）/
/// `send`（给 `resident` 的 agent 递话）。
///
/// 两条容易踩的：
/// - `text` 必须**自足**：子 agent 只看得到你写的这段话，看不到这次对话、也没法问你 ——
///   要说清改哪里、怎么验、**别碰什么**（并行改同一个文件会互相覆盖）。
/// - 派出去**别盲等**：`info` 会给「已调 N 次工具 · 最近活动 N 秒前」，后者一直不变就是卡住了；
///   要么 `wait` 收结果，要么先去做自己的活、回头 `info` 看一眼。
#[derive(Deserialize, JsonSchema)]
pub struct Task {
    /// 要做什么（见 [`Action`]；schema 里是**七个**值之一）
    pub action: Action,
    /// `spawn`：子会话名（单个目录名，默认由角色和任务正文的哈希生成）
    #[serde(default)]
    pub name: Option<String>,
    /// `spawn`：工具集（`--tools` 同一套说明，如 `"read,edit,bash"`）
    #[serde(default)]
    pub tools: Option<String>,
    /// `spawn`：工作根（`-w`），默认继承父进程
    #[serde(default)]
    pub workspace: Option<String>,
    /// `spawn`：agent **类型**（`<作用域根>/agents/<类型>.md`，见 `task::agents`）。
    /// 它的正文会**追加**到子 agent 的 system prompt（`--append-system-prompt`），
    /// frontmatter 还能覆盖任何配置键（`tools` / `model` / `memory` / `compaction` / …）。
    /// 目录：`<作用域根>/agents/`（优先）→ `<全局根>/agents/`
    #[serde(default)]
    pub agent: Option<String>,
    /// `info` 的目标（**单个**；其它动作一律用 [`Self::ids`]，给它们带 `id` 不生效）
    #[serde(default)]
    pub id: Option<String>,
    /// 多目标动作的目标（**`info` 不看这个，用 [`Self::id`]**）：
    /// - `wait`：要等谁（**空 = 手上任意一条**）。一条 = 就是它；多条 = 这几个里先到位的那一条
    ///   （配合 `spawn` 的排队就是一个 worker pool），`all = true` 时改成“全到齐”。
    /// - `cancel`：打断这几条的当前回合（SIGINT，进程不退，还能接着 `send`）；排队中的 = 出队。
    /// - `send`：把 `text` 这一句话**每个都递一份**（各写各自的 `inbox.jsonl`）。
    /// - `exit`：结束这几条（SIGKILL）；排队中的 = 出队。
    ///
    /// `cancel` / `send` / `exit` **至少要一个**（空列表直接报错）；
    /// `send` 的目标还不限于“我手下的 task”：`lead`（父会话）、兄弟名（同一个 `children/` 里的
    /// 其它会话）、会话 id（`<数据根>/sessions/<id>`）、以及任何绝对/相对路径都认。
    /// 重复/带空白的会去重 —— `wait all` 靠“完成条数 == 目标数”判收尾，重复会让它永远等不齐。
    #[serde(default)]
    pub ids: Vec<String>,
    /// `wait`：只在点了多个目标时有意义。`false`（默认）= 谁先到位先说谁；
    /// `true` = 等**全部**到齐（超时不是失败，返回「已完成 + 还在跑」两段）。
    #[serde(default)]
    pub all: bool,
    /// 给这个 subagent 的**话**（一段文本，一进一出都用它）：
    /// - `spawn`：它的**初始任务描述**（变成它自己的第一条 user 消息）；
    /// - `send`：递给**已经在跑**的会话的下一句话（在下一个 step 边界插进去）。
    #[serde(default)]
    pub text: Option<String>,
    /// `spawn`：生命周期。`once`（默认，跑完退出）/ `resident`（常驻，等 `inbox` 消息，
    /// **不会自己结束**）；看进度用 `info`（TUI 里是 `/tab task:<id>`），停用 `cancel`
    #[serde(default)]
    pub mode: Option<Mode>,
    /// `wait` 的上限（秒）。`once`：**不给 = 一直等**；`resident`：不给 = 等 600s
    /// （它等的是“下一轮回答”，不是等进程死）。`0` = 用各自的默认值
    ///（与仓库里 `timeout_seconds` 的全局约定一致：`0` = 不限时；常驻必须有界，例外见上）。
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    /// 私有参数：`pie` 可执行文件（默认 `current_exe`）
    #[schemars(skip)]
    #[serde(default)]
    pub _pie: Option<String>,
    /// 私有参数：池子上限（`[tools.task] _max_workers`，默认 8）。满了**排队**，不失败
    #[schemars(skip)]
    #[serde(default)]
    pub _max_workers: Option<usize>,
}

/// `task` 的七个动作（**唯一拼写来源**）：
/// - `spawn`：起一个 subagent（立刻返回 id；池子满了排队）
/// - `list`：手上的 task（首行池子，下面 `id/state/time/src/what`）
/// - `info`：现在什么样（不阻塞；结束的附答复 + usage）。目标 = `id`
///   （叫 `info` 而不叫 `status`：TUI 里 `/status` 是**这个会话**的用量，`/info` 才是看 agent 的）
/// - `send`：给一个或多个会话递同一句话（下一个 step 边界生效）。目标 = `ids`，且不限于
///   task：`lead` / 兄弟 / 会话 id / 路径都认（原来那个 `mail` 工具已并入这一条）
/// - `wait`：等下一步。`ids` 空 = 手上任意一条，否则点名的这几个（多个默认“任意一条先到”，
///   `all = true` 则等全部）
/// - `cancel`：**打断**这几条的当前回合（SIGINT）—— 进程不退，可继续 `send`。目标 = `ids`
/// - `exit`：**结束**这几条（SIGKILL）；排队中的 = 出队。目标 = `ids`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Spawn,
    List,
    Info,
    Send,
    Wait,
    Cancel,
    Exit,
}

/// 生命周期：`once` 跑完退出；`resident` 不退出，等 `inbox` 消息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Once,
    Resident,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Once => "once",
            Mode::Resident => "resident",
        }
    }
}

/// 一次调用的**意图**：每个动作只带自己的参数，`Tool::call` 对它做穷尽 match。
///
/// 为什么要有这一层：工具的**入参**必须是一个平铺对象（`action` + 所有动作参数的并集），
/// 那是模型侧最好用的 schema；但业务代码不该在那堆 `Option` 里自己拼 —— 于是先用
/// [`TaskOp::try_from`] 把「形状 + 必填」校验掉，再交给各自的实现。
pub(crate) enum TaskOp {
    Spawn(Spawn),
    List,
    Info {
        id: String,
    },
    Send {
        /// 一个或多个目标（至少一个；每个都递同一句 `text`）
        ids: Vec<String>,
        text: String,
    },
    Wait {
        /// 空 = 手上任意一条；一条 = 就等它；多条 = 这几个里挑（由 `all` 决定任意/全部）
        ids: Vec<String>,
        all: bool,
        /// 0 = 用默认值（`once` 不限时 / `resident` 600s）
        timeout_seconds: u64,
    },
    Cancel {
        ids: Vec<String>,
    },
    Exit {
        ids: Vec<String>,
    },
}

impl TryFrom<Task> for TaskOp {
    type Error = String;

    fn try_from(task: Task) -> Result<Self, String> {
        let Task {
            action,
            text,
            name,
            tools,
            workspace,
            agent,
            id,
            ids,
            all,
            mode,
            timeout_seconds,
            _pie,
            _max_workers,
        } = task;
        let mode = mode.unwrap_or_default();
        // `wait` 只认 `ids`：`id` 是 **`info` 一个动作**的参数。
        // 不静默回退成“等任意一条”——那会让调用方以为在等它，其实在等别人。
        if action == Action::Wait
            && let Some(one) = id.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            return Err(format!(
                "wait 用 `ids`（如 {{\"action\":\"wait\",\"ids\":[\"{one}\"]}}）；`id` 是 info 的参数"
            ));
        }
        Ok(match action {
            Action::Spawn => TaskOp::Spawn(Spawn {
                text: non_empty(text, "spawn 需要 text（任务描述）")?,
                name,
                tools,
                workspace,
                agent,
                mode: mode.as_str().to_string(),
                pie: _pie,
                max_workers: _max_workers,
                // 下面三项是 `spawn()` 解析 agent 定义 / 会话目录后填的，工具这条路上进来时还没有
                system: None,
                config: None,
                parent: String::new(),
            }),
            Action::List => TaskOp::List,
            Action::Info => TaskOp::Info {
                id: required(id, "info 需要 id")?,
            },
            Action::Send => TaskOp::Send {
                ids: targets(ids, "send 需要 ids(和 text)")?,
                text: non_empty(text, "send 需要 text（要递的话）")?,
            },
            Action::Wait => TaskOp::Wait {
                ids: dedupe(ids),
                all,
                timeout_seconds: timeout_seconds.unwrap_or(0),
            },
            Action::Cancel => TaskOp::Cancel {
                ids: targets(ids, "cancel 需要 ids")?,
            },
            Action::Exit => TaskOp::Exit {
                ids: targets(ids, "exit 需要 ids")?,
            },
        })
    }
}

/// `ids` 的**去重 / 去空白**（`wait` / `send` / `cancel` / `exit` 共用一套口径）。
///
/// 去重对 `wait all` 是**必需**的（它靠“完成条数 == 目标数”判收尾，重复会永远等不齐），
/// 对 `cancel` / `exit` 是“别对同一条发两遍信号”。
fn dedupe(ids: Vec<String>) -> Vec<String> {
    let mut one_each: Vec<String> = Vec::with_capacity(ids.len());
    for one in ids.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !one_each.iter().any(|m| m == one) {
            one_each.push(one.to_string());
        }
    }
    one_each
}

/// **至少一个目标**（`send` / `cancel` / `exit`）：空列表在**进实现之前**就报清楚
/// （`wait` 的空列表有语义——“等任意一条”——所以它用 [`dedupe`] 而不是这个）。
fn targets(ids: Vec<String>, what: &str) -> Result<Vec<String>, String> {
    let ids = dedupe(ids);
    if ids.is_empty() {
        return Err(what.to_string());
    }
    Ok(ids)
}

fn non_empty(value: Option<String>, what: &str) -> Result<String, String> {
    match value {
        Some(text) if !text.trim().is_empty() => Ok(text),
        _ => Err(what.to_string()),
    }
}

fn required(value: Option<String>, what: &str) -> Result<String, String> {
    value.ok_or_else(|| what.to_string())
}

impl Tool for Task {
    async fn call(self, ctx: Ctx) -> ToolResult {
        // 先把「形状 + 必填」校验掉，再进各自实现：业务代码不必在 Option 堆里自己拼。
        let op = match TaskOp::try_from(self) {
            Ok(op) => op,
            Err(e) => return Ok(ToolOutput::failure(e)),
        };
        let tasks: Arc<Tasks> = ctx.state.get_or_init(Tasks::default);
        let children = children_for(&ctx);
        match op {
            TaskOp::Spawn(mut spec) => {
                // 谁派的 = **当前会话**的逻辑全名（`chat-1/a1`）。不能从 `children` 反推：
                // 账本是扁平的，子 agent 的 `children` 也指向根那一份，反推出来永远是根。
                spec.parent = crate::tools::task::logical_id(
                    &ctx.config.storage.sessions(),
                    &ctx.session.path,
                );
                let out = spawn(
                    &ctx.config.storage,
                    Some(&ctx.config),
                    &tasks,
                    &children,
                    spec,
                );
                Ok(match out {
                    Ok(text) => ToolOutput::text(text),
                    Err(e) => ToolOutput::failure(e),
                })
            }
            TaskOp::List => Ok(list(&tasks, &children)),
            TaskOp::Info { id } => info(&id, &tasks, &children),
            TaskOp::Send { ids, text } => send_many(&ids, &text, &ctx, &tasks, &children),
            TaskOp::Wait {
                ids,
                all,
                timeout_seconds,
            } => {
                let waiting = wait(&ids, all, timeout_seconds, &tasks, &children);
                if let Some(cancel) = &ctx.cancel {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Ok(ToolOutput::text(crate::cancel::CANCEL_TEXT).cancelled()),
                        out = waiting => out,
                    }
                } else {
                    waiting.await
                }
            }
            TaskOp::Cancel { ids } => cancel_many(&ids, &tasks, &children),
            TaskOp::Exit { ids } => exit_many(&ids, &tasks, &children),
        }
    }
}
