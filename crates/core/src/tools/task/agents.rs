//! **agent 定义**：`<作用域根>/agents/<类型>.md` —— 一个 subagent 的角色（frontmatter + 正文）。
//!
//! ```markdown
//! ---
//! description = "修一条 case 到两门都过"          # 可选：只在报错列可选项时用
//! tools = ["read", "edit", "writ", "bash", "odata_case"]   # 或 "read,bash"
//! memory = false
//! compaction = false
//! timeout_seconds = 900
//! ---
//! 你是修复者。先读 `eval/vet/solution/tests.*.error.log`…
//! ```
//!
//! - **类型 = 文件名主干**（`agents/case-fixer.md` → `agent = "case-fixer"`，没有第二处真相）；
//!   文件里写 `name` 会被忽略并告警；
//! - 两个**保留键**：`description`（可选，纯说明）/ `tools`（工具装载表，不是配置项，
//!   所以只能是字符串或字符串数组）；
//! - **其余每个键都是配置覆盖**（`model` / `memory` / `compaction` / `timeout_seconds` / …），
//!   基础值是**父会话的生效配置**（继承，见 `task/spawn.rs` 的 `child_config`）；
//! - 有键名跟保留键冲突时（典型是配置里也有 `[tools.<name>]`），把覆盖写进 `[config]` 表：
//!   `[config.tools.task] _max_workers = 2` —— 顶层写 `tools.*` 只会被当成装载表，报错提示改写法；
//! - **frontmatter 就是 TOML**（不是 YAML）：与 `config.toml` 同一套语言，值有类型，
//!   嵌套表/点号键/内联数组全都原生支持 —— 所以这里没有手写解析器；
//! - **正文 = 追加到子 agent system prompt 的那一段**（`--append-system-prompt`，不替换域知识）。
//!
//! 查找：`<作用域根>/agents/<类型>.md` 优先，`<全局根>/agents/<类型>.md` 兜底 —— **按路径直取**，
//! 不扫目录（类型就是文件名，扫一遍只会把每个文件都解析一遍）。

use std::path::{Path, PathBuf};

// 保留键（都不进 `config`）：`name`（已废，写它只告警）/ `description`（可选说明）/
// `tools`（工具装载表）/ `config`（显式覆盖表）。实现就在 `load()` 里逐个摘掉 ——
// 不用一张常量表，省得两处漏改。

/// 一条 agent 定义（`load()` 的产物）。字段缺省 = 不覆盖父进程的行为。
#[derive(Debug, Clone, Default)]
pub struct AgentDef {
    /// 可选说明：**唯一用途**是“类型写错”时把可选项列全（`- 类型：说明`）
    pub description: String,
    /// 直接交给子进程 `--tools`（原样逗号串，省一次解析）——**不是**配置键，所以单独放
    pub tools: Option<String>,
    /// **任意合法配置键**的覆盖（TOML 表，点号/嵌套表都行）。基础值是父会话的生效配置。
    pub config: toml::Table,
    /// 正文：追加到 system prompt 的那一段
    pub system: String,
    /// 文件路径（**类型 = 它的文件名主干**，不另存一份名字）
    pub path: PathBuf,
}

impl AgentDef {
    /// 类型（= 文件名主干）。
    pub fn kind(&self) -> &str {
        self.path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("agent")
    }
}

/// `find` 的结果：找到了 / 没有（带“有哪些可选”与“哪些文件写坏了”）。
pub enum Lookup {
    Found(AgentDef),
    Missing {
        available: Vec<(String, String)>,
        problems: Vec<String>,
    },
}

/// 按**类型**找定义：`<root>/agents/<类型>.md` → `<global>/agents/<类型>.md`（先到先得）。
pub fn find(storage: &crate::config::Storage, kind: &str) -> Lookup {
    let mut problems = Vec::new();
    // 类型会拼成文件名，别让它跑出 agents/ 目录
    if kind.is_empty() || kind.contains(['/', '\\']) || kind.starts_with('.') {
        return Lookup::Missing {
            available: Vec::new(),
            problems: vec![format!("`{kind}` 不能当类型名（会拼成文件路径）")],
        };
    }
    for dir in [storage.root.join("agents"), storage.global.join("agents")] {
        let path = dir.join(format!("{kind}.md"));
        if !path.is_file() {
            continue;
        }
        if let Some(def) = load(&path, &mut problems) {
            return Lookup::Found(def);
        }
        // 文件在、但写坏了：继续找兜底目录，同时把问题带出去（别让“找不到”掩盖真正的错）
    }
    Lookup::Missing {
        available: available(storage),
        problems,
    }
}

