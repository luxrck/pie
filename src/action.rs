//! 扩展「改实例」的动作通道：宿主（另一个进程）发**意图** → 落到 [`crate::session::Session`] 上
//! 那批**已有**的方法。
//!
//! 为什么中间要一层队列：改实例的方法（`set_model` / `compact` …）要 `&mut self`，而宿主发帧的时刻
//! 不受我们控制（一批工具并发跑时 `Session` 只有 `&self`）。所以意图先收下，等回合循环手里有
//! `&mut self` 的那一刻（apply point）再执行。
//!
//! 两档（回执里的 `effective` 就是给插件看的语义）：
//!   - **立即**（[`IMMEDIATE`]）：不碰 `&mut Session` 的，当场执行 → `"now"`；
//!   - **排队**（[`QUEUED`]）：入队，apply point 执行 → `"next_step"`（回执只说「已受理」，
//!     不等于「已生效」——这一条必须让插件作者知道）。
//!
//! ⚠ 方法白名单**只有** `Session` 上已有的公开方法：这里不另造 API（扩展的能力面 = `Session`
//! 的能力面，不搞第二套）。

use std::sync::{Arc, Mutex, Weak};

use serde_json::{Value, json};

use crate::cancel::Cancel;
use crate::state::SessionState;

/// 一次方法调用：`{"method": "set_model", "args": {"name": "…"}}`。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MethodCall {
    pub method: String,
    #[serde(default)]
    pub args: Value,
}

/// **立即档**：不碰 `&mut Session` 的方法（当场执行，回执 `effective: "now"`）。
///
/// - `cancel`：共享的 `Cancel`，一按就到（与 TUI 的 Esc 同一个信号）；
/// - `set_hook_state`：写一份**插件级**状态 —— `ToolStates` 内部自己加锁，`&SessionState` 就够，
///   没理由排到 apply point（插件写完立刻就要能读到，排队反而让它以为写失败了）。
pub const IMMEDIATE: &[&str] = &["cancel", "set_hook_state"];

/// **排队档**：要 `&mut self` 的方法（apply point 执行，回执 `effective: "next_step"`）。
pub const QUEUED: &[&str] = &[
    "set_model",
    "set_reasoning_effort",
    "compact",
    "clear_window",
    "reset",
    // 插件往**当前会话**里说话（这两条以前做不到：插件只拿得到 `S`，拿不到 `Pie`）
    "inject_context",
    "send",
];

/// 会话的动作入口：立即档当场办；排队档攒着，等回合循环取走。
///
/// `Clone` 是共享语义（内部是 `Arc`）：`Session` 持一份，宿主桥按会话 id 另取一份。
#[derive(Clone)]
pub struct Actions {
    /// 立即档要用它 —— `Clone` 是共享语义（与 `Session.cancel` 是同一个信号）。
    cancel: Cancel,
    /// `set_hook_state` 落到这里（会话级状态，内部加锁 → 立即档）。
    ///
    /// 用 `Weak`：以前那张路由表（`Registry` 里的 `session_id → Actions`）是**进程级**的，强引用会把
    /// 已经结束的会话连它的工具状态（插件写的 JSON、画布图路径）一起钉住。会话没了 → 报错回去。
    /// （那张表已随 pyplugin 退役删掉，`Weak` 保留：`Actions` 仍可能比 `Session` 活得久。）
    state: Weak<SessionState>,
    queue: Arc<Mutex<Vec<MethodCall>>>,
}

impl std::fmt::Debug for Actions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Actions")
            .field("queued", &self.queued())
            .finish_non_exhaustive()
    }
}

