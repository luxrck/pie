use super::*;

/// 覆盖式加载：**全局打底，作用域根赢**；嵌套表递归合并，数组整体替换。
#[test]
fn config_layers_overlay_global_then_scope() {
    let base = std::env::temp_dir().join(format!("pie-config-overlay-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let global = base.join("global");
    let scope = base.join("ws");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::create_dir_all(&scope).unwrap();
    std::fs::write(
        global.join("config.toml"),
        "model = \"from-global\"\nmax_retries = 2\n\n[compaction]\nauto = true\nsoft_ratio = 0.7\n",
    )
    .unwrap();
    std::fs::write(
        scope.join("config.toml"),
        "max_retries = 9\n\n[compaction]\nauto = false\n",
    )
    .unwrap();

    let storage = Storage::at_split(&scope, &global);
    assert_eq!(
        storage.config_layers(),
        vec![global.join("config.toml"), scope.join("config.toml")],
        "低 → 高：全局在前"
    );

    let config = Config::load_overlay(&storage).expect("该加载出来");
    assert_eq!(config.model, "from-global", "没被覆盖的键沿用全局");
    assert_eq!(config.max_retries, 9, "后一层赢");
    let compaction = config.compaction.expect("compaction 该有");
    assert!(!compaction.auto, "嵌套表：作用域只写 auto，其余沿用全局");
    assert!(
        (compaction.soft_ratio - 0.7).abs() < 1e-9,
        "soft_ratio 该从全局来"
    );
    assert_eq!(
        config.config_file.as_deref(),
        Some(scope.join("config.toml").as_path()),
        "回写落点 = 最后一层"
    );

    // 只有全局那份时也能加载，且回写落点指向它
    std::fs::remove_file(scope.join("config.toml")).unwrap();
    let only_global = Config::load_overlay(&storage).expect("该加载出来");
    assert_eq!(only_global.max_retries, 2);
    assert_eq!(
        only_global.config_file.as_deref(),
        Some(global.join("config.toml").as_path())
    );

    // 一层都没有 → 全是默认值，落点是全局根（`pie setup` 会建它）
    std::fs::remove_file(global.join("config.toml")).unwrap();
    assert!(storage.config_layers().is_empty());
    let none = Config::load_overlay(&storage).expect("该加载出来");
    assert_eq!(
        none.config_file.as_deref(),
        Some(global.join("config.toml").as_path())
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// `to_table()` 是子 agent 继承父配置的底座：必须**能原样读回来**，
/// 而且里面不能有 null（TOML 没有那个值 —— 这就是先过 JSON 剪 null 的原因）。
#[test]
fn config_round_trips_through_toml_for_child_inheritance() {
    let mut config = Config::default();
    config.model = "demo-1".to_string();
    config.memory = false;
    config.timeout_seconds = 600.0;
    config.max_retries = 3;
    config.compaction = Some(CompactionConfig::default());
    config
        .tools
        .insert("task".to_string(), toml::Value::Table(toml::Table::new()));

    let table = config.to_table().expect("该能转成 TOML");
    let text = toml::to_string(&toml::Value::Table(table.clone())).expect("该能写成文本");
    let back: Config = toml::from_str(&text).expect("该能读回来");

    assert_eq!(back.model, "demo-1");
    assert!(!back.memory);
    assert_eq!(back.timeout_seconds, 600.0);
    assert_eq!(back.max_retries, 3);
    assert!(back.compaction.is_some(), "Some 该原样写出去");
    assert!(back.tools.contains_key("task"));
    // 运行时字段不进文件（否则子进程会被父的存储路径带跑）
    assert!(!text.contains("config_file"), "{text}");
    assert!(!text.contains("system_prompt"), "{text}");
}

/// `fmt_local` 的日历换算钉住已知时刻：`TZ` 用 **POSIX 串**（`UTC0` / `CST-8`，不依赖 tzdata，
/// 后者就是 UTC+8），并且**必须显式 `tzset()`**——glibc 的 `localtime_r` 不会自己重读 `TZ`。
#[cfg(unix)]
#[test]
fn fmt_local_matches_known_instants() {
    // `libc` crate 只在 windows 那份里声明了 `tzset`（unix 那份没有）→ 自己声明
    unsafe extern "C" {
        fn tzset();
    }

    let _g = ENV_LOCK.lock_ok();
    let old = std::env::var_os("TZ");
    let set_tz = |tz: &str| {
        set_env("TZ", tz);
        // SAFETY: 只动 libc 的时区缓存；`ENV_LOCK` 保证没有别的用例同时读它
        unsafe { tzset() };
    };

    set_tz("UTC0");
    assert_eq!(fmt_local(0), "1970-01-01 00:00");
    assert_eq!(fmt_local(1_700_000_000), "2023-11-14 22:13");
    assert_eq!(fmt_local(-1), "1969-12-31 23:59"); // 负值（1970 前）也对
    set_tz("CST-8"); // POSIX 串里的符号与 `date +%z` 相反：`CST-8` = UTC+8
    assert_eq!(fmt_local(0), "1970-01-01 08:00");
    assert_eq!(fmt_local(1_700_000_000), "2023-11-15 06:13");

    match old {
        Some(v) => set_env("TZ", v),
        None => unset_env("TZ"),
    }
    unsafe { tzset() };
}

/// 会话目录名那段的时间戳（`YYYYMMDD-HHMMSS`）：跟 [`fmt_local`] 同一份换算，只是带秒、无分隔符。
#[cfg(unix)]
#[test]
fn fmt_local_stamp_matches_known_instants() {
    unsafe extern "C" {
        fn tzset();
    }

    let _g = ENV_LOCK.lock_ok();
    let old = std::env::var_os("TZ");
    let set_tz = |tz: &str| {
        set_env("TZ", tz);
        // SAFETY: 只动 libc 的时区缓存；`ENV_LOCK` 保证没有别的用例同时读它
        unsafe { tzset() };
    };

    set_tz("UTC0");
    assert_eq!(fmt_local_stamp(0), "19700101-000000");
    assert_eq!(fmt_local_stamp(1_700_000_000), "20231114-221320"); // 与 fmt_local 的 :13 同一时刻，这里带秒
    assert_eq!(fmt_local_stamp(-1), "19691231-235959"); // 负值（1970 前）也对
    set_tz("CST-8"); // UTC+8
    assert_eq!(fmt_local_stamp(1_700_000_000), "20231115-061320");

    match old {
        Some(v) => set_env("TZ", v),
        None => unset_env("TZ"),
    }
    unsafe { tzset() };
}

#[test]
fn parse_reserved_tokens_variants() {
    assert_eq!(parse_reserved_tokens("auto").unwrap(), None);
    assert_eq!(parse_reserved_tokens("").unwrap(), None);
    assert_eq!(parse_reserved_tokens("0").unwrap(), None);
    assert_eq!(parse_reserved_tokens("64k").unwrap(), Some(64_000));
    assert_eq!(parse_reserved_tokens("384K").unwrap(), Some(384_000));
    assert_eq!(parse_reserved_tokens("65536").unwrap(), Some(65_536));
    assert!(parse_reserved_tokens("abc").is_err());
}

#[test]
fn reasoning_levels_derive_from_thinking_levels() {
    // `/thinking` 的候选从**唯一那张表**（`-t` 的合法值）派生：四档配置口径，别名不列
    let levels: Vec<&str> = reasoning_levels().collect();
    assert_eq!(levels, ["none", "low", "high", "max"]);
    assert!(levels.iter().all(|lv| THINKING_LEVELS.contains(lv)));
    // `off` 只是人写法，`minimal` / `medium` / `xhigh` 是服务端兼容名：都收、都原样透传，
    // 但不进 `/thinking` 候选
    for alias in ["off", "minimal", "medium", "xhigh"] {
        assert!(THINKING_LEVELS.contains(&alias), "{alias} 要能被 -t 收下");
        assert!(!levels.contains(&alias), "{alias} 不该进候选");
    }
}

/// `context_window` 认 `auto` / 简写；生效值按「服务端 > 配置 > 默认」；
/// `reserved_tokens` 被服务端 `max_output_tokens` 夹住（夹了才不会每请求 400）。
#[test]
fn context_window_auto_and_reserved_clamp() {
    // 缺键 → 沿用默认（不是 auto）：老配置行为不变
    let c: Config = toml::from_str("model = \"m\"\n").unwrap();
    assert_eq!(c.context_window, Some(DEFAULT_CONTEXT_WINDOW));
    assert_eq!(c.effective_context_window(), DEFAULT_CONTEXT_WINDOW);

    // `"auto"` / `0` → 问服务端；问不到用内置默认
    for raw in ["context_window = \"auto\"", "context_window = 0"] {
        let c: Config = toml::from_str(raw).unwrap();
        assert_eq!(c.context_window, None, "{raw}");
        assert_eq!(c.effective_context_window(), DEFAULT_CONTEXT_WINDOW);
    }
    // 简写
    let c: Config = toml::from_str("context_window = \"512k\"").unwrap();
    assert_eq!(c.context_window, Some(512_000));
    // 服务端解析到就优先（哪怕配置写了数字）
    let mut c: Config = toml::from_str("context_window = \"512k\"").unwrap();
    c.resolved_context_window = Some(2_000_000);
    assert_eq!(c.effective_context_window(), 2_000_000);

    // reserved_tokens 被服务端上限夹住（它就是要发的 max_tokens）
    let mut c = Config::default(); // 128_000
    c.resolved_max_output = Some(64_000);
    assert_eq!(c.effective_reserved_tokens(), Some(64_000));
    assert_eq!(c.context_budget(), DEFAULT_CONTEXT_WINDOW - 64_000);
    // 没超就不动
    c.resolved_max_output = Some(393_216);
    assert_eq!(c.effective_reserved_tokens(), Some(128_000));

    // 落盘：`None` 写成 `"auto"`（与 reserved_tokens 同一条约定）
    let auto: Config = toml::from_str("context_window = \"auto\"").unwrap();
    assert_eq!(auto.to_toml()["context_window"].as_str(), Some("auto"));
    let num: Config = Config::default();
    assert_eq!(
        num.to_toml()["context_window"].as_integer(),
        Some(1_048_576)
    );
}

#[test]
fn budget_and_limits() {
    let config = Config::default();
    assert_eq!(
        config.context_budget(),
        config.effective_context_window() - 128_000
    );
    assert_eq!(
        config.soft_limit(),
        (config.context_budget() as f64 * 0.8) as usize
    );
}

#[test]
fn real_config_toml_loads() {
    // 用户现有的 config.toml 形状必须能读进来
    let text = r#"
model = "deepseek-flash"
base_url = "https://api.deepseek.com/"
api_key = "sk-x"
reasoning_effort = "high"
reserved_tokens = 128000
context_window = 1048576
timeout_seconds = 60.0
max_retries = 5
parallel_tools = true

[compaction]
turn = true
soft_ratio = 0.8

[compaction.tool]
head = 30
tail = 50

[compaction.session]
head = 3
tail = 5

[tui]
lean = true
"#;
    let config: Config = toml::from_str(text).unwrap();
    assert_eq!(config.model, "deepseek-flash");
    assert_eq!(config.reserved_tokens, Some(128_000));
    let comp = config.compaction.unwrap();
    assert_eq!(comp.tool.unwrap().head, 30);
    assert_eq!(comp.session.unwrap().tail, 5);
    assert!(comp.turn);
    assert!(config.tui.lean);
    // `[tui] histsize` 没写 → 65536（老配置文件不带这个键也不能突然没历史）
    assert_eq!(config.tui.histsize, 65_536);
}

/// `[tui] histsize`：显式给了就听它（`0` = 不留历史），并且能原样写回文件。
#[test]
fn tui_histsize_is_configurable_and_rendered() {
    let c: Config = toml::from_str("[tui]\nhistsize = 20\n").unwrap();
    assert_eq!(c.tui.histsize, 20);
    let text = c.render();
    assert!(text.contains("histsize = 20"), "{text}");
    // 默认值也要出现在生成的配置里（否则用户不知道有这个键）
    assert!(
        Config::default().render().contains("histsize = 65536"),
        "{}",
        Config::default().render()
    );
}

/// `[tui.task] render_prompt`：**默认值就是内置那份**，而且要**写进生成的配置**——
/// 否则这个旋钮藏在代码里没人发现；写出来用户就能直接改。
#[test]
fn tui_task_render_prompt_defaults_to_the_builtin_and_is_written_out() {
    // 默认 = 内置那份
    let d = Config::default();
    assert_eq!(
        d.tui.task.render_prompt.as_deref(),
        Some(DEFAULT_RENDER_PROMPT)
    );

    // 生成的配置里能看得到那个值（而不是一个空表或注释）
    let text = Config::default().render();
    assert!(text.contains("[tui.task]"), "该有这一节：{text}");
    assert!(text.contains("render_prompt = "), "该有那个键：{text}");
    assert!(text.contains("固定三列"), "默认值该是内置那份：{text}");

    // 缺这个键 / 写了空串 → 仍然是内置那份（不能用旧配置把它弄没）
    let old: Config = toml::from_str("[tui]\nlean = false\n").unwrap();
    assert_eq!(
        old.tui.task.render_prompt.as_deref(),
        Some(DEFAULT_RENDER_PROMPT)
    );
    let blank: Config = toml::from_str("[tui.task]\nrender_prompt = \"\"\n").unwrap();
    assert_eq!(blank.tui.task.render_prompt.as_deref(), Some(""));

    // 真写了就解析得出来，且能原样写回
    let c: Config =
        toml::from_str("[tui.task]\nrender_prompt = \"\"\"按两行写，不要表格\"\"\"\n").unwrap();
    assert_eq!(
        c.tui.task.render_prompt.as_deref(),
        Some("按两行写，不要表格")
    );
    assert!(c.render().contains("按两行写，不要表格"), "{}", c.render());
}

/// `[files]` 段：三档 purpose 的字符串形状，以及没写的键取什么默认值。
#[test]
fn files_section_parses_purposes_and_defaults() {
    let c: Config = toml::from_str("[files]\npurpose = \"rich_layout_recognition\"\n").unwrap();
    assert_eq!(c.files.purpose, DocPurpose::Rich);
    assert_eq!(c.files.purpose.as_str(), "rich_layout_recognition");
    assert!(!c.files.api, "默认不开 Files API");
    assert_eq!(c.files.ttl_days, 30);
    assert_eq!(c.files.image_ttl(), 30, "image_ttl_days 缺省跟 ttl_days");
    assert!(c.files.image_fallback, "关着上传时图片照样内联给模型");

    let off: Config = toml::from_str("[files]\npurpose = \"off\"\nimage_ttl_days = 7\n").unwrap();
    assert_eq!(off.files.purpose, DocPurpose::Off);
    assert_eq!(off.files.image_ttl(), 7, "图片单独的有效期");
    assert_eq!(off.files.ttl_days, 30, "文档那边不受影响");
}

/// 老配置（顶层 `files_api` / `files_ttl_days`）搬家到 `[files]`；`[files]` 里显式写了就听新的。
#[test]
fn legacy_files_keys_migrate_into_the_files_section() {
    let mut raw: toml::Table = toml::from_str("files_api = false\nfiles_ttl_days = 7\n").unwrap();
    migrate_legacy_files(&mut raw);
    let c: Config = toml::Value::Table(raw).try_into().unwrap();
    assert!(!c.files.api);
    assert_eq!(c.files.ttl_days, 7);

    let mut raw: toml::Table = toml::from_str("files_api = false\n[files]\napi = true\n").unwrap();
    migrate_legacy_files(&mut raw);
    let c: Config = toml::Value::Table(raw).try_into().unwrap();
    assert!(c.files.api, "新键优先");

    // 一个老键都没写 → 什么都不动
    let mut raw: toml::Table = toml::from_str("model = \"x\"\n").unwrap();
    migrate_legacy_files(&mut raw);
    assert!(!raw.contains_key("files"), "{raw:?}");
}

/// `files/` 副本的扩展名白名单：认不出的落 `.bin`。    ///
/// 扩展名会拼进文件名（用户数据），而它来自源文件名 / 模型的 `read` 路径 —— 不能让它把
/// 任意字符串写进 `files/` 下。
#[test]
fn safe_ext_whitelists_and_falls_back() {
    assert_eq!(safe_ext(".pdf"), ".pdf");
    assert_eq!(safe_ext(".PDF"), ".pdf", "大小写归一");
    assert_eq!(safe_ext(""), ".bin");
    assert_eq!(safe_ext("../x"), ".bin");
    assert_eq!(safe_ext(".bin"), ".bin");
    assert_eq!(safe_ext(".png"), ".png");
}

/// 文档档位与 MIME 只看扩展名（`read` 与 `pie files upload` 共用这两张表）。
#[test]
fn doc_kind_and_mime_come_from_the_extension() {
    for ext in [".pdf", ".doc", ".docx", ".ppt", ".pptx"] {
        assert_eq!(doc_kind(ext), Some(DocKind::Parsed), "{ext}");
    }
    for ext in [".xls", ".xlsx", ".epub", ".mobi"] {
        assert_eq!(doc_kind(ext), Some(DocKind::Data), "{ext}");
    }
    // 纯文本不走这条（`read` 直接读全文更好）+ 图片不是文档
    for ext in [".txt", ".md", ".csv", ".json", ".png", ""] {
        assert_eq!(doc_kind(ext), None, "{ext}");
    }
    assert_eq!(mime_of_ext(".pdf"), Some("application/pdf"));
    assert_eq!(mime_of_ext(".epub"), Some("application/epub+zip"));
    assert_eq!(mime_of_ext(".png"), Some("image/png"));
    assert_eq!(mime_of_ext(".bin"), None, "猜不出就让调用方要 --mime");
    assert!(is_image_ext(".jpg") && !is_image_ext(".pdf"));
}

/// `read` 的私有参数：`_files_api` 看「配置开关 × 模型白名单」，文档那三样跟着 `[files]` 走。
#[test]
fn tool_defaults_carry_files_switches_for_read() {
    let mut c = Config::default();
    assert_eq!(c.model, "deepseek-flash", "默认模型认 file 块");
    let read = c.tool_defaults().remove("read").unwrap();
    assert_eq!(read["_files_api"].as_bool(), Some(false), "默认不上传");
    assert_eq!(read["_document_purpose"].as_str(), Some("text_recognition"));
    assert_eq!(
        read["_max_document_bytes"].as_integer(),
        Some(100 * 1024 * 1024)
    );
    assert_eq!(read["_max_data_bytes"].as_integer(), Some(32 * 1024 * 1024));

    // `purpose = off` → `read` 据此不投递文档
    c.files.purpose = DocPurpose::Off;
    let read = c.tool_defaults().remove("read").unwrap();
    assert_eq!(read["_document_purpose"].as_str(), Some("off"));

    // 打开 api → 图能上报件，上限抬到 64 MiB
    c.files.api = true;
    let read = c.tool_defaults().remove("read").unwrap();
    assert_eq!(read["_files_api"].as_bool(), Some(true));
    assert_eq!(
        read["_max_image_bytes"].as_integer(),
        Some(64 * 1024 * 1024)
    );
}

/// 解释器解析：显式 `[python] interpreter` > `envs/base`（**存在才算**）> `None`。
/// 后者是「`pie setup` 建了环境，`exec` 自动就用它」的那条线。
#[test]
fn python_interpreter_resolution_prefers_explicit_then_base_env() {
    let config: Config = toml::from_str("[python]\ninterpreter = \"/x/python3\"").unwrap();
    assert_eq!(config.python.interpreter.as_deref(), Some("/x/python3"));

    // 旧配置里的插件键（`[python] tools` / `[python] plugins`）已退役：**不报错**，ignored 掉
    let legacy: Config = toml::from_str("[python]\ntools = [\"a.py\"]").unwrap();
    assert_eq!(legacy.python.interpreter, None, "未知键不该把配置搞崩");
}

#[test]
fn python_interpreter_prefers_explicit_then_base_env() {
    let dir = std::env::temp_dir().join(format!("pie-pyenv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::at(&dir);
    let mut config = Config {
        storage: storage.clone(),
        ..Config::default()
    };

    // 环境还没建 → None（各消费者退到自己的 `python3` / Windows `python`），
    // 也就没有什么 `_python` 默认值好注入
    let repl_python = |config: &Config| {
        config
            .tool_defaults()
            .get("exec")
            .and_then(|t| t.get("_python"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    assert_eq!(config.python_interpreter(), None);
    assert_eq!(repl_python(&config), None);

    // **不再预设 venv**（2026-12-09）：`envs/base` 存在也不算数 —— 只有显式配置才给 `_python`

    // 显式配置最高优先
    config.python.interpreter = Some("~/my/python".to_string());
    assert_eq!(config.python_interpreter().as_deref(), Some("~/my/python"));
    assert_eq!(repl_python(&config), Some("~/my/python".to_string()));

    // 工具级 `_python` 仍然最高（用户显式写的那层）
    let mut table = toml::Table::new();
    table.insert("_python".to_string(), toml::Value::String("python3".into()));
    config
        .tools
        .insert("exec".to_string(), toml::Value::Table(table));
    assert_eq!(repl_python(&config), Some("python3".to_string()));

    let _ = std::fs::remove_dir_all(&dir);
}

/// `save` → `load` 往返：TOML 没有 null，`reserved_tokens = None` 要写成 `"auto"` 再读回 None；
/// `compaction` 是 `false` / 表（子级关掉写成 `tool = false`）。
#[test]
fn config_round_trips_through_toml() {
    let dir = std::env::temp_dir().join(format!("pie-config-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");

    let config = Config {
        model: "deepseek-v4-pro".into(),
        reserved_tokens: None, // → "auto"
        context_window: Some(12_345),
        compaction: Some(CompactionConfig {
            tool: None, // → tool = false
            ..Default::default()
        }),
        config_file: Some(path.clone()),
        ..Default::default()
    };
    config.save().expect("save");

    let back = Config::load(Some(&path)).expect("load");
    assert_eq!(back.model, "deepseek-v4-pro");
    assert_eq!(back.reserved_tokens, None, "\"auto\" 要读回 None");
    assert_eq!(back.context_window, Some(12_345));
    let comp = back.compaction.as_ref().expect("compaction");
    assert!(comp.tool.is_none(), "tool = false 读回 None（该级关闭）");
    assert!(comp.session.is_some(), "session 没关就还是表");
    assert_eq!(back.max_retries, config.max_retries);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 以前 `to_toml()` 漏了两项（`[compaction.tool] keep_last_steps` / `project_root_markers`）：
/// 配置文件里写了也白写 —— 一次 `save()` 就洗回默认值。这条把它们钉住。
#[test]
fn save_keeps_tool_window_and_project_root_markers() {
    let dir = std::env::temp_dir().join(format!("pie-config-keep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");

    let config = Config {
        compaction: Some(CompactionConfig {
            tool: Some(ToolCompaction {
                head: 10,
                tail: 20,
                keep_last_steps: 3,
            }),
            ..Default::default()
        }),
        project_root_markers: vec![".git".into(), "Cargo.toml".into()],
        config_file: Some(path.clone()),
        ..Default::default()
    };
    config.save().expect("save");

    let back = Config::load(Some(&path)).expect("load");
    let tool = back
        .compaction
        .clone()
        .expect("compaction")
        .tool
        .expect("tool");
    assert_eq!(
        (tool.head, tool.tail, tool.keep_last_steps),
        (10, 20, 3),
        "保护窗口得活过落盘"
    );
    assert_eq!(back.project_root_markers, [".git", "Cargo.toml"]);

    // 空数组是个**有意义的**值（= 不自动找项目根），不能被当成「没写」盖回默认
    let mut config = back;
    config.project_root_markers.clear();
    config.save().expect("save");
    assert!(
        Config::load(Some(&path))
            .expect("load")
            .project_root_markers
            .is_empty(),
        "`[]` 得活过落盘"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 默认配置落盘的**形状**：值是默认值（与 `to_toml()` 对拍，漂移靠这一条守），
/// 排版是给人看的（键序 / 行内表 / 空的不落地）。
#[test]
fn default_config_file_is_compact_and_round_trips() {
    let config = Config::default();
    let text = config.render();

    // ① 空 `api_key` 不落地，但文件里得说清楚它去哪儿了（开头注释里那个反例不算）
    assert!(
        !text.lines().any(|line| line.starts_with("api_key =")),
        "空 key 不该写进去：\n{text}"
    );
    assert!(text.contains("OPENAI_API_KEY"), "得讲明兜底：\n{text}");
    // ② 压缩**默认关** → 就一行 `compaction = false`；打开后两个子级折成行内表
    // （分节写法要 8 行）。`keep_last_steps` 与 `project_root_markers` 以前根本写不下来，一并钉住
    assert!(text.contains("\ncompaction = false"), "\n{text}");
    assert!(!text.contains("[compaction"), "\n{text}");
    let opened = Config {
        compaction: Some(CompactionConfig::default()),
        ..Config::default()
    };
    let on = opened.render();
    assert!(
        on.contains("tool = { head = 30, keep_last_steps = 7, tail = 50 }"),
        "\n{on}"
    );
    assert!(on.contains("session = { head = 3, tail = 5 }"), "\n{on}");
    assert!(!on.contains("[compaction.tool]"), "\n{on}");
    assert!(
        text.contains("project_root_markers = [\".git\"]"),
        "\n{text}"
    );
    // ③ 空表不占版面；键序是「身份 → 行为 → 三张表」，不是字典序
    assert!(!text.contains("[python]"), "\n{text}");
    assert!(!text.contains("[tools]"), "\n{text}");
    let at = |key: &str| text.find(&format!("\n{key} =")).unwrap_or(usize::MAX);
    assert!(at("model") < at("base_url"), "\n{text}");
    assert!(at("base_url") < at("reasoning_effort"), "\n{text}");

    // ④ 读回来必须还是默认值：排版不能改语义
    let back: Config = toml::from_str(&text).expect("默认配置要能读回");
    assert_eq!(
        back.to_toml(),
        config.to_toml(),
        "文件里的值必须与 `Config::default()` 逐字段一致：\n{text}"
    );
}

/// `Config::load(Some(p))` 的两种形态：**目录**（数据根 = 那个目录）与**文件**
/// （数据根照环境算）；以及「显式给了却不存在」必须报错，不许静默退化成默认值。
#[test]
fn load_accepts_dir_or_file_and_never_silently_defaults() {
    let _g = ENV_LOCK.lock_ok();
    let saved_pie = std::env::var_os("PIE_HOME");
    let root = std::env::temp_dir().join(format!("pie-load-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let proj = root.join("proj");
    std::fs::create_dir_all(&proj).unwrap();

    // ① 目录模式：`<dir>/config.toml` 有 → 数据根 = dir
    std::fs::write(proj.join("config.toml"), "model = \"from-dir\"\n").unwrap();
    let config = Config::load(Some(&proj)).expect("目录模式");
    assert_eq!(config.model, "from-dir");
    assert_eq!(config.storage.root, proj, "数据根 = 那个目录");
    assert_eq!(
        config.config_file.as_deref(),
        Some(proj.join("config.toml").as_path())
    );

    // ② 目录下没 config.toml → Missing（不静默用默认值）
    let empty = root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    match Config::load(Some(&empty)) {
        Err(ConfigError::Missing(p)) => assert_eq!(p, empty.join("config.toml")),
        other => panic!("应当 Missing，实际：{other:?}"),
    }

    // ③ 文件模式：数据根仍由环境决定（这里用 `PIE_HOME` 明确钉住）
    let file = root.join("custom.toml");
    std::fs::write(&file, "model = \"from-file\"\n").unwrap();
    set_env("PIE_HOME", root.join("home"));
    let config = Config::load(Some(&file)).expect("文件模式");
    assert_eq!(config.model, "from-file");
    assert_eq!(config.storage.root, root.join("home"), "文件模式不动数据根");

    // ④ 文件不存在 → Missing（“路径敲错”必须说出来）
    match Config::load(Some(&root.join("nope.toml"))) {
        Err(ConfigError::Missing(p)) => assert!(p.ends_with("nope.toml")),
        other => panic!("应当 Missing，实际：{other:?}"),
    }

    // ⑤ 路径连都不存在 → 也是 Missing（同一条“路径写错了”的路）
    assert!(matches!(
        Config::load(Some(&root.join("ghost"))),
        Err(ConfigError::Missing(_))
    ));

    match saved_pie {
        Some(v) => set_env("PIE_HOME", v),
        None => unset_env("PIE_HOME"),
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// **环境变量优先**：`OPENAI_API_KEY` / `OPENAI_BASE_URL` 设了就用它（盖掉配置文件里的值）；
/// 没设（空串 / 全空白 = 没设）才用文件里的。
#[test]
fn env_wins_over_config_file() {
    let _g = ENV_LOCK.lock_ok();
    let dir = std::env::temp_dir().join(format!("pie-env-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        "base_url = \"https://file.example/\"\napi_key = \"sk-file\"\n",
    )
    .unwrap();

    let prev_key = std::env::var("OPENAI_API_KEY").ok();
    let prev_url = std::env::var("OPENAI_BASE_URL").ok();

    // 环境变量设了就**盖掉**配置文件里的值
    set_env("OPENAI_API_KEY", "sk-env");
    set_env("OPENAI_BASE_URL", "https://env.example/v1");
    let config = Config::load(Some(&path)).expect("load");
    assert_eq!(config.api_key, "sk-env", "环境变量优先");
    assert_eq!(config.base_url, "https://env.example/v1", "环境变量优先");
    assert_eq!(config.config_file.as_deref(), Some(path.as_path()));

    // 环境变量是空串 / 全空白 = 没设 → 用配置文件里的值
    std::fs::write(
        &path,
        "api_key = \"sk-file\"\nbase_url = \"https://file.example/\"\n",
    )
    .unwrap();
    set_env("OPENAI_API_KEY", "   ");
    set_env("OPENAI_BASE_URL", "");
    let config = Config::load(Some(&path)).expect("load");
    assert_eq!(config.api_key, "sk-file", "环境变量没设时用文件里的");
    assert_eq!(config.base_url, "https://file.example/");

    // 两处都没给 → 默认值
    let bare = dir.join("bare.toml");
    std::fs::write(&bare, "model = \"m\"\n").unwrap();
    let config = Config::load(Some(&bare)).expect("load");
    assert_eq!(config.api_key, "", "没 key 就是空串");
    assert_eq!(config.base_url, Config::default().base_url);

    match prev_key {
        Some(v) => set_env("OPENAI_API_KEY", v),
        None => unset_env("OPENAI_API_KEY"),
    }
    match prev_url {
        Some(v) => set_env("OPENAI_BASE_URL", v),
        None => unset_env("OPENAI_BASE_URL"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compaction_can_be_disabled() {
    let config: Config = toml::from_str("compaction = false").unwrap();
    assert!(config.compaction.is_none());
    let config: Config =
        toml::from_str("[compaction]\ntool = false\nturn = false\nsession = false").unwrap();
    let c = config.compaction.unwrap();
    assert!(c.tool.is_none() && !c.turn && c.session.is_none());
}

/// `tool = true` / `session = true`（只写布尔、不给参数）= **开启用默认值**。
#[test]
fn level_boolean_true_means_enabled_with_defaults() {
    let config: Config = toml::from_str("[compaction]\ntool = true\nsession = true").unwrap();
    let c = config.compaction.unwrap();
    assert_eq!(c.tool.unwrap().head, 30, "默认 head");
    assert_eq!(c.session.unwrap().tail, 5, "默认 tail");
}
