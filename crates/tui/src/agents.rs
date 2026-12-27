//! **agent 的全局标识符**与解析：`<会话>/a1/b2`，加 `main` 与 glob。
//!
//! 为什么需要这一层：`/info` `/cancel` `/exit` `/send` 都吃“一个 agent（或一批）”，
//! 而 id 有多种写法（当前 tab 的、本树的、别的会话的、通配的）。**解析只写一份**，
//! 免得四条命令各有一套（`mail` 当年就是这么跟 `task send` 分叉的）。
//!
//! 两条事实决定了这里的形状：
//!
//! 1. **谁是谁的子只看账本**：子会话落在 `<父>/children/<名字>/`，但层级由 `parent`
//!    （`session/state (runtime).parent`，spawn 时写）说了算 —— 扫目录只能说明“落在哪儿”。
//! 2. **名字树内唯一**（同名 = 同一个 agent，不归档），所以纯名字一般**够用**；
//!    带 `/` 的全名只在跨会话、写脚本时才需要。
//!
//! ⚠ 这两条事实与解析本身都在 [`pie_core::frontend::tree`]（与 `/task` 共用一份）；
//! 这里只剩 **TUI 的形状**：[`AgentRef`] 是给 tab / `/info` / 状态栏用的那一层。

use std::path::{Path, PathBuf};

use pie_core::frontend::tree::{self, Node};

/// 一个 agent 的引用（逻辑身份 + 落点 + 现在什么状态）。
#[derive(Debug, Clone)]
pub(crate) struct AgentRef {
    /// 逻辑全名：`chat-1/a1/b2`（**不带前导 `/`**；显示时才加）
    pub(crate) full: String,
    /// 最后一段（`b2`）——回执、状态栏用
    pub(crate) short: String,
    /// 父的逻辑全名（`chat-1/a1`）
    pub(crate) parent: String,
    /// 会话目录
    pub(crate) dir: PathBuf,
    pub(crate) mode: String,
    pub(crate) alive: bool,
    pub(crate) idle: bool,
    pub(crate) is_main: bool,
}

impl AgentRef {
    /// 给人看的名字：`/chat-1/a1`
    pub(crate) fn display(&self) -> String {
        format!("/{}", self.full)
    }

    /// 树上的节点 → TUI 的引用（事实怎么算的都在 [`pie_core::frontend::tree`]）。
    fn of(node: Node) -> AgentRef {
        let alive = node.alive();
        AgentRef {
            full: node.full,
            short: node.short,
            parent: node.parent.unwrap_or_default(),
            dir: node.dir,
            mode: node.rt.mode,
            alive,
            idle: node.idle,
            is_main: node.is_root,
        }
    }

    /// 补全里那一格状态：`running` / `idle` / `已结束`。
    ///
    /// `idle` 是“被打断过、正在等消息”（`.idle` 标记）：进程还活着，所以 `alive` 也是真。
    pub(crate) fn state_label(&self) -> &'static str {
        if self.idle {
            "idle"
        } else if self.alive {
            "running"
        } else {
            "已结束"
        }
    }

    /// 补全里的**排位**：在跑的最前，其次 idle，最后已结束。
    ///
    /// 为什么：这四条命令里两条（`/cancel` `/exit`）只对活着的做得了事，而 `/info` `/send`
    /// 日常也是先看活的 —— 按目录顺序列出来，十几个 agent 里那两三个在跑的就淹了。
    /// 用 `rank` 而不是直接筛掉结束的：`/info` 看结果、`/send` 重启一个结束的，都是正常用法。
    pub(crate) fn rank(&self) -> u8 {
        if self.idle {
            1
        } else if self.alive {
            0
        } else {
            2
        }
    }
}

/// 扫出**整棵树**：根会话 + `children/` 下所有 agent，用 `parent` 拼出逻辑全名。
///
/// `root` = 根会话目录（`<sessions>/chat-1`），`sessions` = `<数据根>/sessions`。
pub(crate) fn tree(sessions: &Path, root: &Path) -> Vec<AgentRef> {
    tree::whole(sessions, root)
        .into_iter()
        .map(AgentRef::of)
        .collect()
}

/// 解析一个 spec → 命中的 agent（可能多个：通配）。
///
/// 语法（照 shell）：
///   - `main` / 空 → 根会话
///   - 没有前导 `/` → **相对当前 agent**（`me`）：`a1` = 我的子，`*` = 我的所有子，
///     `../*` = 我的兄弟（`..` 不许越过根）
///   - 有前导 `/` → **绝对**：`/chat-1/a1/b2`
///   - 每一段都支持 `*` / `?`；`**` = 任意深度（只在绝对/相对路径中间或末尾）
///   - 纯名字兜底：相对没命中、而全树里**恰好一个**同短名 → 用它（扁平布局下日常够用）
pub(crate) fn resolve(
    sessions: &Path,
    root: &Path,
    me: &str,
    spec: &str,
) -> Result<Vec<AgentRef>, String> {
    // 先把整棵树扫出来：短名要按**整棵树**算（`/info` 的单条详情拿它当 task 名去查）
    let nodes = tree::whole(sessions, root);
    tree::resolve(&nodes, sessions, me, spec)
        .map(|hits| hits.into_iter().map(AgentRef::of).collect())
}

