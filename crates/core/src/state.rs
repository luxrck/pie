//! 进程内对象按类型保存。JSON 数据按名称保存，写入日志时按插件归组。
use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use crate::sync::LockExt;

/// 会话级状态：**工具/插件状态**（内联，热路径）+ 类型化槽（懒建：读快照 / `exec` 宿主）。
#[derive(Default)]
pub struct SessionState {
    pub(crate) ui: crate::ui::Ui,
    pub(crate) pending_ops: Mutex<Vec<crate::Op>>,
    /// 工具 / 插件的裸 JSON（键 = 工具名 / 插件名）；每次工具调用都要取，所以不做成槽。
    data: Mutex<States>,
    /// 按类型懒建的槽：现在两个用户 —— `ReadSnapshots`（读快照）与 `ReplSession`
    /// （`exec` 的长活宿主句柄 + 串行锁，`exec.rs`）。
    slots: Mutex<HashMap<TypeId, Box<dyn Any + Send + Sync>>>,
}

impl SessionState {
    pub(crate) fn with_ui(ui: crate::ui::Ui) -> Self {
        Self {
            ui,
            ..Self::default()
        }
    }
    /// 取本会话里类型 `T` 的共享状态；没有就用 `init` 建一个（**仅第一次**）。
    pub fn get_or_init<T: Send + Sync + 'static>(&self, init: impl FnOnce() -> T) -> Arc<T> {
        let mut slots = self.slots.lock_ok();
        slots
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Box::new(Arc::new(init())))
            .downcast_ref::<Arc<T>>()
            .expect("会话状态槽的类型不一致")
            .clone()
    }

    #[cfg(feature = "wasm")]
    pub(crate) fn extension_notes(&self) -> Vec<(String, String)> {
        let slots = self.slots.lock_ok();
        let Some(ext) = slots
            .get(&TypeId::of::<crate::wasm::WasmExtensions>())
            .and_then(|s| s.downcast_ref::<Arc<crate::wasm::WasmExtensions>>())
        else {
            return Vec::new();
        };
        ext.instances
            .iter()
            .filter_map(|e| Some((e.name.clone(), e.system_note.clone()?)))
            .collect()
    }

    #[cfg(feature = "wasm")]
    pub(crate) fn detach_extensions(&self) {
        // StoreData 持有 Ctx.state，Session 释放时打断这个环，在槽锁外析构。
        let extensions = self
            .slots
            .lock_ok()
            .remove(&TypeId::of::<crate::wasm::WasmExtensions>());
        drop(extensions);
    }

    pub fn commit(&self, tool: &str, value: Value) {
        self.data.lock_ok().tools.insert(tool.into(), value);
    }
    pub fn get(&self, tool: &str) -> Option<Value> {
        self.data.lock_ok().tools.get(tool).cloned()
    }
    pub fn commit_extension(&self, owner: &str, value: Value) {
        self.data.lock_ok().hooks.insert(owner.into(), value);
    }
    pub fn extension(&self, owner: &str) -> Option<Value> {
        self.data.lock_ok().hooks.get(owner).cloned()
    }
    pub(crate) fn restore(&self, owner: &str, data: &Value) {
        let mut state = self.data.lock_ok();
        if let Some(tools) = data.get("tools").and_then(Value::as_object) {
            state.tools.extend(
                tools
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
        }
        if let Some(hooks) = data.get("hooks") {
            state.hooks.insert(owner.into(), hooks.clone());
        }
    }
    /// 在同一把锁下快照，日志写入在锁外进行。
    pub(crate) fn snapshot(&self, owners: &HashMap<String, String>) -> BTreeMap<String, Value> {
        let state = self.data.lock_ok();
        let mut out = BTreeMap::<String, Value>::new();
        for (tool, value) in &state.tools {
            let owner = owners.get(tool).unwrap_or(tool);
            out.entry(owner.clone()).or_default()["tools"][tool] = value.clone();
        }
        for (owner, value) in &state.hooks {
            out.entry(owner.clone()).or_default()["hooks"] = value.clone();
        }
        out
    }
}

#[derive(Default)]
struct States {
    tools: BTreeMap<String, Value>,
    hooks: BTreeMap<String, Value>,
}

impl std::fmt::Debug for SessionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionState").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_groups_tools_and_hooks_without_name_collisions() {
        let state = SessionState::default();
        state.commit("x", json!(0));
        state.commit("x", json!(1));
        state.commit_extension("x", json!(2));
        state.commit("y", json!(3));
        let owners = HashMap::from([("y".into(), "x".into())]);
        let data = state.snapshot(&owners);
        assert_eq!(data.len(), 1);
        assert_eq!(data["x"], json!({"tools":{"x":1,"y":3},"hooks":2}));
        let restored = SessionState::default();
        restored.restore("x", &data["x"]);
        assert_eq!(restored.snapshot(&owners), data);
        assert_eq!(restored.get("x"), Some(json!(1)));
        assert_eq!(restored.extension("x"), Some(json!(2)));
    }
}
