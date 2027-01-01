//! `--tools <spec>` 的**字符串解析**：一句话决定这一场会话装哪些工具。
//!
//! 从 `core/mod.rs` 拆出来（那里只留门面）：解析分两步 —— `parse_spec` 把一个 spec 字符串
//! 归类成纯数据（`Spec`），`apply_spec` 再把这份意图落到注册表上。两层各自能独立测试：
//! 前者不碰注册表，后者不碰字符串。
//!
//! 工具名的合法性（[`valid_tool_name`]）也住这儿：所有外部来的名字都得先过这一道。

use serde_json::{Value, json};

use crate::tools::core::registry::{Registry, with_builtin, with_extra_tool};

/// 内置工具（`core` 那一组；`exec` 要显式点名，默认集里没有它）。
const BUILTINS: [&str; 5] = ["read", "edit", "writ", "bash", "exec"];

/// **可选工具**（不进默认集）：`task`（派生 subagent）；`--tools "task"` 点名装上。
const EXTRAS: [&str; 1] = ["task"];

/// 工具名得是 `[A-Za-z0-9_-]{1,64}`（OpenAI 兼容端点对 `function.name` 的硬要求）。
///
/// 住这儿是因为它属于**注册表的规矩**（所有外部来的名字都得先过这一道）。
/// `dynamic` 撞重名是 panic（Rust 侧的编程错误）。
pub fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 一个 spec 字符串解析出来的**意图**（纯数据，不碰注册表）。
///
/// 每个字段对应 [`apply_spec`] 里的一条路径：核心组、逐点名的工具两档（内置 / 可选）、
/// 动态工具、剩下的全是 shell 子命令白名单。
#[derive(Debug, Default, PartialEq, Eq)]
struct Spec {
    /// `core`（旧名 `builtin`）出现过 → 核心全量。
    all_core: bool,
    /// 逐点名的内置工具（去重、保序）。
    builtins: Vec<&'static str>,
    /// 逐点名的可选工具（去重、保序）。
    extras: Vec<&'static str>,
    /// 逐点名的动态工具（插件 / 扩展贡献的，去重、保序）。
    plugins: Vec<String>,
    /// 剩下的名字 = shell 子命令白名单（隐式启用受限 shell，去重、保序）。
    allow_cmds: Vec<String>,
    aliases: Vec<String>,
}

/// 解析一个（已 trim 的）spec 字符串：把每个 token 归类。
///
/// 解析优先级：组名（`core` / `builtin`）> 内置工具名 > 可选工具名 > 动态工具名
/// （`known_plugins`，即注册表里已有的那些）> shell 子命令。
fn parse_spec(spec: &str, known_plugins: &[&str]) -> Result<Spec, String> {
    let mut plan = Spec::default();
    for token in spec.split(',').map(str::trim) {
        if token.is_empty() {
            continue;
        }
        let rename = token.split_once(" as ");
        let token = if let Some((source, alias)) = rename {
            let (source, alias) = (source.trim(), alias.trim());
            if !valid_tool_name(alias)
                || source.is_empty()
                || source.contains('*')
                || matches!(source, "core" | "builtin" | "board" | "hub")
            {
                return Err(format!("无效工具别名: {token}"));
            }
            plan.aliases.push(format!("{source} as {alias}"));
            source
        } else {
            token
        };
        // `core`（旧名 `builtin`）= 核心全量。**必须按 token 处理**（不是只匹配整串），
        // 否则 `"core,task"` 里的 `core` 会被当成 shell 子命令，静默变成受限 bash。
        if token == "core" || token == "builtin" {
            if token == "builtin" {
                crate::notice::warn(
                    "[tools] `--tools \"builtin\"` 已改名为 `\"core\"`（这次仍按 core 处理；请改配置）",
                );
            }
            plan.all_core = true;
            continue;
        }
        // 两个**已删**的名字：留着就会掉进“shell 子命令白名单”那一档，静默变成受限 bash
        // （比报错更难查）。点名提醒一下，并且不当子命令。
        if token == "board" {
            crate::notice::warn(
                "[tools] `board` 已删（共享白板没人用，见 CHANGELOG 2026-12-13）；这个名字被忽略",
            );
            continue;
        }
        if token == "hub" {
            crate::notice::warn(
                "[tools] `hub` 组已删（board 没了）。协作只剩 `task`：这次按 `task` 处理，请改配置",
            );
            if !plan.extras.contains(&"task") {
                plan.extras.push("task");
            }
            continue;
        }
        if let Some(&name) = BUILTINS.iter().find(|b| **b == token) {
            if !plan.builtins.contains(&name) {
                plan.builtins.push(name);
            }
        } else if let Some(&name) = EXTRAS.iter().find(|h| **h == token) {
            if !plan.extras.contains(&name) {
                plan.extras.push(name);
            }
        } else if known_plugins.contains(&token) || token == "*" || token.contains('/') {
            if token != "*"
                && !token
                    .strip_suffix("/*")
                    .map_or_else(|| token.split('/').all(valid_tool_name), valid_tool_name)
            {
                return Err(format!("无效工具选择: {token}"));
            }
            if !plan.plugins.iter().any(|n| n == token) {
                plan.plugins.push(token.to_string());
            }
        } else if rename.is_some()
            || token.contains('*')
            || token.split_whitespace().any(|s| s == "as")
        {
            return Err(format!("无效工具选择: {token}"));
        } else if !plan.allow_cmds.iter().any(|c| c == token) {
            plan.allow_cmds.push(token.to_string());
        }
    }
    Ok(plan)
}

