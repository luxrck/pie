//! 进程内对象按类型保存。JSON 数据按名称保存，写入日志时按插件归组。
use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use crate::sync::LockExt;

/// 每个 Pie 一份。JSON 键持久化，类型化对象只活在进程内。
#[derive(Default)]
pub struct State {
    data: Mutex<BTreeMap<String, Value>>,
    slots: Mutex<HashMap<TypeId, Box<dyn Any + Send + Sync>>>,
}

impl State {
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

    pub fn set(&self, key: &str, value: Value) {
        self.data.lock_ok().insert(key.into(), value);
    }
    pub fn get(&self, key: &str) -> Option<Value> {
        self.data.lock_ok().get(key).cloned()
    }
    pub fn remove(&self, key: &str) -> Option<Value> {
        self.data.lock_ok().remove(key)
    }

    /// 工具名与扩展名允许重名。保留原有 session/state 文件分组。
    pub(crate) fn restore(&self, owner: &str, data: &Value) {
        let mut values = self.data.lock_ok();
        if let Some(tools) = data.get("tools").and_then(Value::as_object) {
            values.extend(tools.iter().map(|(key, v)| (key.clone(), v.clone())));
        }
        if let Some(value) = data.get("hooks") {
            values.insert(format!("extension/{owner}"), value.clone());
        }
    }
    pub(crate) fn snapshot(&self, owners: &HashMap<String, String>) -> BTreeMap<String, Value> {
        let mut out = BTreeMap::<String, Value>::new();
        for (key, v) in self.data.lock_ok().iter() {
            if let Some(owner) = key.strip_prefix("extension/") {
                out.entry(owner.into()).or_default()["hooks"] = v.clone();
            } else {
                let owner = owners.get(key).unwrap_or(key);
                out.entry(owner.clone()).or_default()["tools"][key] = v.clone();
            }
        }
        out
    }
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_groups_tools_and_hooks_without_name_collisions() {
        let state = State::default();
        state.set("x", json!(0));
        state.set("x", json!(1));
        state.set("extension/x", json!(2));
        state.set("y", json!(3));
        let owners = HashMap::from([("y".into(), "x".into())]);
        let data = state.snapshot(&owners);
        assert_eq!(data.len(), 1);
        assert_eq!(data["x"], json!({"tools":{"x":1,"y":3},"hooks":2}));
        let restored = State::default();
        restored.restore("x", &data["x"]);
        assert_eq!(restored.snapshot(&owners), data);
        assert_eq!(restored.get("x"), Some(json!(1)));
        assert_eq!(restored.get("extension/x"), Some(json!(2)));
    }
}
