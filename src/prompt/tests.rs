use super::*;
use crate::storage::Storage;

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
        storage: Storage::at(base.join("data")),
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
    let text = build_system_prompt(&config);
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
        storage: Storage::at(base.join("data")),
        workspace: None,
        cwd: Some(root.clone()),
        ..Config::default()
    };
    assert_eq!(prompt_layers(&config), vec![root.clone()]);
    let text = build_system_prompt(&config);
    assert!(
        !text.contains("上层记忆"),
        "没有项目根就不再越界往上取：{text}"
    );

    // workspace 与 cwd 无关（`-w /other`）→ 两层，workspace 在前
    let other = base.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let config = Config {
        storage: Storage::at(base.join("data")),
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
        storage: storage.clone(),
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
    let before = build_system_prompt(&config);
    assert!(!before.contains(&marker), "没文件就不拼这块");

    storage.ensure_global_memory();
    let after = build_system_prompt(&config);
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
            storage: Storage::at(dir.join("data")),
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
            cwd: Some(sub.clone()),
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
            cwd: Some(sub.clone()),
            memory: true,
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
            storage: storage.clone(),
            workspace: Some(dir.clone()),
            ..Config::default()
        };
        assert!(!base.memory, "默认关");
        let off = SystemPrompt::build(&base);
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
        let on = SystemPrompt::build(&Config {
            memory: true,
            ..base.clone()
        });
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
