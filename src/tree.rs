//! 会话树的**事实层**：谁是谁的子、全名怎么拼、哪些还活着。
//!
//! 同一组事实原来写了三遍（`tui::agents` 给 TUI 列树 / `tools::task::scan` 给 `/task`
//! 判活与渲染 / `pie::tree_root` 给“父子同树”判定剥前缀）。现在事实只在这里算一次，
//! **呈现留在各自的前端**（TUI 的表格、`task` 工具的文本表都不进来）。
//!
//! 三条事实决定了这里的形状：
//!
//! 1. **账本是真嵌套的**：每个 agent 的工人在它自己的 `children/` 下（`task::ledger_root`），
//!    所以“整棵树”只能**递归扫目录**（`walk`；深度上限 `MAX_DEPTH` 防一个坏账本拖垮列表）。
//! 2. **层级看账本、不看目录**：`custom{runtime}` 里的 `parent` 才是“谁派的”，目录只说“落在哪儿”。
//!    老记录没这个键 → 全名只能按裸名算（`join`）；`whole` 另有“孤儿挂根”的口径，见那里。
//! 3. **判活只看 `.running` 的独占锁**，不看 pid：进程不管怎么死内核都会释放锁，而 pid 会被复用。
//!
//! ⚠ 全名/短名两套词表在这里都有：
//!   - `Node::full` = 逻辑全名（`chat-1/a1`，**不带**前导 `/`）；
//!   - `Node::name` = 账本里的名字（目录名，黑板 `status.<name>`、`dir_of` 认它）；
//!   - `Node::short` = **最短唯一后缀**（`/info` 那种人写的形式，`t1` / `t1/a`）。

use std::path::{Path, PathBuf};

use serde_json::Value;

/// 递归深度上限：防一个坏账本把 `task list` 拖垮。
const MAX_DEPTH: usize = 8;

/// “等消息”标记：子进程被 cancel 后写，接到下一条消息前删（见 `main.rs` 的回合循环）。
pub const IDLE_MARKER: &str = ".idle";

// ---------------------------------------------------------------- 前缀 / 全名

/// 会话树的根：把末尾的 `/children/<key>` 一层层剥掉。
///
/// `<sessions>/chat-1/children/a1/children/b2` → `<sessions>/chat-1`。
pub(crate) fn root(mut dir: &Path) -> &Path {
    while dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n == "children")
        == Some(true)
    {
        let Some(parent) = dir.parent() else { break };
        let Some(root) = parent.parent() else { break };
        dir = root;
    }
    dir
}

/// 拼逻辑全名：`父/短名`；账本没记父（或记成空串）→ 只有短名。
pub(crate) fn join(parent: Option<&str>, name: &str) -> String {
    match parent {
        Some(p) if !p.is_empty() => format!("{p}/{name}"),
        _ => name.to_string(),
    }
}

/// 这个节点的父叫什么（`chat-1/a1` → `a1`；根 → `None`）。
pub(crate) fn parent_name(parent: Option<&str>) -> Option<&str> {
    parent
        .and_then(|p| p.rsplit('/').next())
        .filter(|n| !n.is_empty())
}