/// 先绑定规范名和 shell 限制，再筛选出口。宿主提供现成表时，只能收窄权限。
pub(crate) fn apply_spec(spec: &str, mut reg: Registry, install: bool) -> Result<Registry, String> {
    let mut known = reg.names();
    known.extend(reg.operations().map(|r| r.name().to_owned()));
    let Spec {
        all_core,
        builtins,
        extras,
        plugins: mut keep,
        mut allow_cmds,
        aliases,
    } = parse_spec(spec, &known.iter().map(String::as_str).collect::<Vec<_>>())?;
    if all_core {
        if allow_cmds.is_empty() {
            keep.push("core".into());
        } else {
            crate::notice::warn("[tools] core 与 shell 子命令白名单同时给出，按白名单限制");
        }
    }
    let restricted = !allow_cmds.is_empty();
    if restricted {
        let table = reg.defaults.entry("bash".into()).or_default();
        // A second selection may narrow an existing policy, never broaden it.
        if let Some(previous) = table.get("_allow_cmds") {
            let previous = previous.as_array().ok_or("无效的 bash._allow_cmds")?;
            allow_cmds.retain(|cmd| previous.iter().any(|item| item.as_str() == Some(cmd)));
        }
        table.insert(
            "_allow_cmds".into(),
            toml::Value::Array(
                allow_cmds
                    .iter()
                    .cloned()
                    .map(toml::Value::String)
                    .collect(),
            ),
        );
    }
    for name in builtins
        .into_iter()
        .chain(extras)
        .chain(restricted.then_some("bash"))
    {
        if install && reg.operation(name).is_none() {
            if let Some(other) = reg.resolve("tool", name) {
                return Err(format!("内置工具 {name} 与 {} 冲突", other.name()));
            }
            reg = if EXTRAS.contains(&name) {
                with_extra_tool(reg, name)
            } else {
                with_builtin(reg, name)
            };
        }
        keep.push(name.into());
    }
    keep.extend(aliases);
    reg.filter("tool", &keep)?;
    reg.operations.sort_by_key(|op| {
        BUILTINS
            .iter()
            .chain(&EXTRAS)
            .position(|n| *n == op.name())
            .unwrap_or(10)
    });
    if restricted {
        // description 追加白名单，让模型事先知道边界、少试错
        let allow_txt = allow_cmds.join(", ");
        if let Some(tool) = reg
            .operations
            .iter_mut()
            .find(|p| p.name() == "bash")
            .map(|op| std::sync::Arc::make_mut(&mut op.definition))
        {
            tool.description
                .push_str(&format!("\n本次运行仅允许以这些命令开头: {allow_txt}"));
        }
    }
    Ok(reg)
}