impl Actions {
    pub fn new(cancel: Cancel, state: &Arc<SessionState>) -> Self {
        Self {
            cancel,
            state: Arc::downgrade(state),
            queue: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 收下一次方法调用，**当场**给回执（`{"ok": …, "effective": …}`）。
    ///
    /// 排队档的回执字段叫 `effective: "next_step"`：它表示「已受理」，**不是**「已生效」
    /// —— 插件别拿它当生效凭据。
    pub fn submit(&self, method: &str, args: Value) -> Value {
        if !IMMEDIATE.contains(&method) && !QUEUED.contains(&method) {
            let mut known = IMMEDIATE.to_vec();
            known.extend_from_slice(QUEUED);
            return json!({
                "ok": false,
                "error": format!("未知方法: {method}（可用: {}）", known.join(", ")),
            });
        }
        if method == "set_hook_state" {
            return self.set_hook_state(args);
        }
        if IMMEDIATE.contains(&method) {
            // 剩下的立即档只有 cancel（`Cancel` 共享语义 → 与 TUI 的 Esc 是同一个信号）
            self.cancel.cancel();
            return json!({"ok": true, "effective": "now"});
        }
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(MethodCall {
                method: method.to_string(),
                args,
            });
        json!({"ok": true, "effective": "next_step"})
    }

    /// `set_hook_state`：`{"owner": "插件名", "data": {…}}` → `ToolStates` 的插件状态格。
    ///
    /// 名字与 [`crate::session::Session::set_hook_state`] 一致（白名单里的名字**就是 `Session` 的
    /// 公开方法名**）—— 但也只是名字一致：这里拿不到 `&Session`，落点直接是 `ToolStates` 那格。
    ///
    /// 形状不校验（插件自己的账），但 `owner` 必须有 —— 不然写进去没人取得回来，
    /// 而静默丢掉是插件最难查的那种 bug。`data` 缺省不补：要清空就显式传 `{}`。
    fn set_hook_state(&self, args: Value) -> Value {
        let owner = args
            .get("owner")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if owner.is_empty() {
            return json!({"ok": false, "error": "set_hook_state 缺 owner（插件名）"});
        }
        let Some(data) = args.get("data") else {
            return json!({"ok": false, "error": "set_hook_state 缺 data（要清空就传 {}）"});
        };
        let Some(state) = self.state.upgrade() else {
            return json!({"ok": false, "error": "会话已结束，状态写不进去"});
        };
        state.tool_states().commit_hook(&owner, data.clone());
        json!({"ok": true, "effective": "now"})
    }

    /// apply point：取走排队档（调用方拿着 `&mut Session` 逐条执行）。
    pub fn take(&self) -> Vec<MethodCall> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// 手上还排着几条（`Debug` 用）。
    fn queued(&self) -> usize {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (Actions, Arc<SessionState>) {
        let state = Arc::new(SessionState::default());
        let actions = Actions::new(Cancel::new(), &state);
        (actions, state)
    }

    #[test]
    fn immediate_actions_fire_on_the_spot_and_queued_ones_line_up() {
        let cancel = Cancel::new();
        let state = Arc::new(SessionState::default());
        let actions = Actions::new(cancel.clone(), &state);

        let receipt = actions.submit("cancel", json!({}));
        assert_eq!(receipt["effective"], "now");
        assert!(cancel.is_cancelled(), "cancel 是立即档，回执之前就该生效");

        let receipt = actions.submit("set_model", json!({"name": "x"}));
        assert_eq!(receipt["effective"], "next_step");
        assert_eq!(actions.take().len(), 1, "排队档要留在队列里等 apply point");
        assert_eq!(actions.take().len(), 0, "取过就没了");
    }

    /// `set_hook_state`：立即落到插件状态格（不必等 apply point），并校验参数。
    #[test]
    fn set_hook_state_writes_plugin_state_on_the_spot() {
        let (actions, state) = setup();
        let receipt = actions.submit(
            "set_hook_state",
            json!({"owner": "tagbot", "data": {"n": 1}}),
        );
        assert_eq!(receipt["ok"], true);
        assert_eq!(receipt["effective"], "now");
        assert_eq!(
            state.tool_states().hook("tagbot"),
            Some(json!({"n": 1})),
            "立即生效"
        );
        assert!(actions.take().is_empty(), "立即档不排队");
        // 覆盖语义
        actions.submit(
            "set_hook_state",
            json!({"owner": "tagbot", "data": {"n": 2}}),
        );
        assert_eq!(state.tool_states().hook("tagbot"), Some(json!({"n": 2})));

        let bad = actions.submit("set_hook_state", json!({"data": {}}));
        assert_eq!(bad["ok"], false);
        assert!(bad["error"].as_str().unwrap().contains("owner"), "{bad}");
        let bad = actions.submit("set_hook_state", json!({"owner": "tagbot"}));
        assert_eq!(bad["ok"], false);
        assert!(bad["error"].as_str().unwrap().contains("data"), "{bad}");
    }

    /// 会话已经没了（`Weak` 升级不了）→ 报错回去，而不是 panic / 静默丢。
    #[test]
    fn set_hook_state_fails_after_the_session_is_gone() {
        let state = Arc::new(SessionState::default());
        let actions = Actions::new(Cancel::new(), &state);
        drop(state);
        let receipt = actions.submit("set_hook_state", json!({"owner": "tagbot", "data": {}}));
        assert_eq!(receipt["ok"], false);
        assert!(receipt["error"].as_str().unwrap().contains("会话已结束"));
    }

    #[test]
    fn unknown_methods_are_rejected_with_the_whitelist() {
        let (actions, _state) = setup();
        let receipt = actions.submit("rm_rf", json!({}));
        assert_eq!(receipt["ok"], false);
        assert!(
            receipt["error"].as_str().unwrap().contains("set_model"),
            "报错要列出可用方法：{receipt}"
        );
    }
}