/// 会话目录 → **逻辑全名**：`<sessions>/chat-1/children/a1` → `chat-1/a1`（丢掉 `children` 段）。
///
/// 磁盘是扁平的（整棵树共用一个 `children/`），所以层级只看这条字符串与账本里的 `parent`。
pub(crate) fn logical_id(sessions: &Path, dir: &Path) -> String {
    let rel = dir.strip_prefix(sessions).unwrap_or(dir);
    rel.components()
        .filter(|c| c.as_os_str() != "children")
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// 每个全名取**最短的唯一后缀**：`["chat-1/t1","chat-1/t1/a","chat-2/t2/a"]`
/// → `["t1","t1/a","t2/a"]`。判据是“没有任何别人的全名以它结尾”。
///
/// ⚠ 实现是 O(n × 深度)，**不是** O(n²)：每个候选项在全树里出现几次先数一遍（后缀只可能
/// 从**段边界**起算，一个全名最多枚个“深度”个），判“唯一”就是查表。
/// （原来是拿每个候选和其余所有全名比一遍：6000 个子会话时一次就 157 ms —— 而 `whole`
/// 与 `/task` 那两路每秒都要算它。）
pub(crate) fn shortest(fulls: &[String]) -> Vec<String> {
    use std::collections::HashMap;
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for full in fulls {
        let mut start = 0usize;
        loop {
            *counts.entry(&full[start..]).or_insert(0) += 1;
            match full[start..].find('/') {
                Some(i) => start += i + 1,
                None => break,
            }
        }
    }
    fulls
        .iter()
        .map(|full| {
            // 段边界（含 0）：从**最后一段**往前找第一个只出现一次的（最短即胜）
            let mut starts = vec![0usize];
            for (i, b) in full.bytes().enumerate() {
                if b == b'/' {
                    starts.push(i + 1);
                }
            }
            for &start in starts.iter().rev() {
                let cand = &full[start..];
                if counts.get(cand).copied().unwrap_or(0) == 1 {
                    return cand.to_string();
                }
            }
            full.clone() // 全名重了：没比它更短的可分
        })
        .collect()
}

// ---------------------------------------------------------------- 判活

/// 这个会话目录现在有没有进程在跑：**拿不到共享锁 = 有人持独占 = 活着**。
///
/// 只有 `WouldBlock` 才算活着；其他错误（文件不在 / 没权限）一律当“不在跑”。
pub(crate) fn alive(dir: &Path) -> bool {
    let Ok(f) = std::fs::File::open(dir.join(".running")) else {
        return false;
    };
    // ⚠ 错误类型是 `std::fs::TryLockError`（不是 `io::Error`）：`WouldBlock` = 有人持锁。
    matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock))
}

/// `cancel` 之后在等消息？（[`IDLE_MARKER`] 存在）
pub(crate) fn idle(dir: &Path) -> bool {
    dir.join(IDLE_MARKER).exists()
}

// ---------------------------------------------------------------- 账本记录

/// `custom{runtime}` 的**当前快照**（`Session::announce` 顺手写的一份，最新那条）。
///
/// 为什么要单开一个文件：`session.jsonl` 里的 runtime 记录**不在开头也不一定在结尾**
/// （重启一个子会话会再写一条，之后又接着往里写消息），而「列子会话」这件事每秒都在做
/// （TUI 状态栏 / `/task` 面板 / 补全）—— 整份读 + 逐行 `serde_json` 在子会话多、轨迹大时
/// 会把界面拖死（实测 20 × 4 MB ≈ 100 ms，而纯 `read_dir` 只要 20 µs）。读侧应 O(1)。
pub(crate) const RUNTIME_MARKER: &str = ".runtime";

/// `custom{runtime}` 里记的东西：子进程启动时自己写的，是恢复的唯一抓手。
#[derive(Debug, Clone)]
pub(crate) struct Runtime {
    /// 进程 pid（`inline` 时是**宿主**的）
    pub(crate) pid: u32,
    pub(crate) started_ms: u64,
    /// `once` / `resident`（老记录没这个键 → `once`）。
    pub(crate) mode: String,
    /// 任务描述（完整，展示时才截断）。
    pub(crate) what: String,
    /// **谁派的**（逻辑全名，如 `chat-1/a1`）。老记录没这个键 → `None`。
    pub(crate) parent: Option<String>,
    /// 进程内子会话（`Pie::fork` / `Batch` / `attach` 建的那些）：取消它**绝不能** `killpg`。
    pub(crate) inline: bool,
    /// 角色类型（`.pie/agents/<类型>.md`）：重启时还原同一个人
    pub(crate) agent: Option<String>,
    /// 它当时用的工具集（重启沿用）
    pub(crate) tools: Option<String>,
}

