//! 会话级状态：**一会话一份**的东西放这儿（工具/插件的状态 + 会话自己的派生数据）。
//!
//! 为什么合成一个容器：这些东西的共同点是「只在一次会话里有效、跨回合活着」，而读者很分散
//! —— 工具经 `ToolCtx.state` 拿（`repl` 的宿主进程、`read`/`edit` 的读快照）。
//!
//! 两种东西，两种存法（**别混**）：
//!
//! | 什么 | 怎么存 | 为什么 |
//! |---|---|---|
//! | 工具 / 插件的裸 JSON（[`ToolStates`]） | **内联成字段** | 热路径：每次工具调用都要取一次，槽表要多查一次 `TypeId` + 克隆一层 `Arc` |
//! | 少数**类型化缓存 / 长活句柄**（`read` 的读快照、`repl` 的宿主句柄） | 按 `TypeId` 懒建的槽表 | 偶尔才用 / 每会话一个；加一样不必动 `Session` 的字段列表 |
//!
//! **工具状态只有一格**（`ToolStates`）：插件的裸 JSON、`repl` 的画布图索引都在这儿 —— 落盘成
//! `custom{custom_type:"tool:<名字>"}`（`custom` 现在只剩这类动态状态；
//! `system` / `usage` / `compaction_event` 已是一等 entry 类型）。框架**不认识任何具体工具名**：画布图由 `settle_output` 用
//! `call.function.name` 并进去，读它的是 TUI（自己解析）。
//!
//! 容器身份就是那个 `Arc<SessionState>`（共享就 clone 它，没有 `Clone` 实现）。

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

/// 会话级状态：**工具/插件状态**（内联，热路径）+ 类型化槽（懒建：读快照 / `repl` 宿主）。
#[derive(Default)]
pub struct SessionState {
    /// 工具 / 插件的裸 JSON（键 = 工具名 / 插件名）；每次工具调用都要取，所以不做成槽。
    tools: ToolStates,
    /// 按类型懒建的槽：现在两个用户 —— `ReadSnapshots`（读快照）与 `ReplSession`
    /// （`repl` 的长活宿主句柄 + 串行锁，`repl.rs`）。
    slots: Mutex<HashMap<TypeId, Box<dyn Any + Send + Sync>>>,
}

impl SessionState {
    /// 取本会话里类型 `T` 的共享状态；没有就用 `init` 建一个（**仅第一次**）。
    pub fn get_or_init<T: Send + Sync + 'static>(&self, init: impl FnOnce() -> T) -> Arc<T> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Box::new(Arc::new(init())))
            .downcast_ref::<Arc<T>>()
            .expect("会话状态槽的类型不一致")
            .clone()
    }

    /// 工具 / 插件的裸 JSON：形状由工具自己定，Rust 只存取（借用，不再经 `Arc`）。
    pub fn tool_states(&self) -> &ToolStates {
        &self.tools
    }
}

impl std::fmt::Debug for SessionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionState").finish_non_exhaustive()
    }
}

/// 工具 / 插件写进来的**裸 JSON**：两个互不干扰的命名空间。
///
/// 形状由写的一方自己定（`S.state` 是个 dict）——Rust 侧只负责**存与取**，不解释、不校验。
///
/// | 命名空间 | 键 | 谁写 | 落盘 |
/// |---|---|---|---|
/// | **工具状态** | 工具名 | 工具调用结束时交回的 `state`（`repl` 的画布图索引也在这） | `tool:<owner>` 的 `data.tools` |
/// | **插件状态** | 插件名 | 钩子的 `S.state`（handler 返回时交回；工具也能写自己插件那份） | `tool:<owner>` 的 `data.hooks` |
///
/// 为什么分两格：工具状态是「这次调用交回来的整份」，插件状态是「跨事件的一本小账」；
/// 同名（工具叫 `gh`、插件也叫 `gh`）时也不会互相踩。
#[derive(Default)]
pub struct ToolStates {
    inner: Mutex<States>,
}

#[derive(Default)]
struct States {
    /// 工具名 → 该工具的状态（每次调用结束**整份覆盖**）。
    tools: BTreeMap<String, Value>,
    /// 插件名 → 插件级状态（`set_hook_state` / 钩子的 `S.state` 交回来的；与工具状态分开存）。
    hooks: BTreeMap<String, Value>,
}

impl ToolStates {
    /// 一次调用结束时的提交（宿主帧带回来的 `state`）：**整条覆盖** —— 形状是工具自己的，
    /// 合并语义只能它自己定。
    pub fn commit(&self, tool: &str, value: Value) {
        self.lock().tools.insert(tool.to_string(), value);
    }

    /// 取某个工具的当前值（下发调用帧时用）。
    pub fn get(&self, tool: &str) -> Option<Value> {
        self.lock().tools.get(tool).cloned()
    }

    /// 快照（落盘用）：`(工具名, 值)`。
    pub fn snapshot(&self) -> Vec<(String, Value)> {
        clone_pairs(&self.lock().tools)
    }