/// 单段 glob：`*` 任意串、`?` 单字符，其它字面匹配。
///
/// 实现只有一份（[`pie_core::frontend::tree::glob_match`]）；这里留着这个入口是因为
/// `tui::agents::*` 已经是对外的一层壳——**解析本身搬去了 [`pie_core::frontend::tree`]**。
#[allow(dead_code)]
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    tree::glob_match(pattern, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("pie-agents-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// 造一棵树（**真嵌套**）：`a1`、`b2` 是根的子；`a1` 又派了 `c3`（落在 `a1/children/`）。
    fn fixture(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let base = tmp(name);
        let sessions = base.join("sessions");
        let root = sessions.join("chat-1");
        std::fs::create_dir_all(root.join("children")).unwrap();
        for (who, parent) in [("a1", "chat-1"), ("b2", "chat-1"), ("c3", "chat-1/a1")] {
            let dir = match who {
                "c3" => root.join("children").join("a1").join("children").join(who),
                _ => root.join("children").join(who),
            };
            std::fs::create_dir_all(&dir).unwrap();
            let line = serde_json::json!({
                "type": "session/state", "id": "e1", "timestamp": "2026-12-09T10:00:00",
                "owner": "runtime",
                "data": {"pid": 1, "started": 1, "mode": "resident", "prompt": "", "parent": parent}
            });
            std::fs::write(dir.join(pie_core::entry::FILE), format!("{line}\n")).unwrap();
        }
        (sessions, root)
    }

    #[test]
    fn tree_rebuilds_the_hierarchy_from_the_parent_field() {
        let (sessions, root) = fixture("tree");
        let refs = tree(&sessions, &root);
        let names: Vec<&str> = refs.iter().map(|r| r.full.as_str()).collect();
        assert_eq!(
            names,
            vec!["chat-1", "chat-1/a1", "chat-1/a1/c3", "chat-1/b2"],
            "递归扫 + parent 字段 → 层级全名（按全名排序）"
        );
    }

    #[test]
    fn resolve_absolute_relative_and_globs() {
        let (sessions, root) = fixture("resolve");
        let hit = |me: &str, spec: &str| {
            resolve(&sessions, &root, me, spec)
                .map(|v| v.iter().map(|r| r.full.clone()).collect::<Vec<_>>())
                .unwrap_or_else(|e| vec![format!("ERR {e}")])
        };

        assert_eq!(hit("chat-1", "main"), vec!["chat-1"]);
        assert_eq!(hit("chat-1", "/chat-1/a1/c3"), vec!["chat-1/a1/c3"]);
        assert_eq!(hit("chat-1", "*"), vec!["chat-1/a1", "chat-1/b2"]);
        // 在 a1 里看：直接子 = c3，兄弟 = a1/b2
        assert_eq!(hit("chat-1/a1", "c3"), vec!["chat-1/a1/c3"]);
        assert_eq!(hit("chat-1/a1", "../*"), vec!["chat-1/a1", "chat-1/b2"]);
        // `**` = 整棵子树
        assert_eq!(
            hit("chat-1", "/chat-1/**"),
            vec!["chat-1/a1", "chat-1/a1/c3", "chat-1/b2"]
        );
        // `**` 相对写：我的整棵子树（`*` 只到直接子）
        assert_eq!(
            hit("chat-1", "**"),
            vec!["chat-1/a1", "chat-1/a1/c3", "chat-1/b2"]
        );
        // 没有 `task:*` 这种旧前缀了（那是 tab key 时代的口误）——匹配不到就报错
        assert!(hit("chat-1", "task:*")[0].starts_with("ERR"));
        // 纯名字兜底（相对没命中 → 全树唯一就认）
        assert_eq!(hit("chat-1/b2", "c3"), vec!["chat-1/a1/c3"]);
        // 找不到 → 明确报错
        assert!(hit("chat-1", "nope")[0].starts_with("ERR"));
    }

    #[test]
    fn glob_segments() {
        assert!(glob_match("a*", "a1"));
        assert!(glob_match("a?", "a1"));
        assert!(!glob_match("a?", "a12"));
        assert!(glob_match("*", ""));
        assert!(glob_match("*-*", "by-size"));
    }
}