/// 读当前的 `custom{runtime}`（pid / started / mode / prompt / parent / inline …）。
///
/// 先看快照文件 [`RUNTIME_MARKER`]（`Session::announce` 写的 = 最新那一条）；
/// 老会话 / 手造的会话目录没这个文件 → 退回扫 `session.jsonl`，**顺手把结果存成快照**
///（自迁移）：不存的话每次扫都要把整份日志读一遍 —— 实测 6000 个子会话 = 456 MB ≈ 0.9 s/次，
/// 而「列子会话」这件事每秒都在做。
pub(crate) fn runtime(dir: &Path) -> Option<Runtime> {
    let marker = dir.join(RUNTIME_MARKER);
    if let Some(rt) = snapshot_of(&marker) {
        return Some(rt);
    }
    // 没有快照 → 扫日志（**最后一条赢**：重启一个子会话会再写一条）
    let data = runtime_of_log(&dir.join(crate::entry::FILE))?;
    let rt = Runtime::of(&data)?;
    // 落不下（只读目录 / 没权限）就算了：下次再扫一遍就是了。
    // 用 `write_swap`（只原子、**不 fsync**）：它是缓存，批量迁移 6000 个目录时
    // `write_atomic` 那笔 `sync_all` 要 10 s。
    let _ = crate::storage::write_swap(&marker, data.to_string().as_bytes());
    Some(rt)
}

/// 快照文件 → `Runtime`（文件不在 / 坏了 → `None`，那就走扫日志那条路）。
fn snapshot_of(marker: &Path) -> Option<Runtime> {
    let text = std::fs::read_to_string(marker).ok()?;
    let data = serde_json::from_str::<Value>(&text).ok()?;
    Runtime::of(&data)
}

impl Runtime {
    /// 账本的 `data` 对象 → `Runtime`（`pid` 是唯一必填项）。
    fn of(data: &Value) -> Option<Runtime> {
        Some(Runtime {
            pid: data.get("pid")?.as_u64()? as u32,
            started_ms: data.get("started").and_then(Value::as_u64).unwrap_or(0),
            mode: data
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("once")
                .to_string(),
            what: data
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            agent: data
                .get("agent")
                .and_then(Value::as_str)
                .map(str::to_string),
            tools: data
                .get("tools")
                .and_then(Value::as_str)
                .map(str::to_string),
            parent: data
                .get("parent")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_string),
            inline: data.get("inline").and_then(Value::as_bool).unwrap_or(false),
        })
    }
}

/// 从 `session.jsonl` 里挑**最后一条** `custom{runtime}`（返回它的 `data`）。
///
/// 逐行读（不把整份读进内存）+ 先做**子串预筛**：消息行占 99.9%（一行就几千字），
/// 不该为了找一条记录把它们全 `from_str` 一遍。这条路只给没有快照的目录用。
fn runtime_of_log(path: &Path) -> Option<Value> {
    use std::io::BufRead as _;
    let mut reader = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let mut found = None;
    let mut buf = String::new();
    loop {
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if !buf.contains("\"custom_type\":\"runtime\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(buf.trim_end()) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("custom") {
            continue;
        }
        if let Some(data) = v.get("data")
            && Runtime::of(data).is_some()
        {
            found = Some(data.clone()); // 不 break：**最后一条赢**
        }
    }
    found
}

// ---------------------------------------------------------------- 节点

/// 树上的一个节点：一棵会话在磁盘上的全部事实。
#[derive(Debug, Clone)]
pub(crate) struct Node {
    /// 账本里的名字 = 目录名（`a1`）
    pub(crate) name: String,
    /// 逻辑全名（`chat-1/a1`，不带前导 `/`）
    pub(crate) full: String,
    /// **最短唯一后缀**（人写的形式）。[`whole`] 按整棵树算；单目录扫出来的就是 `name`
    pub(crate) short: String,
    /// 父的逻辑全名（账本没记 → `None`）
    pub(crate) parent: Option<String>,
    /// 会话目录
    pub(crate) dir: PathBuf,
    /// 账本里 `custom{runtime}` 的其余事实（pid / 起止 / 任务描述 / inline …）
    pub(crate) rt: Runtime,
    /// `cancel` 之后在等消息
    pub(crate) idle: bool,
    /// 树根（主会话）：就在本进程里
    pub(crate) is_root: bool,
}