/// 按 `--tools` 说明裁剪**已注册的工具集**（无 spec 保留全量，空串禁用工具）。
///
/// 解析优先级：内置工具名 > 动态工具名（bin tool / wasm 扩展贡献的）> shell 子命令。
///   - 名字 ∈ 内置（read/edit/writ/bash/exec）→ 启用该工具；
///   - 名字 ∈ `registry` 里动态注册的工具 → 启用它；
///   - 其他名字 → 收集成 shell 允许的子命令白名单，并隐式启用**受限 shell**；
///   - 未显式列 shell 且没有任何非内置名 → shell 工具禁用。
///
/// 示例：`"read"` → 仅 read；`"read,bash"` → read + 不限子命令的 bash；
/// `"read,ls,grep"` → read + 只允许 ls/grep 的受限 bash（当 `ls`/`grep` 不是已注册的
/// 动态工具时）；`"ls,grep"` → 仅受限 bash。
///
/// **空与不给是两回事**（2026-11-29 改，之前 `""` 也走全量，反直觉）：
///
/// - `None`（CLI 不带 `--tools`）→ 原样返回 = **全量**；
/// - `Some("")`（显式空串）→ **一个工具都没有**（`Registry::empty`）；
/// - `Some("core")` → 显式全量（核心 + 已加载的动态工具）—— 简称，避免把四个名字抄一遍。
///   注意「全量」= [`Registry::builtins`] 默认集（`read`/`edit`/`writ`/`bash`，**不含 `exec`**）+ 动态工具；想要 `exec` 得点名，旧名 `"builtin"` 仍认（warn，等同 `core`）。
///
/// **`task`（派生 subagent）默认不装**（不是每个会话都要协作能力）：
/// `"core,task"` 点名才装。旧名字：`hub`（组）与 `board`（白板）**已删**——
/// 还写着它们的配置会收到一条 warn（`hub` 按 `task` 处理），不会静默变成 shell 子命令。
///
/// 传进来的 `registry` 是**全量**（内置 + 动态工具）：「一个非内置名字是工具还是 shell 子命令」
/// 得先知道工具都叫什么。
pub fn tools_from_spec(spec: Option<&str>, registry: Registry) -> Result<Registry, String> {
    match spec {
        Some(spec) => apply_spec(spec, registry, true),
        None => Ok(registry),
    }
}

/// 配置里 `expose.tools` 的**未知 token**（拼错的工具名）。
///
/// `--tools` 的语法里，不认识的名字 = shell 子命令白名单（隐式启用受限 bash）—— 那是交互
/// 写命令行时的本意；可配置却是**静态**的：`["core","tsak"]` 静默变成「只有受限 bash、只许
/// tsak」没人查得出来。这里只把「谁都不认识」的捞出来，告警与否交给调用方。
///
/// 认得的：组名（`core` / 旧名 `builtin`；`hub` / `board` 是已删名字，有自己的 warn）、
/// 内置五件、可选工具（`task`）、注册表里已有的动态工具名。
pub fn unknown_spec_tokens(tokens: &[String], registry: &Registry) -> Vec<String> {
    let names = registry.names();
    let plugins: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| !BUILTINS.contains(n) && !EXTRAS.contains(n))
        .collect();
    let mut out: Vec<String> = Vec::new();
    for token in tokens.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
        let token = token.split_once(" as ").map_or(token, |p| p.0);
        let known = registry.operation(token).is_some()
            || token.ends_with("/*")
            || token == "core"
            || token == "builtin"
            || token == "hub"
            || token == "board"
            || BUILTINS.contains(&token)
            || EXTRAS.contains(&token)
            || plugins.contains(&token);
        if !known && !out.iter().any(|seen| seen == token) {
            out.push(token.to_string());
        }
    }
    out
}