    /// 写一份**插件级**状态（[`crate::session::Session::set_hook_state`]，插件侧是改 `S.state`）：
    /// **整条覆盖**，与工具状态同款语义（合并由插件自己定）。
    pub fn commit_hook(&self, owner: &str, data: Value) {
        self.lock().hooks.insert(owner.to_string(), data);
    }

    /// 取某个插件的插件级状态（事件帧里按归属下发用）。
    pub fn hook(&self, owner: &str) -> Option<Value> {
        self.lock().hooks.get(owner).cloned()
    }

    /// 插件级状态的快照（落盘用）：`(插件名, 值)`。
    pub fn hooks_snapshot(&self) -> Vec<(String, Value)> {
        clone_pairs(&self.lock().hooks)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, States> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 记一次工具调用产出的**画布图**（`Attachment::Canvas`）：并进该工具状态里的
    /// `images[call_id]`（按 call 去重追加）。
    ///
    /// 框架不认识任何具体工具名 —— 工具名从 `call.function.name` 来（`repl` 只是目前唯一
    /// 产出画布图的工具）。图**不上传、不进消息**，所以必须单独存一份给 `-r` 回放用。
    pub fn record_canvas(&self, tool: &str, call_id: &str, path: &std::path::Path) {
        let text = path.display().to_string();
        let mut states = self.lock();
        let entry = states
            .tools
            .entry(tool.to_string())
            .or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({}); // 形状不对（手改过）→ 重建
        }
        let images = entry
            .as_object_mut()
            .expect("上面刚保证是对象")
            .entry("images")
            .or_insert_with(|| json!({}));
        if !images.is_object() {
            *images = json!({});
        }
        let list = images
            .as_object_mut()
            .expect("上面刚保证是对象")
            .entry(call_id)
            .or_insert_with(|| json!([]));
        if let Some(arr) = list.as_array_mut()
            && !arr.iter().any(|v| v.as_str() == Some(text.as_str()))
        {
            arr.push(json!(text));
        }
    }

    /// 画布图索引（`call_id → 路径[]`）：TUI 回放用；工具没有就返回空表。
    pub fn canvas_images(&self, tool: &str) -> BTreeMap<String, Vec<String>> {
        let states = self.lock();
        let Some(images) = states
            .tools
            .get(tool)
            .and_then(|v| v.get("images"))
            .and_then(|v| v.as_object())
        else {
            return BTreeMap::new();
        };
        images
            .iter()
            .map(|(call, paths)| {
                let paths = paths
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                (call.clone(), paths)
            })
            .collect()
    }

    /// 清空两格（`reset`）。
    pub fn clear(&self) {
        let mut states = self.lock();
        states.tools.clear();
        states.hooks.clear();
    }
}

fn clone_pairs(map: &BTreeMap<String, Value>) -> Vec<(String, Value)> {
    map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

#[cfg(test)]

mod tests {
    use super::*;

    /// 工具状态：覆盖语义 + 画布图按 call 追加去重。
    #[test]
    fn tool_states_commit_and_canvas() {
        let state = SessionState::default();
        let tools = state.tool_states();
        tools.commit("a", json!({"n": 1}));
        tools.commit("a", json!({"n": 2}));
        assert_eq!(tools.get("a"), Some(json!({"n": 2})), "覆盖语义");

        let p = std::path::Path::new("/tmp/x.png");
        tools.record_canvas("repl", "call_1", p);
        tools.record_canvas("repl", "call_1", p); // 同一路径去重
        tools.record_canvas("repl", "call_2", p);
        let images = tools.canvas_images("repl");
        assert_eq!(images.get("call_1").map(|v| v.len()), Some(1));
        assert_eq!(images.get("call_2").map(|v| v.len()), Some(1));
        // 画布图并进了同一格状态里（不再单开条目）
        assert!(tools.get("repl").is_some(), "画布图属于该工具的状态");
        // 别的工具没有画布图
        assert!(tools.canvas_images("other").is_empty());
    }

    /// 工具状态与插件状态是**两格**：同名不互踩，清空两格一起清。
    #[test]
    fn hook_state_is_a_separate_namespace() {
        let state = SessionState::default();
        let tools = state.tool_states();
        tools.commit("gh", json!({"tools": 1}));
        tools.commit_hook("gh", json!({"hooks": 1}));
        assert_eq!(tools.get("gh"), Some(json!({"tools": 1})), "同名不互踩");
        assert_eq!(tools.hook("gh"), Some(json!({"hooks": 1})));
        assert_eq!(
            tools.snapshot(),
            vec![("gh".to_string(), json!({"tools": 1}))]
        );
        assert_eq!(
            tools.hooks_snapshot(),
            vec![("gh".to_string(), json!({"hooks": 1}))]
        );
        tools.commit_hook("gh", json!({"hooks": 2}));
        assert_eq!(tools.hook("gh"), Some(json!({"hooks": 2})), "覆盖语义");
        tools.clear();
        assert!(tools.get("gh").is_none() && tools.hook("gh").is_none());
    }
}
