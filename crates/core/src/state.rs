//! 进程内对象按类型保存。JSON 数据按名称保存，写入日志时按插件归组。
use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

type Slot = Arc<OnceLock<Arc<dyn Any + Send + Sync>>>;

use serde_json::{Value, json};

use crate::sync::LockExt;

/// 单个扩展在当前会话中的 JSON 字典。读写都不将锁带出方法。
#[derive(Clone, Default)]
pub struct StateMap {
    pub(crate) inner: Arc<State>,
    pub(crate) owner: String,
}

impl StateMap {
    fn key(&self) -> String {
        format!(
            "extension/{}",
            if self.owner.is_empty() {
                "session"
            } else {
                &self.owner
            }
        )
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.inner
            .data
            .lock_ok()
            .values
            .get(&self.key())?
            .get(key)
            .cloned()
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.inner
            .data
            .lock_ok()
            .values
            .get(&self.key())
            .is_some_and(|v| v.get(key).is_some())
    }

    pub fn keys(&self) -> Vec<String> {
        let data = self.inner.data.lock_ok();
        data.values
            .get(&self.key())
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn insert(&self, key: &str, value: Value) -> Option<Value> {
        self.edit(|m| m.insert(key.into(), value))
    }

    pub fn remove(&self, key: &str) -> Option<Value> {
        self.edit(|m| m.remove(key))
    }

    pub fn clear(&self) {
        self.edit(|m| m.clear());
    }

    fn edit<T>(&self, f: impl FnOnce(&mut serde_json::Map<String, Value>) -> T) -> T {
        let key = self.key();
        let mut data = self.inner.data.lock_ok();
        let Data { values, before, .. } = &mut *data;
        before
            .entry(key.clone())
            .or_insert_with(|| values.get(&key).cloned());
        let value = values.entry(key.clone()).or_insert_with(|| json!({}));
        if !value.is_object() {
            *value = json!({});
        }
        let map = value.as_object_mut().unwrap();
        let result = f(map);
        if map.is_empty() {
            values.remove(&key);
        }
        result
    }

    /// Native-only objects live for the session. They never enter the JSON log.
    pub fn get_or_init<T: Send + Sync + 'static>(&self, init: impl FnOnce() -> T) -> Arc<T> {
        self.inner.get_or_init(init)
    }
}

/// 每个 Pie 一份。JSON 键持久化，类型化对象只活在进程内。
#[derive(Default)]
pub struct State {
    data: Mutex<Data>,
    slots: Mutex<HashMap<TypeId, Slot>>,
}

#[derive(Default)]
struct Data {
    values: BTreeMap<String, Value>,
    // 只保留本批被改动的键的原值，改回去时无需写日志。
    before: BTreeMap<String, Option<Value>>,
    // 没有加载原插件时也要沿用日志中的工具归属。
    owners: HashMap<String, String>,
}

