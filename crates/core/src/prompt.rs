//! 分层 system prompt：按配置把 `SYSTEM.md` / `AGENTS.md` / `MEMORY.md` 逐层拼成分节。
//!
//! 从 `src/config.rs` 物理拆出来（配置 / 数据根仍分别在 [`crate::config`] / [`crate::storage`]）。
//! **外部路径不变**：`config.rs` 把这里的符号原样 re-export，`crate::config::SystemPrompt` 照样能用。
//!
//! 层级见 [`prompt_layers`]：`workspace`（项目根，`-w` 或自动找）→ cwd（CLI 独有）。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::llm::Message;
use crate::storage::PromptFile;

/// 提示词分层取文件：**workspace（项目根）→ cwd**，含两端、按路径去重。
///
/// - `workspace` 是 cwd 的祖先 → 中间的每一层都算（与 Codex「root → cwd 逐层」一致），
///   这样才能出现「根 / 子目录各自有 AGENTS.md」；
/// - `workspace` 与 cwd 无关（`-w /other`）→ 就两层：`[workspace, cwd]`，workspace 在前；
/// - 只有一个 → 一层；都没有 → 空（只剩全局记忆）。
///
/// 顺序即优先级：**越靠后越具体**。SYSTEM.md / MEMORY.md 取**最后一份存在的**（覆盖），
/// AGENTS.md **逐层叠加**（说明性文件，多层的都要看）。
pub fn prompt_layers(config: &Config) -> Vec<PathBuf> {
    let ws = config.workspace.as_deref();
    let cwd = config.cwd.as_deref();
    match (ws, cwd) {
        (Some(ws), Some(cwd)) if cwd.starts_with(ws) => {
            let mut chain: Vec<PathBuf> = cwd
                .ancestors()
                .take_while(|dir| dir.starts_with(ws))
                .map(Path::to_path_buf)
                .collect();
            chain.reverse(); // ws → … → cwd
            chain
        }
        (Some(ws), Some(cwd)) => {
            let mut out = Vec::new();
            if ws != cwd {
                out.push(ws.to_path_buf());
            }
            out.push(cwd.to_path_buf());
            out
        }
        (Some(ws), None) => vec![ws.to_path_buf()],
        (None, Some(cwd)) => vec![cwd.to_path_buf()],
        (None, None) => Vec::new(),
    }
}

/// 组装 system prompt：**分节**（`preamble` / `project_context` / `memory` / `addendum` /
/// `runtime`）拼成一个字符串写进 `messages[0]`；分节与渲染都在 [`SystemPrompt`]。
///
/// 这里只留"渲染成字符串"这个兼容入口（测试与旧调用点用）。
///
/// 层级见 [`prompt_layers`]：`workspace`（项目根，`-w` 或自动找）→ cwd（CLI 独有）。
/// 每类文件的取法**故意不一样**（在 [`SystemPrompt::build`] 里实现）：
///   - `SYSTEM.md`（角色）：取**最深**一份，整份替换基础提示（多份无法叠加，且换人设是大事）；
///   - `AGENTS.md`（说明）：**逐层叠加**，根在前、cwd 在后（多层的约定都要满足）；
///   - `MEMORY.md`（记忆）：取**最深**一份（事实清单叠几份会互相矛盾，且越深越具体）；
///   - 全局 `<数据根>/memory.md` 永远注入，排在最前（`Config::memory = false` 时整节都不要）。
pub fn build_system_prompt(config: &Config, storage: &crate::Storage) -> String {
    SystemPrompt::build(config, storage).render()
}

// ---------------------------------------------------------------- system prompt 的分节