/// 两个目录下都有哪些类型（只给“类型写错”的报错用；顺带收集坏文件的问题）。
fn available(storage: &crate::config::Storage) -> Vec<(String, String)> {
    let mut seen: Vec<(String, String)> = Vec::new();
    for dir in [storage.root.join("agents"), storage.global.join("agents")] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "md"))
            .collect();
        files.sort();
        for path in files {
            let kind = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            if kind.is_empty() || seen.iter().any(|(k, _)| k == &kind) {
                continue; // 同名只看作用域根那一份
            }
            let mut ignored = Vec::new();
            let description = load(&path, &mut ignored)
                .map(|def| def.description)
                .unwrap_or_default();
            seen.push((kind, description));
        }
    }
    seen
}

/// 一个文件 → 一条定义。`None` = 这个文件不算定义（没 frontmatter / 写坏了）。
pub fn load(path: &Path, problems: &mut Vec<String>) -> Option<AgentDef> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            problems.push(format!("{}: 读不出来（{e}）", path.display()));
            return None;
        }
    };
    let Some((front, body)) = split(&text) else {
        problems.push(format!(
            "{}: 没有 frontmatter（文件要以 `---` 开头的两行之间写 TOML）",
            path.display()
        ));
        return None;
    };
    let mut table: toml::Table = match toml::from_str(&front) {
        Ok(table) => table,
        Err(e) => {
            problems.push(format!(
                "{}: frontmatter 不是合法 TOML：{e}",
                path.display()
            ));
            return None;
        }
    };

    // 类型 = 文件名主干。写 `name` 只会制造“两处真相”，所以忽略 + 告警。
    let kind = path.file_stem().and_then(|s| s.to_str()).unwrap_or("agent");
    if let Some(written) = table.remove("name") {
        let shown = match written {
            toml::Value::String(text) => text,
            other => other.to_string(),
        };
        if shown != kind {
            problems.push(format!(
                "{}: `name = {shown:?}` 被忽略 —— 类型就是文件名主干（{kind:?}）；要换名字就改文件名",
                path.display()
            ));
        }
    }

    let description = match table.remove("description") {
        Some(toml::Value::String(text)) => text,
        Some(other) => {
            problems.push(format!(
                "{}: `description` 得是字符串（收到 {}）",
                path.display(),
                other.type_str()
            ));
            String::new()
        }
        None => String::new(),
    };
    let tools = match table.remove("tools") {
        None => None,
        Some(toml::Value::String(text)) => Some(text),
        Some(toml::Value::Array(items)) => {
            let names: Vec<String> = items
                .into_iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect();
            (!names.is_empty()).then(|| names.join(","))
        }
        Some(toml::Value::Table(_)) => {
            problems.push(format!(
                "{}: `tools` 是**工具装载表**（字符串或字符串数组）；要配 `[tools.<name>]` 请写成 `[config.tools.<name>]`",
                path.display()
            ));
            None
        }
        Some(other) => {
            problems.push(format!(
                "{}: `tools` 得是字符串或字符串数组（收到 {}）",
                path.display(),
                other.type_str()
            ));
            None
        }
    };

    if body.trim().is_empty() {
        problems.push(format!(
            "{}: 正文是空的（正文就是追加给它的 system prompt）",
            path.display()
        ));
    }

    // `[config]` 是**显式覆盖表**：键名跟保留键撞了（`[tools.<name>]`）就只能写在这儿。
    // 顶层剩下的键同样算覆盖；同名时**顶层优先**（短写法更常见）。
    let mut config = match table.remove("config") {
        None => toml::Table::new(),
        Some(toml::Value::Table(explicit)) => explicit,
        Some(other) => {
            problems.push(format!(
                "{}: `config` 得是表（收到 {}）",
                path.display(),
                other.type_str()
            ));
            toml::Table::new()
        }
    };
    for (key, value) in table {
        config.insert(key, value);
    }

    Some(AgentDef {
        description,
        tools,
        config,
        system: body,
        path: path.to_path_buf(),
    })
}