impl State {
    /// 取本会话里类型 `T` 的共享状态；没有就用 `init` 建一个（**仅第一次**）。
    pub fn get_or_init<T: Send + Sync + 'static>(&self, init: impl FnOnce() -> T) -> Arc<T> {
        // 初始化可以依赖其它类型的状态。只在查找槽位时锁表。
        let slot = self
            .slots
            .lock_ok()
            .entry(TypeId::of::<T>())
            .or_default()
            .clone();
        slot.get_or_init(|| Arc::new(init()))
            .clone()
            .downcast::<T>()
            .expect("会话状态槽的类型不一致")
    }

    #[cfg(feature = "wasm")]
    pub(crate) fn extension_notes(&self) -> Vec<(String, String)> {
        let slots = self.slots.lock_ok();
        let Some(ext) = slots
            .get(&TypeId::of::<crate::wasm::WasmExtensions>())
            .and_then(|s| s.get()?.downcast_ref::<crate::wasm::WasmExtensions>())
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

    /// 扩展数据与同名工具分开持久化。
    pub fn extension(&self, owner: &str) -> Option<Value> {
        self.get(&format!("extension/{owner}"))
    }

    pub fn put_extension(&self, owner: &str, value: Value) {
        self.set(&format!("extension/{owner}"), value);
    }

    pub fn set(&self, key: &str, value: Value) {
        let mut data = self.data.lock_ok();
        if data.values.get(key) != Some(&value) {
            let old = data.values.insert(key.into(), value);
            data.before.entry(key.into()).or_insert(old);
        }
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.data.lock_ok().values.get(key).cloned()
    }

    pub fn remove(&self, key: &str) -> Option<Value> {
        let mut data = self.data.lock_ok();
        let old = data.values.remove(key)?;
        data.before
            .entry(key.into())
            .or_insert_with(|| Some(old.clone()));
        Some(old)
    }

    pub(crate) fn restore(&self, owner: &str, snapshot: &Value) {
        let mut data = self.data.lock_ok();
        if let Some(tools) = snapshot.get("tools").and_then(Value::as_object) {
            for (key, value) in tools {
                if key != owner {
                    data.owners.insert(key.clone(), owner.into());
                }
                data.values.insert(key.clone(), value.clone());
            }
        }
        if let Some(value) = snapshot.get("hooks") {
            data.values
                .insert(format!("extension/{owner}"), value.clone());
        }
    }

    /// 每个发生变化的插件写一份完整快照。最后一个键删除后仍要提交空快照。
    pub(crate) fn take_changes(&self, owners: &HashMap<String, String>) -> BTreeMap<String, Value> {
        let mut data = self.data.lock_ok();
        let mut out = BTreeMap::<String, Value>::new();
        for (key, old) in std::mem::take(&mut data.before) {
            if data.values.get(&key) == old.as_ref() {
                continue;
            }
            if let Some(owner) = key.strip_prefix("extension/") {
                out.entry(owner.to_owned()).or_default();
                continue;
            }
            let previous = data.owners.remove(&key).unwrap_or_else(|| key.clone());
            if old.is_some() {
                out.entry(previous.clone()).or_default();
            }
            if data.values.contains_key(&key) {
                let owner = owners.get(&key).cloned().unwrap_or(previous);
                if owner != key {
                    data.owners.insert(key, owner.clone());
                }
                out.entry(owner).or_default();
            }
        }
        if out.is_empty() {
            return out;
        }
        for (key, value) in &data.values {
            if let Some(owner) = key.strip_prefix("extension/") {
                if let Some(snapshot) = out.get_mut(owner) {
                    snapshot["hooks"] = value.clone();
                }
            } else if let Some(snapshot) = out.get_mut(data.owners.get(key).unwrap_or(key)) {
                snapshot["tools"][key] = value.clone();
            }
        }
        for snapshot in out.values_mut() {
            if snapshot.is_null() {
                *snapshot = json!({"tools":{}});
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
    #[test]
    fn scoped_updates_are_atomic_and_restore_by_owner() {
        use super::*;
        let state = StateMap {
            owner: "memory".into(),
            ..Default::default()
        };
        let other = StateMap {
            owner: "other".into(),
            inner: state.inner.clone(),
        };
        other.insert("0", json!("not mine"));
        std::thread::scope(|scope| {
            for i in 0..8 {
                let map = state.clone();
                scope.spawn(move || map.insert(&i.to_string(), json!(i)));
            }
        });
        assert_eq!(state.keys().len(), 8);
        assert_eq!(other.get("0"), Some(json!("not mine")));
        let changes = state.inner.take_changes(&HashMap::new());
        let restored = StateMap {
            owner: "memory".into(),
            ..Default::default()
        };
        restored.inner.restore("memory", &changes["memory"]);
        assert_eq!(restored.get("0"), Some(json!(0)));
        restored.remove("0");
        restored.insert("0", json!(0));
        assert!(restored.inner.take_changes(&HashMap::new()).is_empty());
        restored.clear();
        assert!(!restored.contains_key("0"));
        assert_eq!(
            restored.inner.take_changes(&HashMap::new())["memory"],
            json!({"tools":{}})
        );
    }

    #[test]
    fn nested_initializers_share_each_type() {
        let state = super::State::default();
        let a = state.get_or_init(|| state.get_or_init(|| 7u32).to_string());
        assert_eq!(*a, "7");
        assert_eq!(*state.get_or_init::<u32>(|| unreachable!()), 7);
    }

    use super::*;
    #[test]
    fn snapshot_groups_tools_and_hooks_without_name_collisions() {
        let state = State::default();
        state.set("x", json!(0));
        state.set("x", json!(1));
        state.put_extension("x", json!(2));
        assert_eq!(state.extension("x"), Some(json!(2)));
        state.set("y", json!(3));
        let owners = HashMap::from([("y".into(), "x".into())]);
        let data = state.take_changes(&owners);
        assert_eq!(data.len(), 1);
        assert_eq!(data["x"], json!({"tools":{"x":1,"y":3},"hooks":2}));
        state.set("y", json!(5));
        let moved = state.take_changes(&HashMap::from([("y".into(), "z".into())]));
        assert_eq!(moved["x"], json!({"tools":{"x":1},"hooks":2}));
        assert_eq!(moved["z"], json!({"tools":{"y":5}}));
        let restored = State::default();
        restored.restore("x", &data["x"]);
        assert!(restored.take_changes(&owners).is_empty());
        restored.set("y", json!(4));
        restored.set("y", json!(3));
        assert!(restored.take_changes(&owners).is_empty());
        restored.remove("y");
        let changes = restored.take_changes(&HashMap::new());
        assert_eq!(changes["x"], json!({"tools":{"x":1},"hooks":2}));
        assert_eq!(restored.get("x"), Some(json!(1)));
        assert_eq!(restored.get("extension/x"), Some(json!(2)));
    }
}
