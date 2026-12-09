//! **agent 的全局标识符**与解析：`<会话>/a1/b2`，加 `main` 与 glob。
//!
//! 为什么需要这一层：`/info` `/cancel` `/exit` `/send` 都吃“一个 agent（或一批）”，
//! 而 id 有多种写法（当前 tab 的、本树的、别的会话的、通配的）。**解析只写一份**，
//! 免得四条命令各有一套（`mail` 当年就是这么跟 `task send` 分叉的）。
//!
//! 两条事实决定了这里的形状：
//!
//! 1. **磁盘是扁平的**：整棵树共用一个 `children/`（见 `task/pool.rs::ledger_root`），
//!    所以“谁是谁的子”只能靠账本里的 `parent`（`custom{runtime}.parent`，spawn 时写）。
//! 2. **名字树内唯一**（同名 = 同一个 agent，不归档），所以纯名字一般**够用**；
//!    带 `/` 的全名只在跨会话、写脚本时才需要。

use std::path::{Path, PathBuf};

use crate::tools::hub::task;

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
}

/// 扫出**整棵树**：根会话 + `children/` 下所有 agent（扁平），用 `parent` 拼出逻辑全名。
///
/// `root` = 根会话目录（`<sessions>/chat-1`），`sessions` = `<数据根>/sessions`。
pub(crate) fn tree(sessions: &Path, root: &Path) -> Vec<AgentRef> {
    let mut out: Vec<AgentRef> = Vec::new();
    let root_full = task::logical_id(sessions, root);
    out.push(AgentRef {
        full: root_full.clone(),
        short: root_full
            .rsplit('/')
            .next()
            .unwrap_or(&root_full)
            .to_string(),
        parent: String::new(),
        dir: root.to_path_buf(),
        mode: "chat".to_string(),
        alive: true, // 主会话就在本进程里
        idle: false,
        is_main: true,
    });
    // 账本是真嵌套的（每个 agent 的工人在它自己的 `children/` 下），所以**递归**扫整棵树
    for f in task::walk(&root.join("children")) {
        let parent = f.parent.clone().unwrap_or_else(|| root_full.clone());
        out.push(AgentRef {
            full: format!("{parent}/{}", f.name),
            short: f.name.clone(),
            parent,
            dir: f.session_dir.clone(),
            mode: f.mode.clone(),
            alive: f.alive(),
            idle: f.idle,
            is_main: false,
        });
    }
    // 短名 = **最短的唯一后缀**（`t1` / `t2` / `t1/a` / `t2/a` / `b` / `c`）：
    // 同名不同分支时自动退到更长的后缀，不用人写全名。
    let shorts = task::shortest(&out.iter().map(|r| r.full.clone()).collect::<Vec<_>>());
    for (r, s) in out.iter_mut().zip(shorts) {
        r.short = s;
    }
    out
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
    let spec = spec.trim();
    let root_full = task::logical_id(sessions, root);
    if spec.is_empty() || spec == "main" {
        let refs = tree(sessions, root);
        return refs
            .into_iter()
            .find(|r| r.is_main)
            .map(|r| vec![r])
            .ok_or_else(|| "根会话不见了".to_string());
    }
    // 绝对：第一段是**根会话 id**（`main` = 当前根）；否则它得是 `<sessions>/` 下的另一个会话
    let (refs, base, pattern) = match spec.strip_prefix('/') {
        Some(rest) => {
            let (first, rest) = match rest.split_once('/') {
                Some((a, b)) => (a, b),
                None => (rest, ""),
            };
            let other = !first.is_empty() && first != "main" && first != root_full;
            if other {
                let dir = sessions.join(first);
                if !dir.is_dir() {
                    return Err(format!("没有这个会话：/{first}（`main` = 当前会话）"));
                }
                let full = task::logical_id(sessions, &dir);
                (tree(sessions, &dir), full, rest.to_string())
            } else {
                (tree(sessions, root), root_full.clone(), rest.to_string())
            }
        }
        None => (tree(sessions, root), me.to_string(), spec.to_string()),
    };
    if pattern.is_empty() {
        // `/` 或 `/chat-1`：就是那个根本身
        return refs
            .iter()
            .find(|r| r.full == base)
            .cloned()
            .map(|r| vec![r])
            .ok_or_else(|| format!("没有这个 agent：{spec}"));
    }
    let mut base = base;
    let hits = walk(&refs, &mut base, &pattern);
    if !hits.is_empty() {
        return Ok(hits);
    }
    // 兜底：纯名字（不含 `/`、不含通配）在整棵树里唯一
    if !spec.contains('/') && !spec.contains('*') && !spec.contains('?') {
        let same: Vec<AgentRef> = refs.iter().filter(|r| r.short == spec).cloned().collect();
        if same.len() == 1 {
            return Ok(same);
        }
    }
    Err(format!(
        "没有这个 agent：{spec}（`/info` 不带参数看当前，`main` 是主会话）"
    ))
}