/// `---` … `---` → `(frontmatter 的 TOML 文本, 正文)`。没 frontmatter 返回 `None`。
fn split(text: &str) -> Option<(String, String)> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut front: Vec<&str> = Vec::new();
    let mut body: Vec<&str> = Vec::new();
    let mut closed = false;
    for line in lines {
        if closed {
            body.push(line);
        } else if line.trim() == "---" {
            closed = true;
        } else {
            front.push(line);
        }
    }
    if !closed {
        return None;
    }
    Some((
        front.join("\n"),
        body.join("\n").trim_matches('\n').to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn storage_at(dir: &Path) -> crate::config::Storage {
        let mut storage = crate::config::Storage::default();
        storage.root = dir.join("scope");
        storage.global = dir.join("global");
        storage
    }

    #[test]
    fn type_is_the_file_stem_and_a_written_name_is_ignored() {
        let dir = std::env::temp_dir().join(format!("pie-agentdef-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = write(
            &dir,
            "fixer.md",
            r#"---
description = "修一条 case"
tools = ["read", "edit", "bash"]
model = "deepseek-flash"
memory = false
name = "case-fixer"          # ← 会被忽略（类型看文件名）；注意它必须在任何 [表] 之前

[compaction]
auto = false
---
你是修复者。
第二行。
"#,
        );
        let mut problems = Vec::new();
        let def = load(&path, &mut problems).expect("该解析出来");
        assert_eq!(def.kind(), "fixer", "类型 = 文件名主干");
        assert_eq!(def.description, "修一条 case");
        assert_eq!(def.tools.as_deref(), Some("read,edit,bash"));
        assert_eq!(def.system, "你是修复者。\n第二行。");
        assert_eq!(
            def.config.get("model").and_then(|v| v.as_str()),
            Some("deepseek-flash")
        );
        assert!(def.config.get("name").is_none(), "保留键不该留在 config 里");
        assert!(
            problems.iter().any(|p| p.contains("被忽略")),
            "写 name 该告警：{problems:?}"
        );
    }

    #[test]
    fn missing_frontmatter_is_reported_not_fatal() {
        let dir = std::env::temp_dir().join(format!("pie-agentdef-nofm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = write(&dir, "plain.md", "就是一段普通 markdown\n");
        let mut problems = Vec::new();
        assert!(load(&path, &mut problems).is_none());
        assert!(
            problems.iter().any(|p| p.contains("没有 frontmatter")),
            "{problems:?}"
        );
    }

    #[test]
    fn broken_toml_is_reported_with_the_file() {
        let dir = std::env::temp_dir().join(format!("pie-agentdef-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = write(&dir, "bad.md", "---\nname = caso-fixer\n---\n正文\n");
        let mut problems = Vec::new();
        assert!(load(&path, &mut problems).is_none(), "TOML 不合法该拒绝");
        assert!(
            problems.iter().any(|p| p.contains("不是合法 TOML")),
            "{problems:?}"
        );
    }

    #[test]
    fn config_patch_is_typed_by_toml() {
        let dir = std::env::temp_dir().join(format!("pie-agentdef-patch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = write(
            &dir,
            "p.md",
            r#"---
timeout_seconds = 600
max_retries = 3
compaction.auto = false
model = "fast-1"

[config.tools.defaults.task]
_max_workers = 2
---
正文
"#,
        );
        let mut problems = Vec::new();
        let def = load(&path, &mut problems).expect("该解析出来");
        assert!(problems.is_empty(), "{problems:?}");
        let cfg: crate::config::Config = toml::Value::Table(def.config.clone())
            .try_into()
            .expect("该是合法配置");
        assert_eq!(cfg.timeout_seconds, 600.0);
        assert_eq!(cfg.max_retries, 3);
        assert_eq!(cfg.model, "fast-1");
        assert!(!cfg.compaction.expect("compaction.auto 该生效").auto);
        assert_eq!(
            cfg.tools
                .defaults
                .get("task")
                .and_then(|v| v.get("_max_workers"))
                .and_then(|v| v.as_integer()),
            Some(2)
        );
    }

    /// 作用域根优先；找不到时给“有哪些可选”（带 description）+ 坏文件的问题。
    #[test]
    fn lookups_are_by_path_and_misses_list_whats_available() {
        let base = std::env::temp_dir().join(format!("pie-agentdef-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let storage = storage_at(&base);
        write(
            &storage.root.join("agents"),
            "x.md",
            "---\ntools = \"read\"\ndescription = \"作用域版\"\n---\n作用域版正文\n",
        );
        write(
            &storage.global.join("agents"),
            "x.md",
            "---\ntools = \"bash\"\n---\n全局版正文\n",
        );
        write(&storage.global.join("agents"), "y.md", "---\n---\n正文\n");
        write(
            &storage.global.join("agents"),
            "bad.md",
            "没有 frontmatter\n",
        );

        let Lookup::Found(x) = find(&storage, "x") else {
            panic!("x 该找到");
        };
        assert_eq!(x.system, "作用域版正文", "作用域根优先");

        let Lookup::Missing { available, .. } = find(&storage, "nope") else {
            panic!("nope 该找不到");
        };
        let names: Vec<&str> = available.iter().map(|(k, _)| k.as_str()).collect();
        assert!(
            names.contains(&"x") && names.contains(&"y"),
            "{available:?}"
        );
        let x_desc = available
            .iter()
            .find(|(k, _)| k == "x")
            .map(|(_, d)| d.as_str());
        assert_eq!(x_desc, Some("作用域版"), "描述要带出来，好列可选项");

        // 类型会拼成文件名，别让它跑出目录
        assert!(matches!(
            find(&storage, "../../etc/passwd"),
            Lookup::Missing { .. }
        ));
    }
}