impl Node {
    /// 单个目录 → 节点。不是目录 / 是 `.prev` / 没有 `custom{runtime}` 记录 → `None`
    ///（后者 = 这还不是一个登记过的会话：刚建好、正在起）。
    pub(crate) fn at(dir: &Path) -> Option<Node> {
        let name = dir.file_name()?.to_string_lossy().into_owned();
        if !dir.is_dir() || name == ".prev" {
            return None;
        }
        let rt = runtime(dir)?;
        let parent = rt.parent.clone();
        Some(Node {
            full: join(parent.as_deref(), &name),
            short: name.clone(),
            name,
            parent,
            dir: dir.to_path_buf(),
            rt,
            idle: idle(dir),
            is_root: false,
        })
    }

    /// 还活着吗？根**恒真**（它就在本进程里，也没有 `.running` 租约），其余只看租约。
    pub(crate) fn alive(&self) -> bool {
        self.is_root || alive(&self.dir)
    }

    /// 父叫什么（`chat-1/a1` → `a1`；根 → `None`）。
    pub(crate) fn parent_name(&self) -> Option<&str> {
        parent_name(self.parent.as_deref())
    }
}

/// 一层：`dir` 下每个**登记过**的子会话（按名字排）。
pub(crate) fn children(dir: &Path) -> Vec<Node> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Node> = rd.flatten().filter_map(|e| Node::at(&e.path())).collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// 递归扫一整棵子树（按全名排）。
///
/// 关键词：**按目录往下走**，不靠“这一层有没有记录” ——
/// 否则一个还没有 `custom{runtime}` 的中转目录（刚建好、正在起）会把整棵子树截断。
pub(crate) fn walk(dir: &Path) -> Vec<Node> {
    fn rec(dir: &Path, depth: usize, out: &mut Vec<Node>) {
        if depth > MAX_DEPTH {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let d = e.path();
            if d.is_dir()
                && let Some(n) = Node::at(&d)
            {
                out.push(n);
            }
            let kids = d.join("children");
            if kids.is_dir() {
                rec(&kids, depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    rec(dir, 0, &mut out);
    out.sort_by(|a, b| a.full.cmp(&b.full));
    out
}

/// 整棵树：根会话 + 它的所有后代（[`walk`] 的顺序，根在最前）。
///
/// 两条口径在这里定死（别处别再自己拼）：
///   - 账本没记 `parent` 的老记录**挂到根上** —— 目录位置（`<根>/children/x`）说明它就是根的直接子；
///     `/task` 那侧另有口径（裸名，见 `task::scan::Found::full`），因为它的歧义提示要的是账本原名。
///   - `short` 按**整棵树**算最短唯一后缀（`t1` / `t1/a`），不是按调用方挑出来的子集。
pub(crate) fn whole(sessions: &Path, root: &Path) -> Vec<Node> {
    let root_full = logical_id(sessions, root);
    let mut out = vec![Node {
        name: root_full
            .rsplit('/')
            .next()
            .unwrap_or(&root_full)
            .to_string(),
        short: root_full.clone(),
        full: root_full.clone(),
        parent: None,
        dir: root.to_path_buf(),
        // 根没有账本记录（TUI 的主会话不发 `.running` 租约），字段只为了让形状统一
        rt: Runtime {
            pid: std::process::id(),
            started_ms: 0,
            mode: "chat".to_string(),
            what: String::new(),
            parent: None,
            inline: false,
            agent: None,
            tools: None,
        },
        idle: false,
        is_root: true,
    }];
    for mut node in walk(&root.join("children")) {
        if node.parent_name().is_none() {
            node.parent = Some(root_full.clone());
            node.full = join(node.parent.as_deref(), &node.name);
        }
        out.push(node);
    }
    shorten(&mut out);
    out
}

/// 给一批节点算**最短唯一后缀**（`Node::short`）：`t1` / `t2` / `t1/a` / `t2/a`。
///
/// 算法只有一份（[`shortest`]，`/task` 的表格也用同一个）。
pub(crate) fn shorten(nodes: &mut [Node]) {
    let shorts = shortest(&nodes.iter().map(|n| n.full.clone()).collect::<Vec<_>>());
    for (node, short) in nodes.iter_mut().zip(shorts) {
        node.short = short;
    }
}

// ---------------------------------------------------------------- 名字解析

/// 解析一个 spec → 命中的节点（可能多个：通配）。
///
/// `nodes` = **已经扫好的当前这棵树**（[`whole`] 的产物，第一项是根）。
///
/// 语法（照 shell）：
///   - `main` / 空 → 根会话
///   - 没有前导 `/` → **相对当前 agent**（`me`）：`a1` = 我的子，`*` = 我的所有子，
///     `../*` = 我的兄弟（`..` 不许越过根）
///   - 有前导 `/` → **绝对**：`/chat-1/a1/b2`（第一段是根会话 id；写别的会话 id 就现扫那棵树）
///   - 每一段都支持 `*` / `?`；`**` = 任意深度（只在绝对/相对路径中间或末尾）
///   - 纯名字兜底：相对没命中、而全树里**恰好一个**同短名 → 用它（扁平布局下日常够用）
pub(crate) fn resolve(
    nodes: &[Node],
    sessions: &Path,
    me: &str,
    spec: &str,
) -> Result<Vec<Node>, String> {
    let spec = spec.trim();
    let root_full = nodes
        .iter()
        .find(|n| n.is_root)
        .map(|n| n.full.clone())
        .unwrap_or_default();
    if spec.is_empty() || spec == "main" {
        return nodes
            .iter()
            .find(|n| n.is_root)
            .cloned()
            .map(|n| vec![n])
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
                let full = logical_id(sessions, &dir);
                (whole(sessions, &dir), full, rest.to_string())
            } else {
                (nodes.to_vec(), root_full.clone(), rest.to_string())
            }
        }
        None => (nodes.to_vec(), me.to_string(), spec.to_string()),
    };
    if pattern.is_empty() {
        // `/` 或 `/chat-1`：就是那个根本身
        return refs
            .iter()
            .find(|n| n.full == base)
            .cloned()
            .map(|n| vec![n])
            .ok_or_else(|| format!("没有这个 agent：{spec}"));
    }
    let hits = expand(&refs, &base, &pattern);
    if !hits.is_empty() {
        return Ok(hits);
    }
    // 兜底：纯名字（不含 `/`、不含通配）在整棵树里唯一
    if !spec.contains('/') && !spec.contains('*') && !spec.contains('?') {
        let same: Vec<Node> = refs
            .iter()
            .filter(|n| suffix_is(&n.full, spec))
            .cloned()
            .collect();
        if same.len() == 1 {
            return Ok(same);
        }
    }
    Err(format!(
        "没有这个 agent：{spec}（`/info` 不带参数看当前，`main` 是主会话）"
    ))
}

/// `full` 的最后一段是不是 `name`（**按段边界**，`a/b` 不会匹配 `c/db`）。
///
/// “全树里恰好一个” = `task::shortest` 的“最短唯一后缀”判据。
fn suffix_is(full: &str, name: &str) -> bool {
    full == name
        || full
            .strip_suffix(name)
            .is_some_and(|head| head.ends_with('/'))
}

/// 从 `base` 出发按 `pattern`（`/` 分段）走；`..` 上溯，`*`/`?` 匹配，`**` 任意深度。
fn expand(nodes: &[Node], base: &str, pattern: &str) -> Vec<Node> {
    let mut current: Vec<Node> = if pattern.is_empty() {
        nodes.iter().filter(|n| n.full == *base).cloned().collect()
    } else {
        vec![]
    };
    let mut pool: Vec<Node> = nodes.iter().filter(|n| n.full == *base).cloned().collect();
    let segments: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    for (index, seg) in segments.iter().enumerate() {
        let last = index + 1 == segments.len();
        if *seg == ".." {
            // 上溯：当前这批的父（不许越过根）
            let parents: Vec<String> = pool.iter().filter_map(|n| n.parent.clone()).collect();
            pool = nodes
                .iter()
                .filter(|n| parents.contains(&n.full))
                .cloned()
                .collect();
        } else if *seg == "**" {
            // 任意深度：把那批的整棵子树都收进来
            let mut wanted: Vec<String> = pool.iter().map(|n| n.full.clone()).collect();
            let mut changed = true;
            while changed {
                changed = false;
                for n in nodes {
                    if n.parent
                        .as_ref()
                        .is_some_and(|p| wanted.iter().any(|w| w == p))
                        && !wanted.contains(&n.full)
                    {
                        wanted.push(n.full.clone());
                        changed = true;
                    }
                }
            }
            pool = nodes
                .iter()
                .filter(|n| wanted.contains(&n.full))
                .cloned()
                .collect();
        } else {
            pool = nodes
                .iter()
                .filter(|n| {
                    pool.iter()
                        .any(|p| n.parent.as_deref() == Some(p.full.as_str()))
                })
                .filter(|n| glob_match(seg, &n.name))
                .cloned()
                .collect();
        }
        if last {
            current = pool.clone();
        }
    }
    current
        .into_iter()
        .filter(|n| !n.is_root || pattern == "/")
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
        let p = std::env::temp_dir().join(format!("pie-tree-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// 造一个会话目录（可选 `parent`）。
    fn session(dir: &Path, parent: Option<&str>) {
        std::fs::create_dir_all(dir).unwrap();
        let line = serde_json::json!({
            "type": "custom", "id": "e1", "timestamp": "2026-12-09T10:00:00",
            "custom_type": "runtime",
            "data": {"pid": 1, "started": 1, "mode": "resident", "prompt": "", "parent": parent}
        });
        std::fs::write(dir.join(crate::entry::FILE), format!("{line}\n")).unwrap();
    }

    #[test]
    fn stripping_children_gets_back_to_the_tree_root() {
        let s = Path::new("/w/sessions/chat-1");
        assert_eq!(root(s), s, "根会话自己就是根");
        assert_eq!(root(&s.join("children").join("a1")), s);
        assert_eq!(
            root(&s.join("children").join("a1").join("children").join("b2")),
            s,
            "孙子辈也回同一个根"
        );
    }

    #[test]
    fn names_are_joined_at_segment_boundaries() {
        assert_eq!(join(Some("chat-1/a1"), "b2"), "chat-1/a1/b2");
        assert_eq!(join(None, "c3"), "c3", "账本没记父 → 裸名");
        assert_eq!(join(Some(""), "c3"), "c3");
        assert_eq!(parent_name(Some("chat-1/a1")), Some("a1"));
        assert_eq!(parent_name(Some("chat-1")), Some("chat-1"));
        assert_eq!(parent_name(None), None);
    }

    /// 账本没记 `parent` 的老记录：`whole` 挂到根上，`walk` 保持裸名。
    #[test]
    fn orphans_hang_under_the_root_but_the_raw_scan_keeps_the_bare_name() {
        let base = tmp("orphan");
        let sessions = base.join("sessions");
        let root_dir = sessions.join("chat-1");
        session(&root_dir.join("children").join("a1"), None);
        let nodes = whole(&sessions, &root_dir);
        let names: Vec<(&str, &str)> = nodes
            .iter()
            .map(|n| (n.full.as_str(), n.parent.as_deref().unwrap_or("-")))
            .collect();
        assert_eq!(
            names,
            vec![("chat-1", "-"), ("chat-1/a1", "chat-1")],
            "整棵树里孤儿挂在根下"
        );
        let raw: Vec<String> = walk(&root_dir.join("children"))
            .into_iter()
            .map(|n| n.full)
            .collect();
        assert_eq!(raw, vec!["a1".to_string()], "裸扫只认账本（没记就是没记）");
    }

    #[test]
    fn suffix_matching_respects_segment_boundaries() {
        assert!(suffix_is("chat-1/a1", "a1"));
        assert!(suffix_is("chat-1", "chat-1"));
        assert!(!suffix_is("chat-1/db", "b"), "`b` 不该匹配 `db`");
        assert!(suffix_is("c1/a/b", "a/b"));
    }

    /// 写一条 `custom{runtime}` 的日志行（pid / parent 可指定）。
    fn runtime_line(pid: u32, parent: Option<&str>) -> String {
        serde_json::json!({
            "type": "custom", "id": "e1", "timestamp": "2026-12-09T10:00:00",
            "custom_type": "runtime",
            "data": {"pid": pid, "started": 1, "mode": "resident", "prompt": "", "parent": parent}
        })
        .to_string()
    }

    /// 最短唯一后缀：不重名取最短那段、重名退到更长的；重复的全名原样返回；
    /// `db` 与 `b` **不是**重名（比的是段边界，不是任意子串）。
    #[test]
    fn shortest_picks_the_shortest_unique_suffix() {
        let fulls: Vec<String> = [
            "chat-1/t1",
            "chat-1/t1/a",
            "chat-2/t2/a",
            "chat-1/db",
            "x/b",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            shortest(&fulls),
            vec!["t1", "t1/a", "t2/a", "db", "b"],
            "`t1/a` 与 `t2/a` 的末段 `a` 撞了，得退到两段"
        );
        let dup: Vec<String> = ["a/b", "a/b"].iter().map(|s| s.to_string()).collect();
        assert_eq!(shortest(&dup), vec!["a/b", "a/b"], "全名重了就没得更短");
    }

    /// 快照文件优先：日志里那条旧的（重启前）不算，最新那条（`.runtime`）才是真相。
    ///
    /// 这条钉住的是性能修法的**正确性**：不能为了快就去只读日志开头（重启后的 pid/started
    /// 会错成旧进程的）。
    #[test]
    fn runtime_prefers_the_snapshot_over_the_log() {
        let base = tmp("rt-marker");
        let dir = base.join("a1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::entry::FILE),
            format!("{}\n", runtime_line(111, Some("chat-1"))),
        )
        .unwrap();
        std::fs::write(
            dir.join(RUNTIME_MARKER),
            serde_json::json!({"pid": 222, "started": 7, "mode": "once", "prompt": "活儿"})
                .to_string(),
        )
        .unwrap();
        let rt = runtime(&dir).expect("快照该读得到");
        assert_eq!(rt.pid, 222, "快照赢过日志里那条旧的");
        assert_eq!(rt.started_ms, 7);
        assert_eq!(rt.what, "活儿");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 没有快照的老目录 → 退回扫日志，而且取**最后一条**（重启会再写一条），
    /// 中间夹杂的消息行（含引用那串字的）不能被当成记录。
    #[test]
    fn runtime_falls_back_to_the_last_record_in_the_log() {
        let base = tmp("rt-log");
        let dir = base.join("a1");
        std::fs::create_dir_all(&dir).unwrap();
        let chatter = serde_json::json!({
            "type": "message", "id": "m1",
            "message": {"role": "assistant", "content": "他说 \"custom_type\":\"runtime\" 不算账本"}
        });
        std::fs::write(
            dir.join(crate::entry::FILE),
            format!(
                "{}\n{chatter}\n{}\n",
                runtime_line(111, Some("chat-1")),
                runtime_line(222, Some("chat-1"))
            ),
        )
        .unwrap();
        let rt = runtime(&dir).expect("老目录也要能读出来");
        assert_eq!(rt.pid, 222, "取最后一条（重启后的新 pid）");
        assert_eq!(rt.parent.as_deref(), Some("chat-1"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