pub(crate) fn toml_to_json(v: &toml::Value) -> Value {
    match v {
        toml::Value::Integer(i) => json!(i),
        toml::Value::Float(f) => json!(f),
        toml::Value::String(s) => json!(s),
        toml::Value::Boolean(b) => json!(b),
        toml::Value::Array(items) => Value::Array(items.iter().map(toml_to_json).collect()),
        other => json!(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::core::{CallFn, Ctx, Output};
    use std::collections::HashMap;
    use std::sync::Arc;

    fn builtin() -> Registry {
        Registry::builtins(HashMap::new())
    }

    #[test]
    fn tool_names_must_match_api_rules() {
        assert!(valid_tool_name("echo"));
        assert!(valid_tool_name("word_count-2"));
        assert!(!valid_tool_name(""));
        assert!(!valid_tool_name("有中文"));
        assert!(!valid_tool_name("a.b"));
        assert!(!valid_tool_name(&"x".repeat(65)));
    }

    /// 解析那一步只看字符串与「已知的动态工具名」：分组、去重、空 token 跳过都在这里定，
    /// 与注册表无关（`apply_spec` 才碰注册表）。
    #[test]
    fn parse_spec_classifies_each_token() {
        // 组名 / 内置 / 可选工具 / 动态工具 / 剩下的当 shell 子命令
        assert_eq!(
            parse_spec("core,task,read,word_count,echo", &["word_count"]).unwrap(),
            Spec {
                all_core: true,
                builtins: vec!["read"],
                extras: vec!["task"],
                plugins: vec!["word_count".to_string()],
                allow_cmds: vec!["echo".to_string()],
                aliases: vec![],
            }
        );

        // 已删的名字**不当子命令**：`hub` 按 `task` 处理，`board` 直接丢掉（两边都打 warn）
        let legacy = parse_spec("core,hub,board", &[]).unwrap();
        assert!(legacy.all_core);
        assert_eq!(legacy.extras, vec!["task"]);
        assert!(legacy.allow_cmds.is_empty(), "{legacy:?}");

        // 重复的名字去重、空 token（多余逗号 / 空白）跳过；token 周围的空白照样 trim
        assert_eq!(
            parse_spec(" read , ,read,echo,echo ,", &[]).unwrap(),
            Spec {
                builtins: vec!["read"],
                allow_cmds: vec!["echo".to_string()],
                ..Spec::default()
            }
        );

        // 没在名单里的「工具名」= shell 子命令；在名单里的才算动态工具
        assert_eq!(
            parse_spec("ls", &["word_count"]).unwrap().allow_cmds,
            vec!["ls".to_string()]
        );
        assert_eq!(
            parse_spec("word_count", &["word_count"]).unwrap().plugins,
            vec!["word_count".to_string()]
        );
    }

    #[test]
    fn tools_from_spec_selects_and_restricts() {
        // 无 spec → 默认全量（四件；`exec` 不在默认集里）
        let all = tools_from_spec(None, builtin()).unwrap();
        let mut names = all.names();
        names.sort();
        assert_eq!(names, vec!["bash", "edit", "read", "writ"]);

        // 显式空串 → **一个工具都没有**（与「不给」区分开）
        let reg = builtin()
            .owner("read", "group")
            .extension_note("ext", std::sync::Arc::new(|_| Some("always".into())));
        let none = tools_from_spec(Some(""), reg).unwrap();
        assert_eq!(none.owners()["read"], "group");
        assert!(
            none.capabilities(std::path::Path::new("."), &crate::State::default())
                .contains("always")
        );
        assert!(none.names().is_empty(), "{:?}", none.names());
        let none = tools_from_spec(Some("   "), builtin()).unwrap();
        assert!(none.names().is_empty(), "空白也算空");

        // `core` → 全量（简称，省得抄四个名字）
        let core_only = tools_from_spec(Some("core"), builtin()).unwrap();
        let mut names = core_only.names();
        names.sort();
        assert_eq!(names, vec!["bash", "edit", "read", "writ"]);

        // 旧名 `builtin` 仍等价（兼容；会打一条 warn）
        let legacy = tools_from_spec(Some("builtin"), builtin()).unwrap();
        let mut legacy_names = legacy.names();
        legacy_names.sort();
        assert_eq!(legacy_names, names, "旧名 builtin 该与 core 等价");

        // `task` 是点名才装的可选工具（不含核心四件）
        let task_only = tools_from_spec(Some("task"), builtin()).unwrap();
        assert_eq!(task_only.names(), vec!["task"]);

        // 旧名 `hub` = `task`（board 已删；会打一条 warn）
        let legacy_hub = tools_from_spec(Some("hub"), builtin()).unwrap();
        assert_eq!(legacy_hub.names(), vec!["task"]);

        // `core,task` = 全部
        let both = tools_from_spec(Some("core,task"), builtin()).unwrap();
        let mut both_names = both.names();
        both_names.sort();
        assert_eq!(
            both_names,
            vec!["bash", "edit", "read", "task", "writ"],
            "core + task 该是五个"
        );

        // `core` 可以跟可选工具混写：**不能**退化成“只允许 core 命令的受限 bash”。
        let mixed = tools_from_spec(Some("core,task"), builtin()).unwrap();
        let mut mixed_names = mixed.names();
        mixed_names.sort();
        assert_eq!(
            mixed_names,
            vec!["bash", "edit", "read", "task", "writ"],
            "core,task = 全量 + task"
        );

        // 五个全列（含 exec）→ **不能短路回全量**（全量没有 exec），得走重建把它装回去。
        let reg = tools_from_spec(Some("read,edit,writ,bash,exec"), builtin()).unwrap();
        assert_eq!(reg.names(), vec!["read", "edit", "writ", "bash", "exec"]);

        // 只点名 exec → 也能装上（默认集里没有它）
        let reg = tools_from_spec(Some("exec"), builtin()).unwrap();
        assert_eq!(reg.names(), vec!["exec"]);

        // 只列老四件 → 不给 exec（没列就不给）
        let reg = tools_from_spec(Some("read,edit,writ,bash"), builtin()).unwrap();
        assert_eq!(reg.names(), vec!["read", "edit", "writ", "bash"]);

        // `core,exec`：组名 + 逐点名 —— exec **不能被静默丢掉**（回归：以前 `all_core` 那支直接
        // `return registry`，而全量里没有 exec）。
        let reg = tools_from_spec(Some("core,exec"), builtin()).unwrap();
        assert!(
            reg.get("exec").is_some(),
            "`core,exec` 得真装上 exec：{:?}",
            reg.names()
        );
        assert!(
            reg.get("bash").is_some(),
            "core 那四件照旧：{:?}",
            reg.names()
        );

        // 仅 read → shell 禁用
        let reg = tools_from_spec(Some("read"), builtin()).unwrap();
        assert_eq!(reg.names(), vec!["read"]);

        // 非内置名 → 隐式启用受限 shell；description 追加白名单；私有参数仍不进 schema
        let reg = tools_from_spec(Some("read, echo ,echo"), builtin()).unwrap();
        assert_eq!(reg.names(), vec!["read", "bash"]);
        let shell = reg
            .specs()
            .into_iter()
            .find(|s| s["function"]["name"] == "bash")
            .expect("有 shell");
        let desc = shell["function"]["description"].as_str().unwrap();
        assert!(
            desc.contains("本次运行仅允许以这些命令开头: echo"),
            "{desc}"
        );
        assert!(
            shell["function"]["parameters"]["properties"]
                .get("_allow_cmds")
                .is_none()
        );
    }

    /// 配置里 `expose.tools` 的未知 token：认识的名字不报，认不出的挤出来（按出现顺序、去重）。
    /// `--tools` 的语法会把不认识的名字当成 shell 子命令白名单 —— 配置里拼错就是静默变受限。
    #[test]
    fn unknown_spec_tokens_flags_typos_only() {
        let call: CallFn = Arc::new(|_, _| Box::pin(async { Ok(Output::text("ok")) }));
        let reg = builtin().dynamic(
            "word_count",
            "数词",
            json!({"type": "object", "properties": {}}),
            call,
        );
        // 组名 / 内置 / 可选 / 动态工具都算认识（老名 hub / board 有自己的 warn，不归这里）
        let all_known = vec![
            "core",
            "builtin",
            "hub",
            "board",
            "read",
            "edit",
            "writ",
            "bash",
            "exec",
            "task",
            "word_count",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        assert!(unknown_spec_tokens(&all_known, &reg).is_empty());

        let tokens = vec!["core", "tsak", " tsak ", "", "ls", "ls"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            unknown_spec_tokens(&tokens, &reg),
            vec!["tsak".to_string(), "ls".to_string()],
            "拼错的名字（含会掉进 shell 白名单的）按出现顺序去重报出来"
        );
    }

    /// 非内置名先跟已注册的插件工具对：对上 = 放行该工具（**不进** shell 白名单），对不上 = shell 子命令。
    #[test]
    fn tools_from_spec_matches_python_tools_before_shell() {
        let call: CallFn = Arc::new(|_, _| Box::pin(async { Ok(Output::text("ok")) }));
        let seed = builtin().dynamic(
            "word_count",
            "数词",
            json!({"type": "object", "properties": {}}),
            call,
        );
        let reg = tools_from_spec(Some("read,word_count,ls"), seed).unwrap();
        assert_eq!(reg.names(), vec!["read", "bash", "word_count"]);
        // `word_count` 是工具、不是子命令 → 白名单里只有 ls
        let shell = reg
            .specs()
            .into_iter()
            .find(|s| s["function"]["name"] == "bash")
            .expect("有 shell");
        let desc = shell["function"]["description"].as_str().unwrap();
        assert!(desc.contains("本次运行仅允许以这些命令开头: ls"), "{desc}");
    }

    #[tokio::test]
    async fn restricted_shell_rejects_commands_outside_allowlist() {
        for spec in [
            "bash,git",
            "bash,git,read as doc",
            "core,git,memory/*",
            "git,bash as shell",
            "read as doc,git,bash",
            "*,git",
        ] {
            let reg = tools_from_spec(Some(spec), builtin()).unwrap();
            let alias = reg.operation("bash").unwrap().alias("tool").unwrap();
            for args in [
                json!({"command":"echo pie-probe"}),
                json!({"command":"echo pie-probe","_allow_cmds":["echo"]}),
            ] {
                let err = reg
                    .dispatch(&alias, &args, Ctx::default())
                    .await
                    .unwrap_err();
                assert!(
                    err.0.contains("本次仅允许以这些命令开头: git"),
                    "{spec}: {err}"
                );
            }
        }
        assert!(tools_from_spec(Some("git,bash as read,read"), builtin()).is_err());
        let reg = tools_from_spec(Some("echo,bash as shell,read as doc"), builtin()).unwrap();
        assert_eq!(
            reg.dispatch("shell", &json!({"command":"echo hi"}), Ctx::default())
                .await
                .unwrap()
                .body()
                .trim(),
            "hi"
        );
        let reg = tools_from_spec(Some("echo"), builtin()).unwrap();
        assert_eq!(reg.names(), vec!["bash"]);
        // 白名单内 → 正常执行
        let out = reg
            .dispatch("bash", &json!({"command": "echo hi"}), Ctx::default())
            .await
            .unwrap();
        assert!(out.to_text().contains("hi"), "{out}");
        // 白名单外（含空命令）→ 直接回给模型，不启动进程
        let e = reg
            .dispatch(
                "bash",
                &json!({"command": "rm -rf /tmp/nope"}),
                Ctx::default(),
            )
            .await
            .unwrap_err();
        assert!(e.0.contains("本次仅允许以这些命令开头: echo"), "{e}");
        assert!(e.0.contains("收到: rm"), "{e}");
        let e = reg
            .dispatch("bash", &json!({"command": "  "}), Ctx::default())
            .await
            .unwrap_err();
        assert!(e.0.contains("收到: (空命令)"), "{e}");
    }
}
