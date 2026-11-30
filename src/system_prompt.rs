//! system prompt 的组装：**具名分节**，渲染成一个字符串写进 `messages[0]`。
//!
//! 为什么分节（而不是拼一个字符串）：运行中唯一会变的是 `runtime` 那一节（cwd）。分节之后
//! 「换一节」是 `set(RUNTIME, ..)`，不再靠 `rfind("## 运行时状态")` 这种字符串锚点 —— 那种写法
//! 要求每一节都"别插到中间"，是约定而不是保证。
//!
//! 渲染形状（照 pi 的做法）：`preamble` 裸文本，其余 `<name>…</name>`；空节整节省略。
//!
//! 分工（与 pi 的差别都在"日志"那一层）：
//! - `Config::system_prompt` 替换 **preamble**（会话级覆盖见 `Session` 的 verbatim）；
//! - `chat(messages)` 开头的 system 是 [`SystemPrompt::verbatim`]：**整份照抄**，不加任何 tag。

use crate::config::{Config, PromptFile};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// 角色基提示：`SYSTEM.md`（最深一份）/ `Config::system_prompt` / 内置 `prompts/system.md`。
pub const PREAMBLE: &str = "preamble";
/// 项目规则：`AGENTS.md` 逐层叠加，每份带 `path`（`AGENTS.override.md` 优先）。
pub const PROJECT_CONTEXT: &str = "project_context";
/// 记忆：全局 `<数据根>/memory.md` + 项目 `MEMORY.md`（最深一份），每份带 `path`。
pub const MEMORY: &str = "memory";
/// `Config::append_system_prompt`（用户配置追加的那几段）。
pub const ADDENDUM: &str = "addendum";
/// 运行时状态（现在只有 cwd）：每个回合开头按 [`runtime_state`] 重拼。
pub const RUNTIME: &str = "runtime";

/// 一节 prompt（落盘用；`name` 就是上面的常量）。
///
/// 为什么是"数组"而不是 pi 那种 JSON object：对象要靠 `preserve_order` 才能保证渲染顺序，
/// 而顺序是**语义**（`preamble` 必须在最前）。数组把顺序写进类型，不依赖 serde 特性。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Section {
    pub name: String,
    pub text: String,
}

/// 一份 system prompt：要么是按配置分层拼出来的分节，要么是调用方给的整份文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemPrompt {
    Built(Vec<(String, String)>),
    /// `chat(messages)` 开头的 system：**整份照抄**（无 tag、无 runtime 节，一个字都不加）。
    Verbatim(String),
}