/// 从 `base` 出发按 `pattern`（`/` 分段）走；`..` 上溯，`*`/`?` 匹配，`**` 任意深度。
fn walk(refs: &[AgentRef], base: &mut String, pattern: &str) -> Vec<AgentRef> {
    let mut current: Vec<AgentRef> = if pattern.is_empty() {
        refs.iter().filter(|r| r.full == *base).cloned().collect()
    } else {
        vec![]
    };
    let mut pool: Vec<AgentRef> = refs.iter().filter(|r| r.full == *base).cloned().collect();
    let segments: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    for (index, seg) in segments.iter().enumerate() {
        let last = index + 1 == segments.len();
        if *seg == ".." {
            // 上溯：当前这批的父（不许越过根）
            let parents: Vec<String> = pool.iter().map(|r| r.parent.clone()).collect();
            pool = refs
                .iter()
                .filter(|r| parents.iter().any(|p| *p == r.full))
                .cloned()
                .collect();
        } else if *seg == "**" {
            // 任意深度：把那批的整棵子树都收进来
            let mut wanted: Vec<String> = pool.iter().map(|r| r.full.clone()).collect();
            let mut changed = true;
            while changed {
                changed = false;
                for r in refs {
                    if wanted.iter().any(|w| *w == r.parent) && !wanted.contains(&r.full) {
                        wanted.push(r.full.clone());
                        changed = true;
                    }
                }
            }
            pool = refs
                .iter()
                .filter(|r| wanted.contains(&r.full))
                .cloned()
                .collect();
        } else {
            pool = refs
                .iter()
                .filter(|r| pool.iter().any(|p| r.parent == p.full))
                .filter(|r| glob_match(seg, r.full.rsplit('/').next().unwrap_or(&r.full)))
                .cloned()
                .collect();
        }
        if last {
            current = pool.clone();
        }
    }
    if segments.is_empty() {
        current
    } else {
        current
    }
    .into_iter()
    .filter(|r| !r.is_main || pattern == "/")
    .collect()
}

/// 单段 glob：`*` 任意串、`?` 单字符，其它字面匹配。
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    fn inner(p: &[char], t: &[char]) -> bool {
        match p.split_first() {
            None => t.is_empty(),
            Some(('*', rest)) => {
                // 星号：吃掉 0..n 个字符
                (0..=t.len()).any(|n| inner(rest, &t[n..]))
            }
            Some(('?', rest)) => !t.is_empty() && inner(rest, &t[1..]),
            Some((c, rest)) => t.first() == Some(c) && inner(rest, &t[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    inner(&p, &t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pie-agents-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// 造一棵树（**真嵌套**）：`a1`、`b2` 是根的子；`a1` 又派了 `c3`（落在 `a1/children/`）。
    fn fixture(name: &str) -> (PathBuf, PathBuf) {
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
                "type": "custom", "id": "e1", "timestamp": "2026-12-09T10:00:00",
                "custom_type": "runtime",
                "data": {"pid": 1, "started": 1, "mode": "resident", "prompt": "", "parent": parent}
            });
            std::fs::write(dir.join(crate::entry::FILE), format!("{line}\n")).unwrap();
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
