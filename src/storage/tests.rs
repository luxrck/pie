use super::*;
use crate::config::{Config, cwd_guard, env_api_key, env_base_url};
use crate::sync::LockExt;

/// 数据根目录：`PIE_HOME`（非空）→ `<cwd>/.pie`（存在才算）→ `<home>/.pie`。
///
/// 只测「问环境」那两档：`<cwd>/.pie` 那档要改进程 cwd（会污染并行跑的用例），
/// 而给 `pie_dir` 开注入参数是为了测试拆代码（不干）——那几行直接读代码。
#[test]
fn pie_dir_prefers_env_then_home() {
    let _g = ENV_LOCK.lock_ok();
    let old_dir = std::env::var_os("PIE_HOME");
    let old_home = std::env::var_os("HOME");

    // 1) `PIE_HOME` 非空 → 直接用它（本地就算有 `.pie` 也不看）
    set_env("PIE_HOME", "/tmp/pie-from-env");
    assert_eq!(pie_dir(), PathBuf::from("/tmp/pie-from-env"));

    // 2) 空串 / 全空白 = 没设 → 往下走；cwd 没有 `.pie` 时就是 `$HOME/.pie`
    set_env("HOME", "/tmp/pie-home-stub");
    let cwd_has_pie = std::env::current_dir()
        .map(|d| d.join(".pie").is_dir())
        .unwrap_or(false);
    for blank in ["", "   "] {
        set_env("PIE_HOME", blank);
        if !cwd_has_pie {
            assert_eq!(
                pie_dir(),
                PathBuf::from("/tmp/pie-home-stub/.pie"),
                "`PIE_HOME={blank:?}` 不是个能用的路径 → 当没设"
            );
        }
    }

    match old_dir {
        Some(v) => set_env("PIE_HOME", v),
        None => unset_env("PIE_HOME"),
    }
    match old_home {
        Some(v) => set_env("HOME", v),
        None => unset_env("HOME"),
    }
}