impl SystemPrompt {
    /// 按当前配置组装（建会话 / `-r` / `/clear` / `/cd` 都走这里）。
    pub fn build(config: &Config) -> Self {
        let layers = crate::config::prompt_layers(config);

        // 基础提示：显式给的 > 分层里最深一份 `SYSTEM.md` > 内置兜底（编译期嵌入 →
        // 仓库根没有 `SYSTEM.md` 时也能单文件跑；本仓根就没有那个文件）。
        let base = config
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                layers
                    .iter()
                    .rev()
                    .find_map(|dir| config.storage.system_file_at(dir))
                    .map(|f| f.text)
            })
            .unwrap_or_default();
        let base = if base.trim().is_empty() {
            include_str!("../prompts/system.md").to_string()
        } else {
            base
        };

        let mut sections: Vec<(String, String)> = vec![(PREAMBLE.to_string(), base)];

        // AGENTS.md：逐层叠加（根 → cwd），**每份都带 path** —— 模型才能说清"这条出自哪个文件"。
        let agents: Vec<PromptFile> = layers
            .iter()
            .filter_map(|dir| config.storage.agents_file_at(dir))
            .filter(|f| !f.text.trim().is_empty())
            .collect();
        if !agents.is_empty() {
            sections.push((
                PROJECT_CONTEXT.to_string(),
                agents
                    .iter()
                    .map(|f| tagged_file("project_instructions", &f.path, &f.text))
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            ));
        }

        // 记忆：全局那份永远在前，项目 `MEMORY.md` 取最深一份（叠几份会互相矛盾）。
        let mut memories: Vec<String> = Vec::new();
        let global = config.storage.global_memory();
        if let Ok(text) = std::fs::read_to_string(&global)
            && !text.trim().is_empty()
        {
            memories.push(tagged_file("memory_file", &global, &text));
        }
        if let Some(memory) = layers
            .iter()
            .rev()
            .find_map(|dir| config.storage.project_memory_at(dir))
            .filter(|f| !f.text.trim().is_empty())
        {
            memories.push(tagged_file("memory_file", &memory.path, &memory.text));
        }
        if !memories.is_empty() {
            sections.push((MEMORY.to_string(), memories.join("\n\n")));
        }

        let addendum = config
            .append_system_prompt
            .iter()
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n");
        if !addendum.is_empty() {
            sections.push((ADDENDUM.to_string(), addendum));
        }

        sections.push((RUNTIME.to_string(), runtime_state()));
        Self::Built(sections)
    }

    /// 整份照抄（`chat(messages)` 开头的 `system`）。
    pub fn verbatim(text: impl Into<String>) -> Self {
        Self::Verbatim(text.into())
    }

    /// 是不是"整份照抄"那一档 —— 是的话**不要**再去碰 `runtime` 节 / 重建。
    pub fn is_verbatim(&self) -> bool {
        matches!(self, Self::Verbatim(_))
    }

    /// 读一节（`verbatim` 时只有 `preamble` 有内容）。
    pub fn get(&self, name: &str) -> Option<&str> {
        match self {
            Self::Verbatim(text) => (name == PREAMBLE).then_some(text.as_str()),
            Self::Built(sections) => sections
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, text)| text.as_str()),
        }
    }

    /// 换一节：有就替换，没有就追加（`verbatim` 时**什么都不做**，整份照抄的语义不能被改写）。
    ///
    /// `name` 收 `Into<String>`：回放日志里的 **section patch** 时名子是 `String`（见 `Entry::System`）。
    pub fn set(&mut self, name: impl Into<String>, text: impl Into<String>) {
        let Self::Built(sections) = self else {
            return;
        };
        let name = name.into();
        let text = text.into();
        match sections.iter_mut().find(|(n, _)| n == &name) {
            Some(slot) => slot.1 = text,
            None => sections.push((name, text)),
        }
    }

    /// 分节快照（落盘 / 诊断用）。
    ///
    /// `Verbatim` → `None`：整份照抄没有"节"的概念（与 pi 的 `forceSystemPrompt` 一致 ——
    /// 它住在 `content` 里，`sections` 为空）。
    pub fn sections(&self) -> Option<Vec<Section>> {
        match self {
            Self::Verbatim(_) => None,
            Self::Built(sections) => Some(
                sections
                    .iter()
                    .map(|(name, text)| Section {
                        name: name.clone(),
                        text: text.clone(),
                    })
                    .collect(),
            ),
        }
    }

    /// 从落盘的分节还原（`Entry::System` 的重放走这条）。
    pub fn from_sections(sections: Vec<Section>) -> Self {
        Self::Built(
            sections
                .into_iter()
                .map(|s| (s.name, s.text))
                .collect::<Vec<_>>(),
        )
    }

    /// 渲染成写进 `messages[0]` 的那个字符串。
    pub fn render(&self) -> String {
        match self {
            Self::Verbatim(text) => text.clone(),
            Self::Built(sections) => sections
                .iter()
                .filter(|(_, text)| !text.trim().is_empty())
                .map(|(name, text)| {
                    if name == PREAMBLE {
                        text.trim_end().to_string()
                    } else {
                        format!("<{name}>\n{}\n</{name}>", text.trim_end())
                    }
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        }
    }
}

/// 一份带 `path` 前缀的文本：`<tag path="…">\n正文\n</tag>`。
fn tagged_file(tag: &str, path: &Path, text: &str) -> String {
    format!(
        "<{tag} path=\"{}\">\n{}\n</{tag}>",
        path.display(),
        text.trim_end()
    )
}

/// 运行时状态节的内容（**只是内容**，包不包 tag 由 [`SystemPrompt::render`] 决定）。
///
/// 只有 cwd：`read` / `edit` / `bash` 的相对路径都相对它，而它会中途变化（`/cd`），
/// 所以每个回合开头都要重拼（幂等：内容没变就逐字相同，服务端前缀缓存不失效）。
pub fn runtime_state() -> String {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "?".to_string());
    format!(
        "当前工作目录：{cwd}\n（`read` / `edit` / `bash` 的相对路径都相对它；它可能中途变化，别假设整段对话里不变。）"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Storage;

    fn cfg(dir: &Path) -> Config {
        Config {
            storage: Storage::at(dir.join("data")),
            workspace: Some(dir.to_path_buf()),
            prompt_cwd: Some(dir.to_path_buf()),
            ..Config::default()
        }
    }

    /// `chat(messages)` 的整份覆盖：一个字都不加（没有 tag、没有 runtime）。
    #[test]
    fn verbatim_renders_as_is() {
        let mut prompt = SystemPrompt::verbatim("你是严格的评审");
        assert_eq!(prompt.render(), "你是严格的评审");
        assert!(prompt.is_verbatim());
        // 改不动（整份照抄的语义不能被 `set` 破坏）
        prompt.set(RUNTIME, "当前工作目录：/x");
        assert_eq!(prompt.render(), "你是严格的评审");
        assert_eq!(prompt.get(PREAMBLE), Some("你是严格的评审"));
        assert_eq!(prompt.get(RUNTIME), None);
    }

    /// 分节渲染：`preamble` 裸文本，其余包标签；空节整节省略。
    #[test]
    fn built_sections_render_with_tags_and_skip_empty() {
        let dir = std::env::temp_dir().join(format!("pie-prompt-render-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SYSTEM.md"), "角色").unwrap();

        let prompt = SystemPrompt::build(&cfg(&dir));
        let text = prompt.render();
        assert!(
            text.starts_with("角色\n\n<runtime>"),
            "preamble 要裸：{text}"
        );
        assert!(text.contains("<runtime>\n当前工作目录："), "{text}");
        assert!(
            !text.contains("<project_context>"),
            "没 AGENTS.md 就不该有这节"
        );
        assert!(!text.contains("<memory>"), "没记忆文件就不该有这节");
        assert!(text.contains("<addendum>") == false);

        // 加一节 append → 出现在 runtime 之前（顺序 = 渲染顺序）
        let mut config = cfg(&dir);
        config.append_system_prompt = vec!["回复一律用中文".to_string()];
        let text = SystemPrompt::build(&config).render();
        let add = text.find("<addendum>").expect("有 append 就有这节");
        let run = text.find("<runtime>").expect("runtime 永远在");
        assert!(add < run, "addendum 在 runtime 之前：{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AGENTS.md 逐层叠加，**每份都带 path**；`AGENTS.override.md` 优先于 `AGENTS.md`。
    #[test]
    fn project_context_carries_paths_and_override_wins() {
        let dir = std::env::temp_dir().join(format!("pie-prompt-agents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("a");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "根约定").unwrap();
        std::fs::write(sub.join("AGENTS.md"), "子约定（被覆盖）").unwrap();
        std::fs::write(sub.join("AGENTS.override.md"), "子约定（覆盖版）").unwrap();

        let config = Config {
            storage: Storage::at(dir.join("data")),
            workspace: Some(dir.clone()),
            prompt_cwd: Some(sub.clone()),
            ..Config::default()
        };
        let text = SystemPrompt::build(&config).render();
        assert!(
            text.contains(&format!(
                "<project_instructions path=\"{}\">\n根约定\n",
                dir.join("AGENTS.md").display()
            )),
            "根那份带 path：{text}"
        );
        assert!(text.contains("子约定（覆盖版）"), "{text}");
        assert!(!text.contains("子约定（被覆盖）"), "override 优先：{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 记忆两份（全局 + 项目）都带 path；项目那份取最深一层（不叠）。
    #[test]
    fn memory_files_carry_paths_and_project_takes_deepest() {
        let dir = std::env::temp_dir().join(format!("pie-prompt-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("a");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("MEMORY.md"), "根记忆").unwrap();
        std::fs::write(sub.join("MEMORY.md"), "子记忆").unwrap();

        let config = Config {
            storage: Storage::at(dir.join("data")),
            workspace: Some(dir.clone()),
            prompt_cwd: Some(sub.clone()),
            ..Config::default()
        };
        config.storage.ensure_global_memory();
        let text = SystemPrompt::build(&config).render();
        let global = config.storage.global_memory();
        assert!(
            text.contains(&format!("<memory_file path=\"{}\">", global.display())),
            "全局记忆要带 path：{text}"
        );
        assert!(
            text.contains("子记忆") && !text.contains("根记忆"),
            "{text}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `set(RUNTIME, ..)` 只换那一节，其余逐字不动（`refresh_runtime_state` 靠它）。
    #[test]
    fn setting_runtime_leaves_other_sections_untouched() {
        let dir = std::env::temp_dir().join(format!("pie-prompt-set-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SYSTEM.md"), "角色").unwrap();

        let mut prompt = SystemPrompt::build(&cfg(&dir));
        let before = prompt.render();
        prompt.set(RUNTIME, "当前工作目录：/别处");
        let after = prompt.render();
        assert!(after.contains("/别处"));
        assert!(after.starts_with("角色\n\n<runtime>"), "{after}");
        assert_ne!(before, after);
        // 幂等：再设同一个值 → 逐字相同（服务端前缀缓存不失效）
        prompt.set(RUNTIME, "当前工作目录：/别处");
        assert_eq!(prompt.render(), after);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
