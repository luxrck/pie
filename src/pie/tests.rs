use super::*;

fn pie() -> Pie {
    let dir = std::env::temp_dir().join(format!("pie-sdk-{}", std::process::id()));
    Pie::from_config(Config {
        storage: crate::config::Storage::at(&dir),
        ..Config::default()
    })
    .expect("建 Pie")
}

/// 旧名字的**薄糖**（新 API 是 `attach(ws, Attach::{New,Latest})`）：
/// 一堆用例写的是 `.at(&ws)`，这里把它接回 `attach(ws, Attach::New)`。
trait AttachExt {
    /// 新开一条（= 旧 `at`）。
    fn at(self, ws: &Path) -> Result<Pie>;
}

impl AttachExt for Pie {
    fn at(self, ws: &Path) -> Result<Pie> {
        self.attach(ws, Attach::New)
    }
}

/// `send` 到**不在本进程里活着**的会话：回退成写它的 `inbox.jsonl`
/// （返回 `0` = 已投递、没有内存 id）。
#[tokio::test]
async fn send_falls_back_to_inbox_file_for_other_processes() {
    let dir = std::env::temp_dir().join(format!("pie-send-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let storage = crate::config::Storage::at(&dir);
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let p = Pie::from_config(Config {
        storage: storage.clone(),
        ..Config::default()
    })
    .unwrap()
    .at(&ws)
    .unwrap();

    let target = dir.join("target-sess");
    std::fs::create_dir_all(&target).unwrap();
    let id = p.send(target.to_str().unwrap(), "补边界").await.unwrap();
    assert_eq!(id, 0, "文件投递没有内存 id");

    let raw = std::fs::read_to_string(target.join("inbox.jsonl")).unwrap();
    let v: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
    assert_eq!(v["text"], "补边界");
    assert!(
        v["from"].as_str().is_some_and(|s| !s.is_empty()),
        "from 该是发送方的会话 id：{raw}"
    );
}

/// `LlmOptions` 是**按次覆盖**：`None` 跟随 `Pie` 的默认，给了就盖过它。
#[tokio::test]
async fn llm_options_are_per_call() {
    let (url, seen) = recording_endpoint();
    let dir = std::env::temp_dir().join(format!("pie-llm-opts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir);

    pie.llm("hi", LlmOptions::default()).await.expect("跑一次");
    pie.llm(
        "hi",
        LlmOptions {
            model: Some("m2".into()),
            temperature: Some(0.9),
            max_tokens: Some(7),
            reasoning_effort: Some("none".into()),
            ..Default::default()
        },
    )
    .await
    .expect("跑一次");

    let bodies = seen.lock_ok();
    assert!(
        bodies[0].contains("\"model\":\"deepseek-flash\""),
        "{}",
        bodies[0]
    );
    assert!(
        bodies[0].contains("\"max_tokens\":128000"),
        "默认发 reserved_tokens：{}",
        bodies[0]
    );
    let second = &bodies[1];
    assert!(second.contains("\"model\":\"m2\""), "{second}");
    assert!(
        second.contains("\"temperature\":0.89999"),
        "f32 落成 f64：{second}"
    );
    assert!(second.contains("\"max_tokens\":7"), "{second}");
    assert!(second.contains("disabled"), "none = 关思考：{second}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Pie` 的默认值（model / reasoning_effort / temperature / max_tokens）会被 `Pie::llm`
/// 继承；`LlmOptions` 里的同名项盖过它。
#[tokio::test]
async fn pie_level_defaults_are_inherited_by_llm() {
    let (url, seen) = recording_endpoint();
    let dir = std::env::temp_dir().join(format!("pie-llm-defaults-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let base = pie_at(&url, &dir);
    let tuned = base
        .clone()
        .model("m-root")
        .reasoning_effort("low")
        .temperature(0.2)
        .max_tokens(9);

    tuned
        .llm("hi", LlmOptions::default())
        .await
        .expect("跑一次");
    let body = seen.lock_ok()[0].clone();
    assert!(body.contains("\"model\":\"m-root\""), "{body}");
    assert!(body.contains("\"reasoning_effort\":\"low\""), "{body}");
    assert!(body.contains("\"temperature\":0.2"), "{body}");
    assert!(body.contains("\"max_tokens\":9"), "{body}");

    tuned
        .llm(
            "hi",
            LlmOptions {
                model: Some("m-call".into()),
                temperature: Some(0.9),
                ..Default::default()
            },
        )
        .await
        .expect("跑一次");
    let body = seen.lock_ok()[1].clone();
    assert!(body.contains("\"model\":\"m-call\""), "{body}");
    assert!(
        body.contains("\"temperature\":0.89999"),
        "f32 落成 f64：{body}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 思考深度：**写错档位在调用时报错**（不静默发给服务端），合法的照发。
#[tokio::test]
async fn reasoning_effort_is_validated_at_call_time() {
    let (url, _seen) = recording_endpoint();
    let dir = std::env::temp_dir().join(format!("pie-effort-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir);

    for ok in ["none", "off", "", "low", "high", "max"] {
        pie.llm(
            "hi",
            LlmOptions {
                reasoning_effort: Some(ok.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{ok:?} 应当通过校验：{e}"));
    }
    match pie
        .llm(
            "hi",
            LlmOptions {
                reasoning_effort: Some("hihg".into()),
                ..Default::default()
            },
        )
        .await
    {
        Err(Error::Args(msg)) => {
            assert!(msg.contains("hihg"), "{msg}");
            assert!(msg.contains("high"), "{msg}");
        }
        other => panic!("应当报未知档位，实际：{other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}
/// `LlmOptions` 是普通结构体：`..Default::default()` 就是"其余跟随默认"。
#[test]
fn llm_options_default_is_plain_text() {
    let opts = LlmOptions {
        temperature: Some(0.3),
        ..Default::default()
    };
    assert_eq!(opts.temperature, Some(0.3));
    assert_eq!(opts.model, None);
    assert_eq!(opts.max_tokens, None);
    assert_eq!(opts.reasoning_effort, None);
    assert_eq!(opts.response_format, ResponseFormat::Text);
}

/// 会话与 agent 都从 `Pie` 的配置派生（`Session` 本身仍公开，只是 `Pie` 不再向外发它）。
#[test]
fn session_and_agent_come_from_pie() {
    let pie = pie();

    // 落盘会话：id 给什么都行，历史里先只有 system prompt
    let session = pie.build_session(
        &pie.inner.config,
        Some(&pie.inner.config.storage.session_dir("sdk-demo")),
    );
    assert!(session.path.ends_with("sdk-demo"), "{:?}", session.path);
    assert_eq!(session.messages.len(), 1);
    assert_eq!(session.messages[0].role, "system");

    // agent = 一条独立会话的 Pie：**惰性**（第一次 chat 才建会话）
    let agent = pie.detached().max_steps(3);
    assert_eq!(agent.steps(), 0);
    assert!(agent.session_usage().is_none(), "还没开会话");
    assert!(agent.session_id().is_none(), "默认不落盘，且还没开会话");
    assert!(agent.history().is_empty());

    // 项目本地版：`attach(ws, Attach::New)` → 会话落 `<ws>/.pie/sessions/chat-<戳>`
    let ws = pie.inner.config.storage.sessions().join("run-1");
    let agent = pie.detached().attach(&ws, Attach::New).expect("落盘");
    let dir = agent.session_dir().expect("落过盘就有目录");
    let id = crate::config::name_of(&dir);
    assert!(id.starts_with("chat-"), "自动名：{id}");
    assert_eq!(agent.session_id().as_deref(), Some(id.as_str()));
}

/// **暂存会话**（`Pie::new()` / `fork` 在父无落点时的子会话）先不报落点；
/// `save()` 就是“提升”：目录搬到 `<sessions>/<id>/`，`session_dir()` 从此有值。
#[test]
fn a_staging_session_promotes_into_sessions_on_save() {
    let p = pie();
    let child = p.fork(Inherit::None, Name::Auto).expect("派生一条暂存会话");
    assert!(child.session_dir().is_none(), "没提升前不算有落点");
    let id = child.session_id().expect("有会话就有 id");
    assert!(id.starts_with("chat-"), "id 该是会话目录名：{id}");

    child.save().expect("提升");
    let dir = child.session_dir().expect("提升之后就有落点");
    assert_eq!(
        dir.file_name().map(|n| n.to_string_lossy().into_owned()),
        Some(id.clone()),
        "id 与目录名一致"
    );
    assert!(
        !dir.components()
            .any(|c| c.as_os_str() == crate::session::STAGING_DIR),
        "提升之后不在 `.staging/` 下：{}",
        dir.display()
    );
    assert!(dir.join(crate::entry::FILE).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------- `Pie::open(ws, Attach)`

/// 一个指向临时存储的配置（不联网：只建会话、不发请求）。
///
/// ⚠ `open_with` 会 `resync_scope(ws)`，而 `scope_dir` 在 `PIE_HOME` 存在时直接返回全局根 ——
/// 所以这些用例一律先拿 `ENV_LOCK`（否则并行的环境类用例会把 scope 抢过去）。
fn env_guard() -> std::sync::MutexGuard<'static, ()> {
    crate::config::ENV_LOCK.lock_ok()
}

/// 拿 env 锁并**清掉 `PIE_HOME`**：`Storage::scope_dir` 里 `PIE_HOME` 优先，
/// 不清掉的话 `ws` 就不决定落点了（用例也就验不到“ws 决定 scope”这件事）。
struct WsEnv {
    _g: std::sync::MutexGuard<'static, ()>,
    old: Option<std::ffi::OsString>,
}

impl WsEnv {
    fn new() -> Self {
        let g = env_guard();
        let old = std::env::var_os("PIE_HOME");
        crate::config::unset_env("PIE_HOME");
        Self { _g: g, old }
    }
}

impl Drop for WsEnv {
    fn drop(&mut self) {
        match self.old.take() {
            Some(v) => crate::config::set_env("PIE_HOME", v),
            None => crate::config::unset_env("PIE_HOME"),
        }
    }
}

fn open_cfg(dir: &std::path::Path) -> Config {
    Config {
        storage: crate::config::Storage::at(dir),
        api_key: "test".to_string(),
        base_url: "http://127.0.0.1:9/".to_string(),
        max_retries: 0,
        ..Config::default()
    }
}

/// `Attach::New`：**总是**新开一条落盘会话（`<ws>/.pie/sessions/chat-<戳>`），
/// 而且 `ws` 同时定了配置/scope 根与 workspace。
#[test]
fn open_new_creates_a_durable_session_under_the_workspace() {
    let _env = WsEnv::new();
    let dir = std::env::temp_dir().join(format!("pie-open-new-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ws = dir.join("ws");

    let p = Pie::from_config(open_cfg(&dir))
        .expect("建 Pie")
        .attach(&ws, Attach::New)
        .expect("open");
    let session_dir = p.session_dir().expect("立刻就有会话");
    assert!(
        session_dir.starts_with(ws.join(".pie").join("sessions")),
        "{session_dir:?}"
    );
    let id = crate::config::name_of(&session_dir);
    assert!(id.starts_with("chat-"), "自动名：{id}");
    assert_eq!(p.session_id().as_deref(), Some(id.as_str()));
    // 落盘会话：`durable == true`（暂存会话才是 false）
    assert_eq!(p.with_session(|s| s.is_durable()), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Attach::Id`：作用域根里没有就**新建在作用域根**；下一次同 id 就**载入同一目录**。
#[test]
fn open_id_creates_then_loads_the_same_dir() {
    let _env = WsEnv::new();
    let dir = std::env::temp_dir().join(format!("pie-open-id-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ws = dir.join("ws");

    let p = Pie::from_config(open_cfg(&dir))
        .expect("建 Pie")
        .attach(&ws, Attach::Id("c03"))
        .expect("新建");
    let first = p.session_dir().expect("有目录");
    assert_eq!(crate::config::name_of(&first), "c03");
    // 写盘（= 一条真会话）：否则第二次只是“同名新目录”
    p.with_session_mut(|s| s.save())
        .expect("有会话")
        .expect("save");
    drop(p);

    let again = Pie::from_config(open_cfg(&dir))
        .expect("建 Pie")
        .attach(&ws, Attach::Id("c03"))
        .expect("载入");
    assert_eq!(
        again.session_dir().as_deref(),
        Some(first.as_path()),
        "同一个目录"
    );

    // 带路径分隔符的名字 → 明确拒绝（要路径用 Attach::Dir）
    let e = Pie::from_config(open_cfg(&dir))
        .expect("建 Pie")
        .attach(&ws, Attach::Id("a/b"))
        .err()
        .expect("该拒")
        .to_string();
    assert!(e.contains("只接受纯名字"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Attach::Dir`：显式路径照用；旧版 `.jsonl` 文件 → 明确报错（不默默新建同名目录）。
#[test]
fn open_dir_uses_the_path_and_rejects_legacy_files() {
    let _env = WsEnv::new();
    let dir = std::env::temp_dir().join(format!("pie-open-dir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ws = dir.join("ws");
    let target = dir.join("somewhere").join("conv");

    let p = Pie::from_config(open_cfg(&dir))
        .expect("建 Pie")
        .attach(&ws, Attach::Dir(&target))
        .expect("按路径开");
    assert_eq!(p.session_dir().as_deref(), Some(target.as_path()));
    drop(p);

    let legacy = dir.join("old.jsonl");
    std::fs::write(&legacy, "{}\n").unwrap();
    let e = Pie::from_config(open_cfg(&dir))
        .expect("建 Pie")
        .attach(&ws, Attach::Dir(&legacy))
        .err()
        .expect("旧格式该拒")
        .to_string();
    assert!(e.contains("旧格式"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Attach::Latest`：同一个 ws 下没历史 → 新开一条；写盘之后再来 → 接上那一条。
#[test]
fn open_latest_creates_then_resumes_within_the_workspace() {
    let _env = WsEnv::new();
    let dir = std::env::temp_dir().join(format!("pie-open-latest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ws = dir.join("ws");

    let p = Pie::from_config(open_cfg(&dir))
        .expect("建 Pie")
        .attach(&ws, Attach::Latest)
        .expect("没历史 → 新开");
    let first = p.session_dir().expect("有目录");
    p.with_session_mut(|s| s.save())
        .expect("有会话")
        .expect("save");
    drop(p);

    // `latest_session` 靠 `header.cwd` 匹配 workspace；这里把会话文件里的 cwd 改成 ws，
    // 模拟“这条会话当初就是在 ws 里跑的”（测试进程 cwd 不在临时 ws 下）。
    let log = first.join(crate::entry::FILE);
    let text = std::fs::read_to_string(&log).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    if let Some(head) = lines.first_mut() {
        let mut v: Value = serde_json::from_str(head).unwrap();
        v["cwd"] = Value::String(ws.display().to_string());
        *head = v.to_string();
    }
    std::fs::write(&log, lines.join("\n") + "\n").unwrap();

    let again = Pie::from_config(open_cfg(&dir))
        .expect("建 Pie")
        .attach(&ws, Attach::Latest)
        .expect("接上");
    assert_eq!(
        again.session_dir().as_deref(),
        Some(first.as_path()),
        "接的是同一条"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `cwd(dir)`：只换**工具目录 + 提示词最深一层**，会话的家（ws / `session.path`）一个字不动。
#[test]
fn cwd_moves_the_tools_but_not_the_sessions_home() {
    let _env = WsEnv::new();
    let base = std::env::temp_dir().join(format!("pie-cwd-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (repo1, other) = (base.join("repo1"), base.join("other"));
    for dir in [&repo1, &other] {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
    }
    std::fs::write(repo1.join("AGENTS.md"), "HOME_RULE\n").unwrap();
    std::fs::write(other.join("AGENTS.md"), "OTHER_RULE\n").unwrap();
    let (repo1, other) = (repo1.canonicalize().unwrap(), other.canonicalize().unwrap());

    let p = Pie::from_config(open_cfg(&base))
        .expect("建 Pie")
        .attach(&repo1, Attach::New)
        .expect("开一条");
    let home = p.session_dir().expect("有落点");
    p.cwd(&other).expect("换目录");

    assert_eq!(
        p.config().workspace.as_deref(),
        Some(repo1.as_path()),
        "家（ws）不该跟着 cwd 走"
    );
    assert_eq!(p.session_dir().unwrap(), home, "会话不搬家");
    let prompt = p.system_prompt();
    assert!(
        prompt.contains("HOME_RULE") && prompt.contains("OTHER_RULE"),
        "提示词层 = [ws, cwd] 两段都得在：{prompt}"
    );
    assert!(
        prompt.contains(other.to_str().unwrap()),
        "运行时状态里的 cwd 也该换成新目录：{prompt}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// `attach(dir)`：`dir` 是**工具的工作目录**；项目根按 `project_root_markers` 往上推导
/// （`dir` 在 `repo/` 里且 `repo/.git` 在 → ws = repo，会话落 `repo/.pie/`）。
#[test]
fn attach_sets_the_tool_cwd_and_derives_the_workspace_from_it() {
    let _env = WsEnv::new();
    let base = std::env::temp_dir().join(format!("pie-attach-cwd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let sub = repo.join("deep").join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let (repo, sub) = (repo.canonicalize().unwrap(), sub.canonicalize().unwrap());

    let p = Pie::from_config(open_cfg(&base))
        .expect("建 Pie")
        .attach(&sub, Attach::New)
        .expect("开一条");
    assert_eq!(
        p.config().cwd.as_deref(),
        Some(sub.as_path()),
        "cwd = 给的 dir"
    );
    assert_eq!(
        p.config().workspace.as_deref(),
        Some(repo.as_path()),
        "ws 从 dir 推导"
    );
    assert!(
        p.session_dir()
            .expect("有落点")
            .starts_with(repo.join(".pie")),
        "会话落 ws 的 scope 根"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// 取消：① 在飞请求被立刻打断；② 取消后直接 `Cancelled`，不发请求。
#[tokio::test]
async fn cancel_stops_llm_and_agent() {
    let url = hanging_endpoint();
    let dir = std::env::temp_dir().join(format!("pie-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir);

    // ① 在飞：请求发出去了但服务端不回话 → 只有取消能解开
    let inflight = pie.clone();
    let task = tokio::spawn(async move { inflight.llm("hi", LlmOptions::default()).await });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    pie.cancel();
    let got = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("取消该立刻生效")
        .expect("任务没 panic");
    assert!(matches!(got, Err(Error::Cancelled)), "{got:?}");

    // ② 已经取消：直接 Cancelled（不发请求）
    assert!(pie.is_cancelled());
    assert!(matches!(
        pie.llm("hi", LlmOptions::default()).await,
        Err(Error::Cancelled)
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Prompt` 的几种写法都落到「user 一条」或「system+user 两条」。
#[test]
fn prompt_shapes() {
    let one = Prompt::from("hi").into_messages();
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].role, "user");
    assert_eq!(one[0].content_text(), "hi");

    let two = Prompt::system_user("sys", "user").into_messages();
    assert_eq!(two.len(), 2);
    assert_eq!(two[0].role, "system");
    assert_eq!(two[1].content_text(), "user");

    // `&String` / `String` 也认
    let s = "x".to_string();
    assert_eq!(Prompt::from(&s).into_messages().len(), 1);
    assert_eq!(Prompt::from(s).into_messages().len(), 1);
}

/// `json()` 的解析要容忍 ``` 围栏与前后废话（模型最常见的两种脏输出）。
#[test]
fn json_parsing_tolerates_fences_and_chatter() {
    #[derive(serde::Deserialize, PartialEq, Debug)]
    struct L {
        a: i32,
    }
    assert_eq!(parse_json::<L>(r#"{"a":1}"#).unwrap(), L { a: 1 });
    assert_eq!(
        parse_json::<L>("```json\n{\"a\":2}\n```").unwrap(),
        L { a: 2 }
    );
    assert_eq!(
        parse_json::<L>("好的，结果是：{\"a\":3} 以上。").unwrap(),
        L { a: 3 }
    );
    assert!(parse_json::<L>("完全不是 JSON").is_err());
}

/// `choose` 的解析：带序号符号 / 中文前缀 / 多余废话都得认出来。
#[test]
fn choice_parsing() {
    assert_eq!(parse_choice("2", 3), Some(1));
    assert_eq!(parse_choice("2)", 3), Some(1));
    assert_eq!(parse_choice("选项 2", 3), Some(1));
    assert_eq!(parse_choice("答案是 3。", 3), Some(2));
    assert_eq!(parse_choice("9", 3), None, "超范围");
    assert_eq!(parse_choice("不知道", 3), None);
}

/// `Pie::tools(..)` 是**设定**：`&str` 按 `--tools` 说明裁内置，`Registry` 直接用。
#[test]
fn tools_are_settable_two_ways() {
    let pie = pie();
    assert_eq!(
        pie.builtin_tools().names(),
        vec!["read", "edit", "writ", "bash"],
        "默认内置集不含 exec（要它得在名单里点名）"
    );
    // ① 说明式：只留 read（`ls` 这种名字是 shell 白名单，不是工具）
    assert_eq!(
        pie.clone().tools("read").resolved_tools().names(),
        vec!["read"]
    );
    // ② 直接给表：可以是一张自己攒的（含自定义工具），不受 spec 约束
    let custom = Registry::empty(HashMap::new()).with_tool::<crate::tools::Read>("read");
    assert_eq!(
        pie.clone().tools(custom).resolved_tools().names(),
        vec!["read"]
    );
    // 设过之后，新建的会话用的就是它（这里用可观测的副作用：`build_session` 里的工具集）
    let one = pie.clone().tools("read");
    assert_eq!(
        one.build_session(&one.inner.config, None).registry.names(),
        vec!["read"]
    );
    // 原来的 `Pie` 不受影响（builder 返回新 Pie）：仍是默认内置四件
    assert_eq!(pie.resolved_tools().names().len(), 4);
}

// ------------------------------------------------------------ 会话槽 + Chat

/// 新 `Pie` 上没有会话：只读入口返回空，要“动”会话的入口报 `NoConv`。
#[test]
fn fresh_pie_has_no_session() {
    let pie = pie();
    assert!(pie.history().is_empty());
    assert_eq!(pie.summary(), "");
    assert_eq!(pie.session_id(), None);
    assert_eq!(pie.session_dir(), None);
    assert!(matches!(pie.clear(), Err(Error::NoConv)));
    assert!(matches!(
        pie.compact(crate::context::CompactMode::Auto),
        Err(Error::NoConv)
    ));
    assert!(matches!(pie.on("*", |_| Ok(())), Err(Error::NoConv)));
}

/// 租借 / 归还：会话被占着时再租 → `Busy`；**丢掉租约就一定放回**（future 被 drop / panic 同理）。
#[tokio::test]
async fn session_lease_is_exclusive_and_auto_returns() {
    let pie = pie();
    {
        let _held = pie.lease().expect("空槽会现建一条");
        assert!(matches!(pie.chat("hi").run().await, Err(Error::Busy)));
    } // ← 租约在这里 drop
    assert!(
        pie.with_session(|s| s.messages.len()).is_some(),
        "drop 之后会话必须放回槽里（不能永久卡在 Busy）"
    );
}

/// `p.clone()` = 同一段对话的另一个入口；`persist` 返回的是**另一个** `Pie`（槽是新的）。
#[tokio::test]
async fn clone_shares_the_session_and_persist_makes_a_new_one() {
    let dir = std::env::temp_dir().join(format!("pie-chat-share-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let base = Pie::from_config(Config {
        storage: crate::config::Storage::at(&dir),
        ..Config::default()
    })
    .unwrap();

    let ws = dir.join("ws-shared");
    let a = base.clone().at(&ws).expect("落盘会话");
    let id = a.session_id().expect("有 id");
    assert!(id.starts_with("chat-"), "自动名：{id}");
    a.save().expect("写盘");
    let b = a.clone();
    assert_eq!(b.session_id(), Some(id.clone()), "clone 是同一个会话");

    // 再 `attach(New)` → **另一条**（不覆盖别人的历史）
    std::thread::sleep(std::time::Duration::from_millis(2)); // 自动名精度到微秒
    let a2 = base.clone().at(&ws).expect("再来一条");
    assert_ne!(a2.session_dir(), a.session_dir(), "每次 New 都是新目录");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 取消不粘滞（下一次 chat 照常），且**只往下传**（子停 → 父不动）。
#[tokio::test]
async fn cancel_is_not_sticky_and_propagates_downward_only() {
    let (url, _seen) = seq_endpoint(&["hello", "again"]);
    let dir = std::env::temp_dir().join(format!("pie-cancel-one-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir);

    // ① 先取消一次 → 下一次 chat 照常（`Chat` 开头会复位）
    pie.cancel();
    assert!(pie.is_cancelled());
    assert_eq!(
        pie.chat("hi").await.expect("不粘滞：下一次照常").text,
        "hello"
    );
    assert!(!pie.is_cancelled(), "链条跑完就回到未停状态");

    // ② 往上不传：子停 → 父不动
    let child = pie.fork(Inherit::None, Name::Auto).expect("派生");
    child.cancel();
    assert!(child.is_cancelled());
    assert!(!pie.is_cancelled(), "子停不能把父也停了");
    let _ = std::fs::remove_dir_all(&dir);
}
/// 带父历史的 fork 能继续跑（历史真的在），且 `at` 之后不能再换落点。
#[tokio::test]
async fn persist_after_fork_keeps_the_context() {
    let (url, _seen) = seq_endpoint(&["第一答"]);
    let dir = std::env::temp_dir().join(format!("pie-persist-fork-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir);
    let out = pie.chat("第一问").await.expect("跑完");
    assert_eq!(out.text, "第一答");

    let child = pie.fork(Inherit::Forked, Name::Auto).expect("fork");
    let texts: Vec<String> = child.history().iter().map(|m| m.content_text()).collect();
    assert!(
        texts.iter().any(|t| t == "第一问") && texts.iter().any(|t| t == "第一答"),
        "fork 带过来的历史不能丢：{texts:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `p.chat("a").chat("b")` 与逐次 `await` **等价**：两种写法都支持，历史都累积。
#[tokio::test]
async fn chat_chains_and_steps_are_equivalent() {
    let (url, _seen) = seq_endpoint(&["A", "B", "A", "B"]);
    let dir = std::env::temp_dir().join(format!("pie-chat-chain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let base = pie_at(&url, &dir);

    // ① 攒一次跑一次
    let out = base.chat("a").chat("b").await.expect("跑完");
    assert_eq!(out.texts, vec!["A", "B"]);
    assert_eq!(out.text, "B");
    assert_eq!(out.steps, 2, "两轮");
    let roles: Vec<String> = base
        .history()
        .iter()
        .map(|m| format!("{}:{}", m.role, m.content_text()))
        .collect();
    assert_eq!(roles.len(), 5, "{roles:?}");
    assert_eq!(roles[3..], ["user:b", "assistant:B"], "{roles:?}");
    assert_eq!(base.usage().calls, 2, "也记到了 Pie 上");

    // ② 逐次跑（另一条会话）→ 同样的结果
    let p2 = pie_at(&url, &dir.join("b"));
    assert_eq!(p2.chat("a").await.unwrap().text, "A");
    assert_eq!(p2.chat("b").await.unwrap().text, "B");
    assert_eq!(p2.history().len(), 5);
    let _ = std::fs::remove_dir_all(&dir);
}
/// `then` 是**循环体**：返回 `Some` 就注入一条 user 再跑一轮，`None` 结束这一段。
#[tokio::test]
async fn chat_then_stage_loops_until_none() {
    let (url, _seen) = seq_endpoint(&["A", "STOP"]);
    let dir = std::env::temp_dir().join(format!("pie-chat-then-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir);

    let mut seen = Vec::new();
    let out = pie
        .chat("a")
        .then(|_, r| async move {
            if r.answer == "STOP" {
                None
            } else {
                Some(format!("用 {} 接着", r.answer))
            }
        })
        .max_turns(5)
        .on_turn(|r| seen.push((r.index, r.answer.clone())))
        .await
        .expect("跑完");

    assert_eq!(out.texts, vec!["A", "STOP"], "返回 None 后这一段结束");
    assert_eq!(
        seen,
        vec![(0, "A".into()), (1, "STOP".into())],
        "index 0 起"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
/// 链首不能是 `then`：它拿的是"刚跑完那一轮"的编号与答复，没有过回合时那条是假的。
#[tokio::test]
async fn a_chain_must_start_with_chat() {
    let (url, _seen) = seq_endpoint(&["A"]);
    let dir = std::env::temp_dir().join(format!("pie-chat-first-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir);

    let ok = pie.chat("a").chat("b").max_turns(2).await.expect("正常链");
    assert_eq!(ok.texts.len(), 2, "{:?}", ok.texts);
    // 真·链首是 then
    let err = Chat::new(pie.clone())
        .then(|_, _r| async move { Some("x".to_string()) })
        .max_turns(2)
        .await
        .expect_err("链首不能是 then");
    assert!(
        matches!(err, Error::Args(ref m) if m.contains("第一步必须是")),
        "{err:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `then` 重复同一句（`Some` 里给常量）：每轮都追加一条 user，历史继续累积。
#[tokio::test]
async fn then_repeats_until_none() {
    let (url, _seen) = seq_endpoint(&["多 2 个", "多 1 个", "已无新增"]);
    let dir = std::env::temp_dir().join(format!("pie-chat-repeat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir);

    let mut rounds = 0;
    let out = pie
        .chat("扩容")
        .then(|_, r| async move {
            if r.answer.contains("已无新增") {
                None
            } else {
                Some("扩容".to_string())
            }
        })
        .max_turns(6)
        .on_turn(|_| rounds += 1)
        .await
        .expect("三次回放");
    assert_eq!(out.texts, vec!["多 2 个", "多 1 个", "已无新增"]);
    assert_eq!(out.text, "已无新增");
    assert_eq!(out.steps, 3, "三个回合");
    assert_eq!(pie.history().len(), 7, "system + 3×(user+assistant)");
    assert_eq!(rounds, 3, "on_turn 每回合一次");
    let _ = std::fs::remove_dir_all(&dir);
}
// ------------------------------------------------------------ 运行时视图 / 严格读历史

/// `ephemeral()` 给的是**无会话**的运行时视图：同一时刻开几条也不会共享会话槽
/// （扇出时每条样本得是独立对话，不能都写进同一条）。
#[tokio::test]
async fn ephemeral_pies_do_not_share_the_session_slot() {
    let pie = pie();
    let views: Vec<(Option<String>, Option<String>)> = (0..2)
        .map(|_| {
            let p = pie.ephemeral();
            (
                p.session_id(),
                p.session_dir().map(|d| d.display().to_string()),
            )
        })
        .collect();
    assert_eq!(
        views,
        vec![(None, None), (None, None)],
        "视图不该带会话/目录"
    );
    assert!(
        pie.session_id().is_none(),
        "父 Pie 自己也不该因为派生视图而建会话"
    );
}

/// `history()` 分不清“忙”和“没有会话”，`try_history()` 分得清。
#[tokio::test]
async fn try_history_distinguishes_busy_from_empty() {
    let pie = pie();
    assert!(matches!(pie.try_history(), Err(Error::NoConv)));
    assert!(pie.history().is_empty());

    let held = pie.lease().expect("建会话");
    assert!(matches!(pie.try_history(), Err(Error::Busy)));
    assert!(pie.history().is_empty(), "忙时普通版返回空");
    drop(held);
    assert!(pie.try_history().is_ok(), "还回来之后就能读了");
}

// ------------------------------------------------------------ spawn / Inherit / Budget

/// `Chat` 每轮发一条 `tracing` 事件（`target = "pie::chat"`，字段：round/steps/elapsed_ms）。
///
/// 这条用例同时是“别把事件删了”的保险丝：库只发事件、**不装 subscriber**（装是应用的事）。
///
/// ⚠ 必须用 `set_global_default`（进程级）：thread-local 的 `set_default` 救不回“别的用例
/// 已经在没有 subscriber 时打过这条 callsite、interest 被缓存成 never”的情形 —— 那个坑让
/// 这个用例单跑绿、全量跑红。
#[tokio::test]
async fn chat_emits_tracing_events() {
    // 共享的进程级 sink（全量跑时别的用例也会打印东西 → 每次先 clear）
    let buf = crate::test_trace::capture_clear();

    // 一条最小对话：tape 里已录好这一问一答
    let dir = std::env::temp_dir().join(format!("pie-trace-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (url, _seen) = seq_endpoint(&["R0"]);
    let pie = pie_at(&url, &dir);

    pie.chat("打个招呼").await.expect("一回合");

    let text = crate::test_trace::text(&buf);
    assert!(text.contains("回合完成"), "事件没发出来：\n{text}");
    assert!(text.contains("pie::chat"), "target 不对：\n{text}");
}

/// 派生 Pie **共享同一本用量账**：批在跑的时候（每条 item 拿到的是派生句柄）调用
/// 也要记到根上 —— 否则 `Stats.calls/tokens_*` 恒为 0（2026-11-24 实测：跑 20 次调用、
/// `<Stats … calls=0>`）。
#[tokio::test]
async fn derived_pies_share_the_usage_ledger() {
    let pie = pie();
    let before = pie.usage().calls;
    let view = pie.ephemeral();
    // 直接记一笔（不联网）：走的是同一条 `record_usage`
    view.inner.record_usage(&crate::llm::Usage {
        prompt_tokens: Some(7),
        ..Default::default()
    });
    assert_eq!(pie.usage().calls, before + 1, "派生句柄的调用要记到根上");
    assert_eq!(pie.usage().prompt_tokens, Some(7));
}

/// 同一毫秒里连续 `fork` → **各自独立的子会话目录**。
///
/// 回归：`fork` 的 key 以前只有毫秒（`fork-<millis>`），并发扇出（造夹具时
/// `file_concurrency=5` 一起 fork）常撞进同一个 `children/` 目录 —— 会话文件互相覆盖，
/// 转录快照（`pie-transcript-<hash>.jsonl`）也争同一个路径，报
/// 并发扇出（同一毫秒）也不会撞目录。
///
/// 同时钉住 `Name::Auto` 的名字形状：`fork-<毫秒>-<序号>`（`children/` 下一眼看出是派生出来的）。
#[tokio::test]
async fn forks_in_the_same_millisecond_get_distinct_dirs() {
    let dir = std::env::temp_dir().join(format!("pie-fork-key-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = Pie::from_config(Config {
        storage: crate::config::Storage::at(&dir),
        ..Config::default()
    })
    .unwrap()
    .at(&dir.join("ws"))
    .expect("落点");

    let mut seen = Vec::new();
    for _ in 0..5 {
        let child = pie.fork(Inherit::None, Name::Auto).expect("fork");
        let _ = child.history(); // 懒建：读历史就把会话建出来
        seen.push(child.session_dir());
    }
    let dirs: Vec<_> = seen.into_iter().map(|d| d.expect("有目录")).collect();
    let unique: std::collections::HashSet<_> = dirs.iter().collect();
    assert_eq!(unique.len(), dirs.len(), "撞了：{dirs:?}");
    for dir in &dirs {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("fork-"),
            "`Name::Auto` 的形状：{name}（{dir:?}）"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 子会话目录在**父会话目录**下面：`<父>/children/<key>`。
#[tokio::test]
async fn children_live_under_the_parent_session() {
    let (url, _seen) = seq_endpoint(&["R0"]);
    let dir = std::env::temp_dir().join(format!("pie-children-dir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir)
        .at(&dir.join("ws-parent"))
        .expect("建父会话");

    // 子会话就用 `fork(Inherit::None, Name::Id(名字))` 派生（扇出时每条样本一个名字）。
    let child = pie
        .fork(Inherit::None, Name::Id("a"))
        .expect("fork 一个子会话");
    child.chat("为 a 做 task").await.expect("一条子任务");

    let child_dir = child.session_dir().expect("父落盘 → 子有目录");
    let parent_dir = pie.session_dir().expect("父会话有目录");
    assert_eq!(
        child_dir,
        parent_dir.join("children").join("a"),
        "子会话必须在**父会话目录**下面：{}",
        child_dir.display()
    );

    // **账本可见性**（2026-12-09）：子会话要写 `custom{runtime}`（带 `inline` 与逻辑全名
    // `parent`）并持 `.running` 租约 —— 否则 `/task`、`/tab`、`/info` 根本看不到它。
    // 租约跟着**句柄**走，所以这里另 fork 一个攥着不 drop。
    let kid = pie
        .fork(Inherit::None, Name::Id("kid"))
        .expect("fork 一个子会话");
    let kid_dir = kid.session_dir().expect("子会话有目录");
    let found = crate::tools::hub::task::walk(&parent_dir.join("children"))
        .into_iter()
        .find(|f| f.session_dir == kid_dir)
        .expect("子会话该出现在账本里");
    assert!(found.inline, "SDK 建的子会话是**进程内**的");
    assert!(found.alive(), "句柄还攥着 → 租约该 held");
    assert!(
        found.full().ends_with("/kid"),
        "逻辑全名该拼出父前缀：{}",
        found.full()
    );
    // 句柄丢掉 → 租约释放（“跑完了”）
    drop(kid);
    let after = crate::tools::hub::task::walk(&parent_dir.join("children"))
        .into_iter()
        .find(|f| f.session_dir == kid_dir)
        .expect("记录还在（历史可复盘）");
    assert!(!after.alive(), "句柄没了就不该再算‘在跑’");

    // **`/cancel` 护栏**：进程内子会话的 pid 是宿主的 —— `signal()` 必须拒绝，不能 killpg
    let tasks: std::sync::Arc<crate::tools::hub::task::Tasks> = Default::default();
    let err = crate::tools::hub::task::signal(
        "kid",
        &tasks,
        &parent_dir.join("children"),
        crate::cancel::SIGINT,
    )
    .expect_err("进程内子会话不能发信号");
    assert!(err.contains("进程内"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}
/// `.tools(..)` 是**从这一步起**换工具集，且不消耗回合。
#[tokio::test]
async fn chat_tools_switch_from_that_step_on() {
    let (url, _seen) = seq_endpoint(&["A", "B"]);
    let dir = std::env::temp_dir().join(format!("pie-chat-tools-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir);

    let out = pie
        .chat("一")
        .tools("read")
        .chat("二")
        .await
        .expect("两回合都跑");
    assert_eq!(out.texts, vec!["A", "B"], "Tools 步不消耗回合");
    assert_eq!(out.steps, 2);
    // 换工具**真的落到了这次对话的会话上**
    let names: Vec<String> = pie
        .with_session(|s| s.registry.names().iter().map(|n| n.to_string()).collect())
        .expect("会话还在槽里");
    assert_eq!(names, vec!["read".to_string()], "{names:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
// ---------------------------------------------------------------- send（agent ↔ agent）

/// 父 → 子：子在自己的下一个 apply point 看到这句话（落成带 `source` 的 user 消息）。
#[tokio::test]
async fn send_reaches_a_child_at_its_next_step() {
    let (url, _seen) = seq_endpoint(&["子回一", "子回二"]);
    let dir = std::env::temp_dir().join(format!("pie-send-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let parent = pie_at(&url, &dir).at(&dir.join("ws")).expect("父会话");
    let child = parent
        .fork(Inherit::None, Name::Auto)
        .expect("fork 立刻建会话");
    let key = child
        .session_dir()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .expect("子会话有目录");
    child.chat("先跑一轮").await.expect("子会话建起来");

    let id = parent.send(&key, "父说的话").await.expect("投递");
    assert_eq!(id, 1, "收件箱 id 从 1 起");

    child.chat("再跑一轮").await.expect("第二轮");
    let hist = child.history();
    let got = hist
        .iter()
        .find(|m| m.content_text() == "父说的话")
        .expect("子历史里应当有这句话");
    assert!(
        matches!(&got.source, Some(crate::inbox::Source { .. })),
        "来源要标成 agent：{:?}",
        got.source
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Name::Id` + `recv`：有名字的子会话；成员自己等活、拿到后当作这一轮的提问。
#[tokio::test]
async fn fork_with_a_name_and_recv() {
    let (url, _seen) = seq_endpoint(&["ok"]);
    let dir = std::env::temp_dir().join(format!("pie-team-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let lead = pie_at(&url, &dir).at(&dir.join("ws")).expect("lead");
    let writer = lead
        .fork(Inherit::None, Name::Id("writer"))
        .expect("fork 有名子会话");
    let name = writer
        .session_dir()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .expect("子会话目录");
    assert_eq!(name, "writer", "名字就是目录名（团队里按名字寻址）");

    // 名字是身份：再 fork 同一个名字 → 明确报错，不悄悄覆盖
    let e = match lead.fork(Inherit::None, Name::Id("writer")) {
        Ok(_) => panic!("重名要被拒"),
        Err(e) => e.to_string(),
    };
    assert!(e.contains("已经有会话"), "{e}");

    // 成员等活：没消息 → 超时返回 None
    assert!(
        writer
            .recv(std::time::Duration::from_millis(50))
            .await
            .is_none(),
        "空收件箱要超时"
    );
    // 派活 → 成员取走（**消费**），并带回来源
    lead.send("writer", "写开头").await.expect("投递");
    let got = writer
        .recv(std::time::Duration::from_secs(2))
        .await
        .expect("收到");
    assert_eq!(got.messages[0].content_text(), "写开头");
    assert_eq!(
        Some(got.from.session.clone()),
        lead.session_id(),
        "来源是父会话的 id"
    );
    assert!(
        writer
            .recv(std::time::Duration::from_millis(50))
            .await
            .is_none(),
        "取走之后收件箱空了"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 子 → 父（反方向）：父的下一轮能看到，并且**不算用户轮次**（agent 说的话）。
#[tokio::test]
async fn a_child_can_send_back_to_the_parent() {
    let (url, _seen) = seq_endpoint(&["父回一", "父回二"]);
    let dir = std::env::temp_dir().join(format!("pie-send-back-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let parent = pie_at(&url, &dir).at(&dir.join("ws")).expect("父会话");
    let child = parent.fork(Inherit::None, Name::Auto).expect("fork");
    parent.chat("先跑一轮").await.expect("父会话建起来");
    child.chat("子先跑一轮").await.expect("子会话建起来");

    let parent_key = parent
        .session_dir()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .expect("父会话目录");
    // 子按"根"的路径找父：先把父会话登记进路由（它建会话时已经登记过）
    child
        .send(&parent_key, "子汇报：做完了")
        .await
        .expect("子给父发");

    let before = parent.steps();
    parent.chat("父跑第二轮").await.expect("第二轮");
    assert_eq!(parent.steps(), before + 1, "只多问了一次模型");
    assert!(
        parent
            .history()
            .iter()
            .any(|m| m.content_text().contains("子汇报")),
        "父的历史里应当有子的汇报"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 每次调用的用量落在**那条 assistant 消息**上（对齐 pi 的 `AssistantMessage.usage`）：
/// 会话级 `UsageTracker` 是"token 只留最近一次"的聚合，答不了"这一轮花了多少"。
#[tokio::test]
async fn each_reply_carries_its_own_usage() {
    let (url, _seen) = seq_endpoint(&["答一", "答二"]);
    let dir = std::env::temp_dir().join(format!("pie-msg-usage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir).at(&dir.join("ws")).expect("会话");
    pie.chat("问一").await.expect("第一轮");
    pie.chat("问二").await.expect("第二轮");

    let hist = pie.history();
    let replies: Vec<_> = hist.iter().filter(|m| m.role == "assistant").collect();
    assert_eq!(replies.len(), 2, "{hist:?}");
    for r in &replies {
        let usage = r
            .usage
            .as_ref()
            .unwrap_or_else(|| panic!("每条回复都带自己的用量"));
        assert!(usage.prompt_tokens.is_some(), "{usage:?}");
    }
    // 只进会话文件：请求体里没有
    assert!(replies[0].to_api().get("usage").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// system prompt 是**分节**的：`chat(messages)` 的整份覆盖只有 `preamble` 一节，
/// 正常路径则是 `preamble` / (`project_context` / `memory` / `addendum`) / `runtime`。
#[tokio::test]
async fn system_prompt_is_sectioned() {
    let (url, _seen) = seq_endpoint(&["ok"]);
    let dir = std::env::temp_dir().join(format!("pie-prompt-sections-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("ws")).unwrap();
    std::fs::write(dir.join("ws").join("AGENTS.md"), "项目约定").unwrap();

    let pie = pie_at(&url, &dir).at(&dir.join("ws")).expect("会话");
    let names: Vec<String> = pie.system_sections().into_iter().map(|(n, _)| n).collect();
    assert_eq!(
        names,
        vec!["preamble", "project_context", "runtime"],
        "{names:?}"
    );
    let text = pie.system_prompt();
    assert!(text.starts_with("你是 pie"), "{text}");
    assert!(text.contains("<project_instructions path="), "{text}");
    assert!(text.contains("<runtime>"), "{text}");

    // `chat(messages)` 的 system → 整份照抄：只有 preamble，且渲染里没有 tag
    pie.chat(vec![Message::system("你是评审"), Message::user("看这段")])
        .await
        .expect("跑一轮");
    assert_eq!(pie.system_prompt(), "你是评审");
    let names: Vec<String> = pie.system_sections().into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, vec!["preamble"], "{names:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `Pie::memory(true/false)`：记忆那一节进不进提示词（`AGENTS.md` / `SYSTEM.md` 照旧）。
#[test]
fn memory_switch_knocks_the_section_out_of_the_prompt() {
    let dir = std::env::temp_dir().join(format!("pie-memory-off-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("AGENTS.md"), "项目约定").unwrap();
    std::fs::write(ws.join("MEMORY.md"), "项目记忆").unwrap();
    let storage = crate::config::Storage::at(dir.join("data"));
    storage.ensure_global_memory();

    let build = |on: bool| {
        let pie = Pie::from_config(Config {
            storage: storage.clone(),
            api_key: "test".to_string(),
            ..Config::default()
        })
        .expect("建 Pie")
        .memory(on)
        .at(&ws)
        .expect("会话");
        pie.system_prompt()
    };
    let on = build(true);
    assert!(on.contains("项目记忆"), "打开就有：{on}");
    assert!(on.contains("memory_file"), "{on}");

    let off = build(false);
    assert!(!off.contains("项目记忆"), "记忆那节要整块不见：{off}");
    assert!(!off.contains("memory_file"), "全局记忆也不读：{off}");
    assert!(off.contains("项目约定"), "AGENTS.md 不受影响：{off}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 结构化拒绝：未知目标 / 自己 / 尾巴不是 user / 夹带 assistant。
#[tokio::test]
async fn send_rejects_the_dangerous_shapes() {
    let dir = std::env::temp_dir().join(format!("pie-send-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = Pie::from_config(Config {
        storage: crate::config::Storage::at(&dir),
        ..Config::default()
    })
    .unwrap()
    .at(&dir.join("ws"))
    .expect("会话");

    // 未知目标
    let e = pie
        .send("nobody", "hi")
        .await
        .expect_err("找不到")
        .to_string();
    assert!(e.contains("找不到"), "{e}");

    // 尾巴不是 user
    let e = pie
        .send(
            "nobody",
            vec![Message::user("a"), Message::system("只准说中文")],
        )
        .await
        .expect_err("尾巴必须是 user")
        .to_string();
    assert!(e.contains("最后一条必须是 user"), "{e}");

    // `system` + `user` 是合法形状（过了校验，随后因"找不到目标"失败）
    let e = pie
        .send(
            "nobody",
            vec![Message::system("只准说中文"), Message::user("喵")],
        )
        .await
        .expect_err("目标是编的")
        .to_string();
    assert!(e.contains("找不到"), "{e}");

    // assistant / tool 一律不收
    let e = pie
        .send("nobody", vec![Message::assistant("我改好了")])
        .await
        .expect_err("不收 assistant")
        .to_string();
    assert!(e.contains("只收 system / user"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `p.tools(..)` 对**已有**会话也生效（不再只在"新会话"上生效）。
///
/// 会话各自持一份 `Registry`：不同步的话 `p.tools("read").chat(..)` 会被静默忽略
/// （请求里还是旧的那套），这是 2026-11-29 修掉的坑。
#[tokio::test]
async fn pie_tools_apply_to_an_existing_session() {
    let dir = std::env::temp_dir().join(format!("pie-pie-tools-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (url, seen) = recording_endpoint();
    let pie = pie_at(&url, &dir);

    // 第一回合：默认五件套（请求里有 bash）
    pie.clone()
        .stream(false)
        .chat("一")
        .await
        .expect("第一回合");
    // 第二次：`p.tools("read")` 之后同样一条会话
    pie.clone()
        .stream(false)
        .tools("read")
        .chat("二")
        .await
        .expect("第二回合");
    // 第三次：`p.tools("")` = 无工具
    pie.clone()
        .stream(false)
        .tools("")
        .chat("三")
        .await
        .expect("第三回合");

    let bodies = seen.lock_ok();
    assert_eq!(bodies.len(), 3, "{bodies:?}");
    assert!(bodies[0].contains("\"name\":\"bash\""), "{}", bodies[0]);
    let second = &bodies[1];
    assert!(second.contains("\"name\":\"read\""), "{second}");
    assert!(
        !second.contains("\"name\":\"bash\""),
        "从 tools(\"read\") 起只剩 read：{second}"
    );
    let third = &bodies[2];
    assert!(
        !third.contains("\"name\":\"read\""),
        "tools(\"\") = 一个工具都没有：{third}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Inherit::Brief`：经验包被拼进**子会话的 system prompt**（前缀对所有子任务相同）。
#[test]
fn fork_with_brief_injects_into_system_prompt() {
    let pie = pie();
    let brief = Brief::new("规则：每条 task 必须有失败模式。");
    let child = pie.fork(Inherit::Brief(&brief), Name::Auto).expect("派生");
    let sys = child
        .history()
        .first()
        .map(|m| m.content_text())
        .unwrap_or_default();
    assert!(
        sys.contains("每条 task 必须有失败模式"),
        "system 里没有 brief"
    );
    // 父的 system 不该被污染（brief 只进子会话）
    assert!(pie.history().is_empty());

    // Forked 与 None 都是空历史起步（父没历史时）
    assert_eq!(
        pie.fork(Inherit::None, Name::Auto).unwrap().history().len(),
        1
    );
    assert_eq!(
        pie.fork(Inherit::Forked, Name::Auto)
            .unwrap()
            .history()
            .len(),
        1
    );
}

// ------------------------------------------------------------ 在飞中断 / 并发 / 取消传播 / 前缀一致

/// 本地“**记录请求体**”的端点：读完整请求，回一条固定的非流式 OpenAI 响应。
///
/// 用它断言“客户端到底发了什么”（`response_format` / `tools` / `temperature`），不联网。
fn recording_endpoint() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = std::sync::Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let sink = std::sync::Arc::clone(&sink);
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                    if head.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&head).to_lowercase();
                let len: usize = text
                    .split("content-length:")
                    .nth(1)
                    .and_then(|s| s.split("\r\n").next())
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                let _ = stream.read_exact(&mut body);
                sink.lock_ok()
                    .push(String::from_utf8_lossy(&body).into_owned());
                let payload = r#"{"id":"stub","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"{}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    (format!("http://{addr}/"), seen)
}

/// 本地端点：**按顺序**回话（第 n 个请求回 `replies[n]`，用完就一直回最后一条）。
///
/// 取代了旧的 tape：`Chat` 的回合是流式的，所以这里直接吐 SSE。
/// 用例里只关心"第几轮说了什么"，不关心请求体。
fn seq_endpoint(replies: &[&str]) -> (String, Arc<Mutex<Vec<usize>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let replies: Vec<String> = replies.iter().map(|r| (*r).to_string()).collect();
    let replies = Arc::new(replies);
    let count = Arc::new(Mutex::new(Vec::<usize>::new()));
    let count2 = Arc::clone(&count);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let replies = Arc::clone(&replies);
            let count = Arc::clone(&count2);
            std::thread::spawn(move || {
                // 读干净请求（不读完就 close 会被回 RST）
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                    if head.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&head).to_lowercase();
                let len: usize = text
                    .split("content-length:")
                    .nth(1)
                    .and_then(|s| s.split("\r\n").next())
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                let _ = stream.read_exact(&mut body);
                let n = {
                    let mut c = count.lock_ok();
                    c.push(body.len());
                    c.len() - 1
                };
                let reply = replies
                    .get(n)
                    .or_else(|| replies.last())
                    .cloned()
                    .unwrap_or_default();
                let chunk = serde_json::json!({"choices":[{"index":0,"delta":{"content": reply}}]});
                let finish = serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                                                    "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
                let payload = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    (format!("http://{addr}/"), count)
}

/// `Pie::llm` 默认不带 `response_format`；`Pie::json::<T>` 才带（两者都是无会话调用）。
#[tokio::test]
async fn llm_and_json_send_the_right_response_format() {
    let (url, seen) = recording_endpoint();
    let dir = std::env::temp_dir().join(format!("pie-llm-format-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir);

    let got = pie
        .llm(
            "列一下",
            LlmOptions {
                max_tokens: Some(16),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(got.content, "{}");
    assert!(
        !seen.lock_ok()[0].contains("json_object"),
        "普通调用不该开 JSON 模式"
    );
    assert!(seen.lock().unwrap()[0].contains("\"max_tokens\":16"));

    // `json::<T>`：请求体必须带 `response_format`
    let v: Value = pie
        .json::<Value>("列一下", LlmOptions::default())
        .await
        .unwrap();
    assert_eq!(v, Value::Object(Default::default()));
    assert!(
        seen.lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("\"json_object\""),
        "json::<T> 要带 response_format"
    );

    // 显式 `response_format` 的 `llm` 也一样
    pie.llm(
        "列一下",
        LlmOptions {
            response_format: ResponseFormat::JsonObject,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        seen.lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("\"json_object\"")
    );
    let _ = std::fs::remove_dir_all(&dir);
}
/// 本地“挂住”的端点：把请求读完就**再也不回话**（连接一直开着）。
///
/// 用来测「在飞中断」：客户端会卡在读响应上，只有取消能把它解开；
/// 同时也测了“取消必须落到会话自己的信号上”这条（不然 `stop()` 只会一直等）。
fn hanging_endpoint() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            std::thread::spawn(move || {
                // 先把整个请求读干净：留着未读入站数据就 close，内核会回 RST
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                    if head.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&head).to_lowercase();
                let len: usize = head
                    .split("content-length:")
                    .nth(1)
                    .and_then(|s| s.split("\r\n").next())
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                let _ = stream.read_exact(&mut body);
                let _ = stream.write_all(b""); // 不回任何东西
                let _ = stream.flush();
                // 挂着（测试结束时进程退出，线程一起没）
                std::thread::sleep(std::time::Duration::from_secs(30));
            });
        }
    });
    format!("http://{addr}/")
}

/// 指向假端点的 `Pie`（不重试，数据根在临时目录）。
fn pie_at(base_url: &str, dir: &std::path::Path) -> Pie {
    Pie::from_config(Config {
        storage: crate::config::Storage::at(dir),
        api_key: "test".to_string(),
        base_url: base_url.to_string(),
        max_retries: 0,
        ..Config::default()
    })
    .expect("建 Pie")
}

/// 等到会话真的被某条对话流占住（`Busy`），最多等 2 秒。
async fn wait_until_busy(pie: &Pie) {
    for _ in 0..200 {
        if matches!(pie.try_history(), Err(Error::Busy)) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("2 秒内没进到回合里");
}

/// `p.cancel()` 只停**这一支**：在飞的请求被打断 → `Cancelled`，会话归还、下一次 `chat` 照常。
#[tokio::test]
async fn stop_interrupts_an_inflight_turn() {
    let dir = std::env::temp_dir().join(format!("pie-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = pie_at(&hanging_endpoint(), &dir)
        .at(&dir.join("ws-stop"))
        .unwrap();

    let task = {
        let p = p.clone();
        tokio::spawn(async move { p.chat("卡住的请求").run().await.map(|o| o.text) })
    };
    wait_until_busy(&p).await;
    // 再等一会儿：让它真的进到 HTTP 请求里（假端点不回话 → 会一直卡着）。
    // 这条断言是关键——否则测到的只是「回合开头那次取消检查」，不是**在飞打断**。
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!task.is_finished(), "请求应当仍卡在端点那里");

    p.cancel();
    let got = tokio::time::timeout(std::time::Duration::from_secs(10), task)
        .await
        .expect("stop() 之后必须很快返回（不然就是取消没落到会话上）")
        .expect("任务不该 panic");
    assert!(matches!(got, Err(Error::Cancelled)), "{got:?}");

    // 会话被归还（RAII），而且下一回合能继续用（`stop` 不是粘滞的）
    assert!(p.try_history().is_ok(), "stop 之后会话要还回来");
    assert!(
        p.is_cancelled(),
        "stop 之后处于“停”的状态（下一次 chat 会把它复位）"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 同一条会话同一时刻只跑一条对话流：第二条立刻 `Busy`（不排队、不静默串行）。
#[tokio::test]
async fn second_chat_gets_busy_while_the_first_runs() {
    let dir = std::env::temp_dir().join(format!("pie-busy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = pie_at(&hanging_endpoint(), &dir)
        .at(&dir.join("ws-busy"))
        .unwrap();

    let first = {
        let p = p.clone();
        tokio::spawn(async move { p.chat("第一条").run().await.map(|o| o.text) })
    };
    wait_until_busy(&p).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!first.is_finished(), "第一条应当还卡在请求里");

    // `p.clone()` 是同一段对话的另一个入口 → 撞上 Busy
    match p.chat("第二条").run().await {
        Err(Error::Busy) => {}
        other => panic!("应当 Busy，实际：{:?}", other.map(|o| o.text)),
    }

    p.cancel();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), first).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// `p.cancel()` 传得到子任务（子会话共享同一个取消信号）→ 在飞的子回合立刻收场。
#[tokio::test]
async fn cancel_propagates_to_children() {
    let dir = std::env::temp_dir().join(format!("pie-child-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = pie_at(&hanging_endpoint(), &dir);

    let child = p
        .fork(Inherit::None, Name::Id("a"))
        .expect("fork 一个子会话");
    let running = {
        let child = child.clone();
        tokio::spawn(async move { child.chat("干活").await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(!running.is_finished(), "子任务应当还卡在请求里");

    p.cancel();
    let got = tokio::time::timeout(std::time::Duration::from_secs(10), running)
        .await
        .expect("取消后必须很快返回（子任务真的被打断了）")
        .expect("任务本身不该 panic");
    assert!(
        got.is_err(),
        "被取消的子回合应当是 Err，实际：{:?}",
        got.map(|o| o.text)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `Inherit::Brief` 的**同前缀**性质：同一份 brief 派出的子任务，system prompt 逐字节相同
/// （brief 段对所有子任务一致，每条不同的东西只该出现在最后那句 prompt 里）。
#[test]
fn brief_children_share_the_same_system_prompt() {
    let pie = pie();
    let brief = Brief::new("## 规则\n每条 task 必须有失败模式。");
    let a = pie.fork(Inherit::Brief(&brief), Name::Auto).expect("a");
    let b = pie.fork(Inherit::Brief(&brief), Name::Auto).expect("b");
    // 比 **addendum 那一节**（brief 就落在那儿），不比整份：整份里还有 `runtime`（cwd），
    // 而别的用例会改进程 cwd —— 那样这条断言会在并行跑时偶发失败。
    let addendum = |p: &Pie| {
        p.system_sections()
            .into_iter()
            .find(|(name, _)| name == crate::config::ADDENDUM)
            .map(|(_, text)| text)
            .unwrap_or_default()
    };
    assert_eq!(
        addendum(&a),
        addendum(&b),
        "同一份 brief → 同一段 addendum（同前缀 → 缓存命中）"
    );
    assert!(addendum(&a).contains("每条 task 必须有失败模式"));
    // 与没有 brief 的会话确实不同（brief 真的进去了），且父会话不受影响
    let plain = pie.build_session(&pie.inner.config, None);
    assert_ne!(
        a.history()[0].content_text(),
        plain.messages[0].content_text()
    );
    assert!(pie.history().is_empty(), "父不该被 fork 影响");
}

/// 经验包快照：`<子会话>/brief/<sha8>.md`（内容寻址 → 同版 brief 的子任务共享一个文件），
/// 子会话 header 里报出 sha —— 产物因此能回答"是哪版经验生成的"。
#[tokio::test]
async fn brief_snapshot_is_written_and_reported() {
    let dir = std::env::temp_dir().join(format!("pie-brief-sha-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let brief = Brief::new("规则：场景必须含失败模式");
    let (url, _seen) = seq_endpoint(&["R0"]);
    let pie = pie_at(&url, &dir)
        .at(&dir.join("ws-brief-p"))
        .expect("建父会话");

    let child = pie
        .fork(Inherit::Brief(&brief), Name::Id("a"))
        .expect("fork 一条子会话");
    child.chat("为 a 做 task").await.expect("一条子任务");
    let sha = child
        .with_session(|s| s.journal.header.brief.as_ref().map(|b| b.sha.clone()))
        .flatten()
        .expect("应当报出 brief sha");
    assert_eq!(sha.len(), 8, "{sha}");
    let child_dir = child.session_dir().expect("子会话应当落盘");
    let snap = child_dir.join("brief").join(format!("{sha}.md"));
    assert!(snap.exists(), "缺快照：{}", snap.display());
    assert!(std::fs::read_to_string(&snap).unwrap().contains("失败模式"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `brief()`：没有历史就没有可蒸馏的东西。
#[tokio::test]
async fn brief_needs_history() {
    let pie = pie();
    assert!(matches!(pie.brief(500).await, Err(Error::NoConv)));
}

/// `then` 收 async 闭包（`|pie, r| async move { … }`），也收"立刻完成"的 future。
#[tokio::test]
async fn then_accepts_async_and_ready_closures() {
    let (url, _seen) = seq_endpoint(&["tick", "done"]);
    let dir = std::env::temp_dir().join(format!("pie-then-forms-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pie = pie_at(&url, &dir);
    let out = pie
        .chat("扩")
        .then(|_, r| {
            std::future::ready(if r.answer == "done" {
                None
            } else {
                Some("扩".to_string())
            })
        })
        .max_turns(6)
        .await
        .unwrap();
    assert_eq!(out.texts, vec!["tick", "done"]);
    let _ = std::fs::remove_dir_all(&dir);
}
/// 含 `then` 的链必须配 `.max_turns(n)`（循环体没有上限就是死循环）——
/// 这个检查在租会话**之前**，不留下空会话。
#[tokio::test]
async fn then_requires_a_turn_cap() {
    let pie = pie();
    match pie
        .chat("再扩")
        .then(|_, r| std::future::ready(Some(format!("{}", r.answer))))
        .run()
        .await
    {
        Err(Error::Args(m)) => assert!(m.contains("max_turns"), "{m}"),
        other => panic!("应当拒掉，实际：{:?}", other.map(|o| o.texts)),
    }
    assert_eq!(pie.session_id(), None);
}