/// 作用域根：有 workspace 就 `<ws>/.pie`（不看 cwd）；否则 `<cwd>/.pie`（存在才算）；否则全局。
#[test]
fn scope_root_prefers_workspace_then_existing_cwd_pie() {
    let _g = ENV_LOCK.lock_ok(); // cwd 与 env 共用一个锁
    let old = std::env::var_os("PIE_HOME");
    unset_env("PIE_HOME");
    let saved = std::env::current_dir().unwrap();
    // macOS 的 `/var` 是 `/private/var` 的软链：`current_dir()` 拿的是规范化后的路径，
    // 期望值也要用规范化的 base（否则比的是同一个目录的两个拼法）
    let tmp = std::env::temp_dir();
    let base = tmp
        .canonicalize()
        .unwrap_or(tmp)
        .join(format!("pie-scope-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (ws, plain) = (base.join("ws"), base.join("plain"));
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::create_dir_all(plain.join(".pie")).unwrap();
    let global = base.join("global");

    // 在 workspace 里（哪怕是它的子目录）→ `<ws>/.pie`
    let nested = ws.join("a").join("b");
    std::fs::create_dir_all(&nested).unwrap();
    std::env::set_current_dir(&nested).unwrap();
    assert_eq!(scope_dir(&global, Some(&ws)), ws.join(".pie"));
    assert_eq!(
        scope_dir(&global, None),
        global.clone(),
        "没有 workspace 信息时只看 cwd/.pie（这里 cwd 是 ws 子目录，没有 .pie）"
    );

    // 普通目录、`<cwd>/.pie` 在 → 用它
    std::env::set_current_dir(&plain).unwrap();
    assert_eq!(scope_dir(&global, None), plain.join(".pie"));

    // 普通目录、没有 `.pie` → 全局根
    let bare = base.join("bare");
    std::fs::create_dir_all(&bare).unwrap();
    std::env::set_current_dir(&bare).unwrap();
    assert_eq!(scope_dir(&global, None), global);

    // `PIE_HOME` 给了 → 单根
    set_env("PIE_HOME", "/tmp/pie-home-stub");
    assert_eq!(
        scope_dir(Path::new("/tmp/pie-home-stub"), Some(&ws)),
        PathBuf::from("/tmp/pie-home-stub")
    );

    std::env::set_current_dir(saved).unwrap();
    match old {
        Some(v) => set_env("PIE_HOME", v),
        None => unset_env("PIE_HOME"),
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// `-s <名字>`：**先找到先用**（作用域根 → 全局根），不新建同名空会话。
#[test]
fn find_session_dir_prefers_scope_then_global() {
    let base = std::env::temp_dir().join(format!("pie-find-session-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (scope, global) = (base.join("scope"), base.join("global"));
    std::fs::create_dir_all(scope.join("sessions").join("both")).unwrap();
    std::fs::create_dir_all(scope.join("sessions").join("in-scope")).unwrap();
    std::fs::create_dir_all(global.join("sessions").join("both")).unwrap();
    std::fs::create_dir_all(global.join("sessions").join("in-global")).unwrap();
    let st = Storage::at_split(&scope, &global);

    // 两边都有 → 作用域根赢
    assert_eq!(
        find_session_dir(&st, "both"),
        Some(scope.join("sessions").join("both"))
    );
    // 只在全局 → 用全局（不是新建）
    assert_eq!(
        find_session_dir(&st, "in-global"),
        Some(global.join("sessions").join("in-global"))
    );
    // 只在作用域根 → 用它
    assert_eq!(
        find_session_dir(&st, "in-scope"),
        Some(scope.join("sessions").join("in-scope"))
    );
    // 都没有 → None（调用方在作用域根新建）
    assert_eq!(find_session_dir(&st, "nope"), None);
    let _ = std::fs::remove_dir_all(&base);
}

/// `PIE_HOME` 指到还不存在的目录：照用它（**不回去找 `~/.pie`**），并就地建出来。
#[test]
fn storage_from_env_creates_a_missing_pie_dir() {
    let _g = ENV_LOCK.lock_ok();
    let old_dir = std::env::var_os("PIE_HOME");
    let parent = std::env::temp_dir().join(format!("pie-root-missing-{}", std::process::id()));
    let dir = parent.join("nested");
    let _ = std::fs::remove_dir_all(&parent);

    set_env("PIE_HOME", &dir);
    let storage = Storage::from_env();
    assert_eq!(storage.root, dir, "指定了就用它，不猜别的目录");
    assert!(dir.is_dir(), "不存在就建出来");

    let _ = std::fs::remove_dir_all(&parent);
    match old_dir {
        Some(v) => set_env("PIE_HOME", v),
        None => unset_env("PIE_HOME"),
    }
}

/// `PIE_HOME` 指到一个**已经存在、里面是上一版 pie 的旧配置**的目录：照样用它，
/// 不迁移、不清空、不覆盖 —— `<root>` 下已有的一律原样留着，`ensure_*` 只补缺的。
#[test]
fn storage_from_env_reuses_an_existing_pie_dir() {
    let _g = ENV_LOCK.lock_ok();
    let old_dir = std::env::var_os("PIE_HOME");
    let old_config = std::env::var_os("PIE_CONFIG_FILE");
    let root = std::env::temp_dir().join(format!("pie-root-legacy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    // 旧版留下的东西：多一个不认识的表（`[pytool]` 是旧名）、缺一堆新键
    std::fs::write(
        root.join("config.toml"),
        "model = \"legacy-model\"\n[pytool]\nplugins = [\"a.py\"]\n",
    )
    .unwrap();
    std::fs::write(root.join("memory.md"), "旧记忆").unwrap();

    set_env("PIE_HOME", &root);
    set_env("PIE_CONFIG_FILE", ""); // 空 = 没设（不然这一项会把配置指到别处）
    let storage = Storage::from_env();
    assert_eq!(storage.root, root, "指定了就用它（里面有没有东西都一样）");

    // 旧配置读得进来（不认识的键忽略、缺的键走默认），数据根也跟着 `PIE_HOME`
    let config = Config::load(None).expect("旧配置要能读");
    assert_eq!(config.model, "legacy-model");
    assert_eq!(config.storage.root, root);
    assert_eq!(
        config.config_file.as_deref(),
        Some(storage.config_file().as_path())
    );

    // `pie setup` 那两样只报「已存在」：一个字节都不改
    assert_eq!(
        storage.ensure_config_file(None).unwrap(),
        (storage.config_file(), false)
    );
    assert_eq!(
        storage.ensure_global_memory_file().unwrap(),
        (storage.global_memory(), false)
    );
    assert!(
        std::fs::read_to_string(storage.config_file())
            .unwrap()
            .contains("legacy-model")
    );
    assert_eq!(
        std::fs::read_to_string(storage.global_memory()).unwrap(),
        "旧记忆"
    );

    let _ = std::fs::remove_dir_all(&root);
    match old_dir {
        Some(v) => set_env("PIE_HOME", v),
        None => unset_env("PIE_HOME"),
    }
    match old_config {
        Some(v) => set_env("PIE_CONFIG_FILE", v),
        None => unset_env("PIE_CONFIG_FILE"),
    }
}

#[test]
fn ensure_global_memory_seeds_once_and_never_overwrites() {
    let dir = std::env::temp_dir().join(format!("pie-memory-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::at(&dir);

    storage.ensure_global_memory();
    let path = storage.global_memory();
    let text = std::fs::read_to_string(&path).expect("种子文件已写入");
    // 种子正文不带一级标题：拼进 system prompt 时外层已经有「## 全局记忆（路径）」
    // 那一行 + 围栏，再来个 `# 全局记忆` 就是重复的两级标题。
    assert!(text.starts_with("跨项目的持久记忆"), "{text}");
    assert!(!text.contains("# 全局记忆"), "别带一级标题：{text}");
    assert!(text.contains("## 编码风格／工具链"), "带分类骨架：{text}");
    assert!(text.contains("说明段落不要删除"), "{text}");

    // 已有内容绝不能被动（这是用户自己的记忆文件）
    std::fs::write(&path, "我的记忆").unwrap();
    storage.ensure_global_memory();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "我的记忆");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ensure_global_memory_reports_whether_it_created_the_file() {
    let dir = std::env::temp_dir().join(format!("pie-memory-report-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::at(&dir);

    // 数据根不存在：连父目录一起建，并报「已创建」
    let (path, created) = storage.ensure_global_memory_file().expect("写种子");
    assert!(created, "第一次要报已创建");
    assert_eq!(path, storage.global_memory());
    assert_eq!(path, dir.join("memory.md"), "落在数据根上，不是 ~/.pie");
    assert!(path.exists());

    // 再跑一次：文件已在，报「已存在」且内容不动
    std::fs::write(&path, "我的记忆").unwrap();
    let (_, created) = storage.ensure_global_memory_file().expect("再跑一次");
    assert!(!created, "已存在就不算新建");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "我的记忆");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `pie setup` 建目录 + 拿 Python 环境（`exec` 要用；建不成就告警，不算失败）。
#[test]
fn setup_creates_dirs_without_presetting_python() {
    let dir = std::env::temp_dir().join(format!("pie-setup-dirs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::at(&dir);

    let report = storage.setup(None, false);
    for path in [
        storage.root.clone(),
        storage.sessions(),
        storage.files(),
        storage.extensions(),
    ] {
        assert!(path.is_dir(), "该建出来：{}", path.display());
    }
    assert!(
        report.dirs.iter().any(|(p, _)| p == &storage.sessions()),
        "报告里该列出会话目录：{:?}",
        report.dirs
    );

    // 幂等：再跑一次，一个都不该报「新建」
    let again = storage.setup(None, false);
    assert!(
        again.dirs.iter().all(|(_, created)| !created),
        "第二次不该再建：{:?}",
        again.dirs
    );

    // **不预设 Python 环境**（2026-12-09）：`envs/` 一个目录都不该建出来。
    assert!(
        !storage.envs().exists(),
        "`pie setup` 不该再建 venv：{}",
        storage.envs().display()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `pie setup` 的**落点**跟配置层级同一条优先级：作用域层只放覆盖层样板（全注释），
/// 完整默认写进全局根（底座）—— 否则全局那份真配置会被默认值整份盖掉。
#[test]
fn setup_writes_a_comment_only_overlay_in_the_scope_and_full_defaults_in_global() {
    let _g = ENV_LOCK.lock_ok();
    let old = std::env::var_os("PIE_CONFIG_FILE");
    unset_env("PIE_CONFIG_FILE");
    let base = std::env::temp_dir().join(format!("pie-setup-overlay-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let storage = Storage::at_split(base.join("ws/.pie"), base.join("global"));

    let (scope_path, created) = storage.setup(None, false).config_file.expect("写配置");
    assert_eq!(
        scope_path,
        storage.root.join("config.toml"),
        "报的是作用域那份"
    );
    assert!(created, "第一次该新建");

    // 底座：全局那份是**完整默认**（有真实键）
    let global_text =
        std::fs::read_to_string(storage.global.join("config.toml")).expect("全局底座");
    let global: toml::Value = toml::from_str(&global_text).expect("底座得是合法 TOML");
    assert!(
        global.as_table().is_some_and(|t| t.contains_key("model")),
        "全局那份该是完整默认：{global_text}"
    );

    // 作用域那份：全是注释 → 解析出来是空表（所以一个键都不会盖住全局）
    let scope_text = std::fs::read_to_string(&storage.root.join("config.toml")).unwrap();
    let scope: toml::Value = toml::from_str(&scope_text).expect("样板本身得是合法 TOML");
    assert!(
        scope.as_table().is_some_and(toml::Table::is_empty),
        "作用域样板不能有生效的键：{scope_text}"
    );

    // 幂等：再跑一次不重建、也不改内容
    let (_, again) = storage.setup(None, false).config_file.expect("再跑");
    assert!(!again, "已存在不该算新建");
    assert_eq!(
        std::fs::read_to_string(&scope_path).unwrap(),
        scope_text,
        "已有文件一律不动"
    );

    match old {
        Some(v) => set_env("PIE_CONFIG_FILE", v),
        None => unset_env("PIE_CONFIG_FILE"),
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// `--global`：连目录带配置全写全局根，作用域根一个字节都不建。
#[test]
fn setup_global_writes_everything_into_the_global_root() {
    let _g = ENV_LOCK.lock_ok();
    let old = std::env::var_os("PIE_CONFIG_FILE");
    unset_env("PIE_CONFIG_FILE");
    let base = std::env::temp_dir().join(format!("pie-setup-global-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let storage = Storage::at_split(base.join("ws/.pie"), base.join("global"));

    let report = storage.setup(None, true);
    let (path, created) = report.config_file.expect("写配置");
    assert_eq!(path, storage.global.join("config.toml"));
    assert!(created);
    assert!(
        report
            .dirs
            .iter()
            .any(|(p, _)| p == &storage.global.join("sessions")),
        "目录该建在全局根：{:?}",
        report.dirs
    );
    assert_eq!(
        report.memory.expect("记忆").0,
        storage.global.join("memory.md"),
        "记忆永远在全局根"
    );
    assert!(
        !storage.root.exists(),
        "作用域根不该被建出来：{}",
        storage.root.display()
    );

    match old {
        Some(v) => set_env("PIE_CONFIG_FILE", v),
        None => unset_env("PIE_CONFIG_FILE"),
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// `-c` 显式给了文件：只写那一份，不另外建底座、也不碰作用域样板。
#[test]
fn setup_with_an_explicit_config_file_writes_only_that_one() {
    let base = std::env::temp_dir().join(format!("pie-setup-explicit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let storage = Storage::at_split(base.join("ws/.pie"), base.join("global"));
    let explicit = base.join("custom.toml");

    let (path, created) = storage
        .setup(Some(&explicit), false)
        .config_file
        .expect("写配置");
    assert_eq!(path, explicit);
    assert!(created && explicit.is_file());
    assert!(
        !storage.global.join("config.toml").exists(),
        "显式指定时不该顺手建全局底座"
    );
    assert!(
        !storage.root.join("config.toml").exists(),
        "也不该建作用域样板"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn ensure_config_file_writes_defaults_once_and_keeps_existing() {
    // 断言里要比 `env_api_key()` / `env_base_url()`：这两项会被其它用例改，得拿住锁
    let _g = ENV_LOCK.lock_ok();
    let dir = std::env::temp_dir().join(format!("pie-setup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::at(&dir);
    // 不给显式路径 → 落在数据根上（`-c` / `PIE_CONFIG_FILE` 才会把它指到别处）；
    // 空 / 全空白的环境变量与空 `-c` 一律当没给
    assert_eq!(storage.resolve_config_file(None), dir.join("config.toml"));
    let old_env = std::env::var_os("PIE_CONFIG_FILE");
    for blank in ["", "  "] {
        set_env("PIE_CONFIG_FILE", blank);
        assert_eq!(
            storage.resolve_config_file(None),
            dir.join("config.toml"),
            "`PIE_CONFIG_FILE={blank:?}` 不是个能用的路径 → 当没设"
        );
    }
    match old_env {
        Some(v) => set_env("PIE_CONFIG_FILE", v),
        None => unset_env("PIE_CONFIG_FILE"),
    }
    assert_eq!(
        storage.resolve_config_file(Some(Path::new(""))),
        dir.join("config.toml"),
        "`-c \"\"` 同理"
    );
    // 父目录故意不存在：`pie setup` 要能把数据根一起建出来
    let path = dir.join("nested").join("config.toml");

    let (written, created) = storage.ensure_config_file(Some(&path)).expect("写默认配置");
    assert_eq!(written, path);
    assert!(created);
    // 写出来的必须能读回来（默认值往返，不是一份手写样板）
    let back = Config::load(Some(&path)).expect("读回默认配置");
    let dflt = Config::default();
    assert_eq!(back.model, dflt.model);
    // 环境变量优先：`OPENAI_BASE_URL` 设了就用它，没设才用文件里的默认值
    assert_eq!(
        back.base_url,
        env_base_url().unwrap_or_else(|| dflt.base_url.clone())
    );
    // 例外：默认 key 就是空串（不内置），而「空串 = 没设」→ `OPENAI_API_KEY` 兜底
    // （这一行**不写进文件**：写出来像「配了个空 key」，排版见 `render()`）
    assert!(dflt.api_key.is_empty());
    let written_text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !written_text
            .lines()
            .any(|line| line.starts_with("api_key =")),
        "空 key 不落地：\n{written_text}"
    );
    assert_eq!(back.api_key, env_api_key().unwrap_or_default());
    assert_eq!(back.reserved_tokens, dflt.reserved_tokens);
    assert_eq!(back.context_window, dflt.context_window);
    assert_eq!(back.tui.lean, dflt.tui.lean);

    // 已存在：原样保留，报「已存在」
    std::fs::write(&path, "model = \"mine\"\n").unwrap();
    let (_, created) = storage.ensure_config_file(Some(&path)).expect("再跑一次");
    assert!(!created, "已存在就不算新建");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "model = \"mine\"\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 三份运行时提示词文件的解析只有一条路：`Storage::prompt_file_at(dir, name)`；
/// 项目根 = 从 cwd 往上第一个含 `project_root_markers`（默认 `.git`）的目录，**不越过去**。
#[test]
fn prompt_files_resolve_from_project_root_then_cwd() {
    let _cwd = cwd_guard(); // cwd 与 env 共用一个锁（见 cwd_guard 的注释）
    let saved = std::env::current_dir().unwrap();
    let base = std::env::temp_dir().join(format!("pie-prompts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("proj");
    let nested = root.join("a/b");
    std::fs::create_dir_all(nested.join("notes")).unwrap();
    std::fs::write(root.join("AGENTS.md"), "项目说明").unwrap();
    std::fs::write(root.join("MEMORY.md"), "项目记忆").unwrap();
    std::fs::write(nested.join("notes/deep.md"), "cwd 下的相对子路径").unwrap();
    let storage = Storage::at(base.join("data"));
    let root = root.canonicalize().unwrap();
    let nested = nested.canonicalize().unwrap();

    // 从起点往上找**标记**（默认 `.git`）：项目根 = 含 `.git` 的那层
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let markers = default_project_root_markers();
    assert_eq!(project_root_at(&nested, &markers), Some(root.clone()));
    let agents = storage.agents_file_at(&root).expect("AGENTS.md 在项目根");
    assert_eq!(agents.path, root.join("AGENTS.md"));
    assert_eq!(agents.text, "项目说明");
    assert_eq!(storage.project_memory_at(&root).unwrap().text, "项目记忆");
    // 没有就是没有（不是空串、也不是凭空拼一个路径）
    assert!(storage.system_file_at(&root).is_none());
    assert!(storage.prompt_file_at(&root, "NOTHERE.md").is_none());
    // 绝对路径直接用
    let abs = nested.join("notes/deep.md");
    assert_eq!(
        storage
            .prompt_file_at(&root, abs.to_str().unwrap())
            .unwrap()
            .text,
        "cwd 下的相对子路径"
    );
    // **没有标记 → 没有项目根**（不是“越界往上找”）：上层 `MEMORY.md` 一概不看
    // 先把刚建的那个 `.git` 拆了 —— 不然标记还在，“无标记”这个前提就不成立。
    std::fs::remove_dir(root.join(".git")).unwrap();
    std::fs::write(nested.join("MEMORY.md"), "深的记忆").unwrap();
    assert_eq!(
        project_root_at(&nested, &markers),
        None,
        "没有标记 = 没有项目根"
    );
    // 自定义标记：`Cargo.toml` 也算
    std::fs::write(nested.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
    let custom = vec!["Cargo.toml".to_string()];
    assert_eq!(project_root_at(&nested, &custom), Some(nested.clone()));
    // 空数组 = 关掉自动查找
    assert_eq!(project_root_at(&nested, &[]), None);

    std::env::set_current_dir(&saved).unwrap();
    let _ = std::fs::remove_dir_all(&base);
}

/// `write_file` 是**覆盖**语义（会话的 `session.jsonl` 走这条）；`store` 仍是内容寻址
/// （同名不重写）。两者共用同一个原子写实现 —— ⚠ 拿 `store` 写 `session.jsonl`，第二次保存会**静默不更新**。
#[test]
fn write_file_overwrites_while_store_stays_content_addressed() {
    let dir = std::env::temp_dir().join(format!("pie-write-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::at(&dir);
    let path = storage.session_meta("chat-1");
    storage.write_file(&path, b"one").unwrap();
    storage.write_file(&path, b"two").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"two", "第二次要生效");

    let blob = storage
        .store(
            None,
            StoreType::Blob {
                data: b"same",
                ext: ".png",
            },
        )
        .unwrap();
    let again = storage
        .store(
            None,
            StoreType::Blob {
                data: b"same",
                ext: ".png",
            },
        )
        .unwrap();
    assert_eq!(blob, again, "同内容 → 同路径（已存在就不动）");
    assert_eq!(std::fs::read(&again).unwrap(), b"same");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 一个会话 = 一个目录：五个落点全在它下面（`Storage` 是**唯一**的路径来源，没有 `SessionDirs`）。
#[test]
fn session_paths_live_under_one_directory() {
    let storage = Storage::at("/tmp/pie-root");
    let dir = storage.session_dir("chat-1");
    assert_eq!(dir, PathBuf::from("/tmp/pie-root/sessions/chat-1"));
    assert_eq!(storage.session_meta("chat-1"), dir.join("meta.json"));
    assert_eq!(
        storage.session_messages("chat-1"),
        dir.join("messages.jsonl")
    );
    assert_eq!(storage.session_context("chat-1"), dir.join("context"));
    assert_eq!(storage.session_windows("chat-1"), dir.join("windows"));
}