/// 角色基提示：`SYSTEM.md`（最深一份）/ `Config::system_prompt` / 内置 `prompts/system.md`。
pub const PREAMBLE: &str = "preamble";
pub const CAPABILITIES: &str = "capabilities";
/// 项目规则：`AGENTS.md` 逐层叠加，每份带 `path`（`AGENTS.override.md` 优先）。
pub const PROJECT_CONTEXT: &str = "project_context";
/// 记忆：全局 `<数据根>/memory.md` + 项目 `MEMORY.md`（最深一份），每份带 `path`。
/// `Config::memory = false` 时**这一节不存在**（连这两个文件都不读）。
pub const MEMORY: &str = "memory";
/// `Config::append_system_prompt`（用户配置追加的那几段）。
pub const ADDENDUM: &str = "addendum";
/// 运行时状态（操作系统和 cwd）：每个回合开头按 [`runtime_state`] 重拼。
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
    pub fn build(config: &Config, storage: &crate::Storage) -> Self {
        let layers = prompt_layers(config);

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
                    .find_map(|dir| storage.system_file_at(dir))
                    .map(|f| f.text)
            })
            .unwrap_or_default();
        let base = if base.trim().is_empty() {
            include_str!("../../../prompts/system.md").to_string()
        } else {
            base
        };

        let mut sections: Vec<(String, String)> = vec![(PREAMBLE.to_string(), base)];

        // AGENTS.md：逐层叠加（根 → cwd），**每份都带 path** —— 模型才能说清"这条出自哪个文件"。
        let agents: Vec<PromptFile> = layers
            .iter()
            .filter_map(|dir| storage.agents_file_at(dir))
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
        // `Config::memory = false` → 整节跳过（连读都不读：文件可能很大，而且这就是“不要记忆”的意思）。
        let mut memories: Vec<String> = Vec::new();
        if config.memory {
            let global = storage.global_memory();
            if let Ok(text) = std::fs::read_to_string(&global)
                && !text.trim().is_empty()
            {
                memories.push(tagged_file("memory_file", &global, &text));
            }
            if let Some(memory) = layers
                .iter()
                .rev()
                .find_map(|dir| storage.project_memory_at(dir))
                .filter(|f| !f.text.trim().is_empty())
            {
                memories.push(tagged_file("memory_file", &memory.path, &memory.text));
            }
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

        sections.push((RUNTIME.to_string(), runtime_state(&config.effective_cwd())));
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
    /// 可选分节的空值表示删除，回放时与 `diff` 对应。
    pub fn set(&mut self, name: impl Into<String>, text: impl Into<String>) {
        let Self::Built(sections) = self else {
            return;
        };
        let name = name.into();
        let text = text.into();
        if matches!(
            name.as_str(),
            CAPABILITIES | PROJECT_CONTEXT | MEMORY | ADDENDUM
        ) && text.is_empty()
        {
            sections.retain(|(n, _)| n != &name);
            return;
        }
        match sections.iter_mut().find(|(n, _)| n == &name) {
            Some(slot) => slot.1 = text,
            None if name == CAPABILITIES => sections.insert(1.min(sections.len()), (name, text)),
            None => sections.push((name, text)),
        }
    }

    pub(crate) fn message(&self) -> Message {
        Message::system_with_sections(self.render(), self.sections())
    }

    /// 只记录发生变化的分节。整份覆盖会关掉后续运行时更新，即使正文相同也要记录模式切换。
    pub(crate) fn diff(&self, previous: Option<&Message>) -> Vec<Section> {
        match self {
            Self::Verbatim(text) => {
                if previous.is_some_and(|m| m.sections.is_none() && m.content_text() == *text) {
                    return vec![];
                }
                vec![Section {
                    name: PREAMBLE.into(),
                    text: text.clone(),
                }]
            }
            Self::Built(current) => {
                let old = previous
                    .and_then(|m| m.sections.as_deref())
                    .unwrap_or_default();
                let mut changes: Vec<_> = current
                    .iter()
                    .filter(|(name, text)| !old.iter().any(|s| s.name == *name && s.text == *text))
                    .map(|(name, text)| Section {
                        name: name.clone(),
                        text: text.clone(),
                    })
                    .collect();
                // 空分节表示删除，例如当前工作目录不再提供扩展工具。
                for section in old {
                    if self.get(&section.name).is_none() {
                        changes.push(Section {
                            name: section.name.clone(),
                            text: String::new(),
                        });
                    }
                }
                changes
            }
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

    /// 从系统消息的分节还原可编辑的提示词。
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
/// 会话的 cwd 会中途变化（`/cd` / `Pie::cwd`），
/// 所以每个回合开头都要重拼（幂等：内容没变就逐字相同，服务端前缀缓存不失效）。
///
/// ⚠ `cwd` 要**传进来**（会话的 `config.cwd`），别在这儿 `env::current_dir()` ——
/// 那是进程 cwd，SDK 的会话级 cwd 不写在里面（踩过：`Pie.cwd()` 之后这一节还说旧目录）。
pub fn runtime_state(cwd: &Path) -> String {
    let cwd = cwd.display();
    format!("当前工作目录：{cwd}\n操作系统：{}", std::env::consts::OS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Storage;

    #[test]
    fn removed_sections_do_not_reappear_after_replay() {
        let mut old = SystemPrompt::Built(vec![
            (PREAMBLE.into(), "base".into()),
            (CAPABILITIES.into(), "tools".into()),
            (MEMORY.into(), "notes".into()),
        ]);
        let new = SystemPrompt::Built(vec![(PREAMBLE.into(), "base".into())]);
        let patch = new.diff(Some(&old.message()));
        assert_eq!(patch.len(), 2);
        for section in patch {
            old.set(section.name, section.text);
        }
        assert_eq!(old, new);
        assert!(new.diff(Some(&old.message())).is_empty());
    }

    /// 提示词分层：`SYSTEM.md` / `MEMORY.md` 取**最深一份**（覆盖），`AGENTS.md` **逐层叠加**。
    #[test]
    fn prompt_layers_cover_roles_and_stack_agents() {
        let base = std::env::temp_dir().join(format!("pie-layers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("proj");
        let sub = root.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("SYSTEM.md"), "根人设").unwrap();
        std::fs::write(root.join("AGENTS.md"), "根约定").unwrap();
        std::fs::write(root.join("MEMORY.md"), "根记忆").unwrap();
        std::fs::write(sub.join("AGENTS.md"), "子约定").unwrap();
        std::fs::write(sub.join("MEMORY.md"), "子记忆").unwrap();
        std::fs::write(sub.join("SYSTEM.md"), "子人设").unwrap();

        let config = Config {
            workspace: Some(root.clone()),
            cwd: Some(sub.clone()),
            // 记忆默认关：这个用例比的是「分层取哪份」，得显式打开。
            memory: true,
            ..Config::default()
        };
        assert_eq!(
            prompt_layers(&config),
            vec![root.clone(), root.join("a"), sub.clone()],
            "层 = 项目根 → … → cwd（含两端）"
        );
        let text = build_system_prompt(&config, &Storage::at(base.join("data")));
        assert!(text.starts_with("子人设"), "SYSTEM.md 取最深一份：{text}");
        assert!(!text.contains("根人设"), "浅的那份不叠加");
        assert!(
            text.contains("根约定") && text.contains("子约定"),
            "AGENTS.md 逐层叠加"
        );
        assert!(
            text.contains("子记忆") && !text.contains("根记忆"),
            "MEMORY.md 覆盖"
        );

        // 只有 cwd 一层（没有项目根）→ 只按 cwd 取，**不往上看**
        std::fs::write(base.join("MEMORY.md"), "上层记忆").unwrap();
        let config = Config {
            workspace: None,
            cwd: Some(root.clone()),
            ..Config::default()
        };
        assert_eq!(prompt_layers(&config), vec![root.clone()]);
        let text = build_system_prompt(&config, &Storage::at(base.join("data")));
        assert!(
            !text.contains("上层记忆"),
            "没有项目根就不再越界往上取：{text}"
        );

        // workspace 与 cwd 无关（`-w /other`）→ 两层，workspace 在前
        let other = base.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let config = Config {
            workspace: Some(other.clone()),
            cwd: Some(sub.clone()),
            ..Config::default()
        };
        assert_eq!(prompt_layers(&config), vec![other, sub]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn seeded_global_memory_lands_in_the_system_prompt() {
        let dir = std::env::temp_dir().join(format!("pie-memory-prompt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = Storage::at(&dir);

        let config = Config {
            memory: true,
            ..Config::default()
        };
        // 按**路径**判有无：项目记忆里可能碰巧引用了「全局记忆」这几个字
        // （本仓 MEMORY.md 就写过）——拿那串当断言会自打脸。
        // 记忆块的头是 `<memory_file path="…">`（2026-11-30 分节化，最早是 `## 全局记忆（…）` + fence）。
        let marker = format!(
            "<memory_file path=\"{}\">",
            storage.global_memory().display()
        );
        let before = build_system_prompt(&config, &storage);
        assert!(!before.contains(&marker), "没文件就不拼这块");

        storage.ensure_global_memory();
        let after = build_system_prompt(&config, &storage);
        assert!(
            after.contains(&marker),
            "种子文件要进 system prompt：{after}"
        );
        assert!(after.contains("跨项目的持久记忆"), "连正文一起拼进去");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------ system prompt 的分节

    mod prompt {
        use super::super::*;
        use crate::storage::Storage;
        use std::path::Path;

        fn cfg(dir: &Path) -> Config {
            Config {
                workspace: Some(dir.to_path_buf()),
                cwd: Some(dir.to_path_buf()),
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
            let dir =
                std::env::temp_dir().join(format!("pie-prompt-render-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SYSTEM.md"), "角色").unwrap();

            let prompt = SystemPrompt::build(&cfg(&dir), &Storage::at(dir.join("data")));
            let text = prompt.render();
            assert!(
                text.starts_with("角色\n\n<runtime>"),
                "preamble 要裸：{text}"
            );
            assert!(text.contains("<runtime>\n当前工作目录："), "{text}");
            let os = std::env::consts::OS;
            assert!(
                text.contains(&format!("\n操作系统：{os}\n</runtime>")),
                "{text}"
            );
            assert!(
                !text.contains("<project_context>"),
                "没 AGENTS.md 就不该有这节"
            );
            assert!(!text.contains("<memory>"), "没记忆文件就不该有这节");
            assert!(!text.contains("<addendum>"));

            // 加一节 append → 出现在 runtime 之前（顺序 = 渲染顺序）
            let mut config = cfg(&dir);
            config.append_system_prompt = vec!["回复一律用中文".to_string()];
            let text = SystemPrompt::build(&config, &Storage::at(dir.join("data"))).render();
            let add = text.find("<addendum>").expect("有 append 就有这节");
            let run = text.find("<runtime>").expect("runtime 永远在");
            assert!(add < run, "addendum 在 runtime 之前：{text}");

            let _ = std::fs::remove_dir_all(&dir);
        }

        /// AGENTS.md 逐层叠加，**每份都带 path**；`AGENTS.override.md` 优先于 `AGENTS.md`。
        #[test]
        fn project_context_carries_paths_and_override_wins() {
            let dir =
                std::env::temp_dir().join(format!("pie-prompt-agents-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let sub = dir.join("a");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(dir.join("AGENTS.md"), "根约定").unwrap();
            std::fs::write(sub.join("AGENTS.md"), "子约定（被覆盖）").unwrap();
            std::fs::write(sub.join("AGENTS.override.md"), "子约定（覆盖版）").unwrap();

            let config = Config {
                workspace: Some(dir.clone()),
                cwd: Some(sub.clone()),
                ..Config::default()
            };
            let text = SystemPrompt::build(&config, &Storage::at(dir.join("data"))).render();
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
            let dir =
                std::env::temp_dir().join(format!("pie-prompt-memory-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let sub = dir.join("a");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(dir.join("MEMORY.md"), "根记忆").unwrap();
            std::fs::write(sub.join("MEMORY.md"), "子记忆").unwrap();

            let config = Config {
                workspace: Some(dir.clone()),
                cwd: Some(sub.clone()),
                memory: true,
                ..Config::default()
            };
            let storage = Storage::at(dir.join("data"));
            storage.ensure_global_memory();
            let text = SystemPrompt::build(&config, &storage).render();
            let global = storage.global_memory();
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

        /// `Config::memory` 默认 `false` → **整节没有**（全局与项目两份都不读），其余节照旧；
        /// 显式开 `true` 才拼。
        #[test]
        fn memory_can_be_switched_off_entirely() {
            let dir = std::env::temp_dir().join(format!("pie-prompt-nomem-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SYSTEM.md"), "角色").unwrap();
            std::fs::write(dir.join("AGENTS.md"), "根约定").unwrap();
            std::fs::write(dir.join("MEMORY.md"), "项目记忆").unwrap();

            let storage = Storage::at(dir.join("data"));
            storage.ensure_global_memory();
            let base = Config {
                workspace: Some(dir.clone()),
                ..Config::default()
            };
            assert!(!base.memory, "默认关");
            let off = SystemPrompt::build(&base, &storage);
            let names: Vec<String> = off
                .sections()
                .expect("按配置拼出来的")
                .into_iter()
                .map(|s| s.name)
                .collect();
            assert!(
                !names.iter().any(|n| n == MEMORY),
                "默认没有那一节：{names:?}"
            );
            let text = off.render();
            assert!(!text.contains("项目记忆"), "项目记忆不读：{text}");
            assert!(!text.contains("memory_file"), "全局记忆也不读：{text}");
            // 别的节照旧（这是个**只动记忆**的开关）
            assert!(text.contains("根约定"), "AGENTS.md 不受影响：{text}");
            assert!(text.starts_with("角色"), "SYSTEM.md 不受影响：{text}");

            // 打开：两份记忆都回来（各带 path）
            let on = SystemPrompt::build(
                &Config {
                    memory: true,
                    ..base.clone()
                },
                &storage,
            );
            let names: Vec<String> = on
                .sections()
                .expect("按配置拼出来的")
                .into_iter()
                .map(|s| s.name)
                .collect();
            assert!(
                names.iter().any(|n| n == MEMORY),
                "打开就有记忆那一节：{names:?}"
            );
            let text = on.render();
            assert!(
                text.contains("项目记忆") && text.contains("memory_file"),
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

            let mut prompt = SystemPrompt::build(&cfg(&dir), &Storage::at(dir.join("data")));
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
}
