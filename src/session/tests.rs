use super::*;
use crate::llm::{FunctionCall, Usage};
use crate::sync::LockExt;

/// 测试用数据目录：跟随进程级 `PIE_HOME`（`pie_dir_tmp` + `env_lock` 那套）。
fn storage() -> config::Storage {
    config::Storage::default()
}

/// 落一张图片副本 → 路径（`StoreType::Blob` 的薄包装，只为测试读起来短）。
fn blob(data: &[u8], ext: &str) -> PathBuf {
    storage()
        .store(None, config::StoreType::Blob { data, ext })
        .unwrap()
}

/// 落一段压缩原文 → 路径（`StoreType::Raw` 的薄包装，仅供测试）：进固定的测试会话目录。
fn raw(body: &str, prefix: &str) -> PathBuf {
    storage()
        .store(
            Some(&storage().session_dir("test-session")),
            config::StoreType::Raw { prefix, body },
        )
        .unwrap()
}

/// 改进程级 `PIE_HOME` 的用例共用 `config::ENV_LOCK`（跟 `context` 的测试串行化）。
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::config::ENV_LOCK.lock_ok()
}

fn pie_dir_tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pie-img-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    crate::config::set_env("PIE_HOME", &dir);
    dir
}

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("pie-session-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

/// 手写一个会话目录（`meta.json` + `messages.jsonl`）——测 `load` 用。
fn write_session(dir: &Path, meta: Value, messages: &[Value]) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("meta.json"), serde_json::to_string(&meta).unwrap()).unwrap();
    let mut body = String::new();
    for m in messages {
        body.push_str(&serde_json::to_string(m).unwrap());
        body.push('\n');
    }
    std::fs::write(dir.join("messages.jsonl"), body).unwrap();
}

fn usage(prompt: i64) -> Usage {
    Usage {
        prompt_tokens: Some(prompt),
        completion_tokens: Some(2),
        total_tokens: Some(prompt + 2),
        ..Default::default()
    }
}

pub(super) fn llm() -> LlmClient {
    LlmClient::new(&Config::default()).expect("client")
}

pub(super) fn registry() -> Registry {
    Registry::new(Default::default())
}

/// 跑一批工具的会话（**暂存**会话：不碰真实的 `~/.pie`，用完自毁）。
fn session() -> Session {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "pie-staging-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let config = Config {
        storage: config::Storage::at(root),
        ..Config::default()
    };
    Session::staging(&config, llm(), registry())
}

/// **暂存会话跟普通会话只有两处不同**：目录在 `.staging/` 下、活不过进程（`save()` 才提升）。
/// 其余一律照常 —— 这里钉的就是“能写”：压缩、`/clear`、租约都工作。
#[test]
fn staging_session_writes_like_a_normal_one_and_promotes_on_save() {
    let mut s = session();
    assert!(!s.is_durable(), "暂存会话还没提升");
    let staging_path = s.path.clone();
    assert!(
        staging_path
            .components()
            .any(|c| c.as_os_str() == STAGING_DIR),
        "目录该在 `.staging/` 下：{}",
        staging_path.display()
    );
    assert!(
        config::name_of(&staging_path).starts_with("chat-"),
        "id 不能带 `ephemeral-`（提升后 id = 目录名）：{}",
        staging_path.display()
    );

    // ① 压缩不再被拒（旧行为是 `ephemeral_skip()`：不管配置怎样都直接跳）
    //    （这里 `Config::default()` 没配 `[compaction]`，所以 legit 的 skip 理由会是“未配置” ——
    //      要钉的是“**不再因为暂存会话**被跳过”）
    let stats = s.compact(crate::context::CompactMode::Tools);
    let why = stats.skipped.clone().unwrap_or_default();
    assert!(
        !why.contains("暂存") && !why.contains("ephemeral"),
        "{stats:?}"
    );

    // ② 租约能写（`task` 判活靠它；旧行为直接 `None`）
    let lease = s.announce_running().expect("暂存会话也该能持租约");
    drop(lease);

    // ③ `save()` = **提升**：目录搬到 `<sessions>/<id>/`，id 不变
    let id = config::name_of(&staging_path);
    s.save().expect("暂存会话能提升");
    assert!(s.is_durable(), "提升之后就是普通会话");
    assert_eq!(config::name_of(&s.path), id, "id 不跟着变");
    assert!(!staging_path.exists(), "旧位置该没了");
    assert!(
        s.path.join(crate::entry::FILE).exists(),
        "真相文件落在新位置"
    );
    assert!(
        s.path.components().all(|c| c.as_os_str() != STAGING_DIR),
        "不在 `.staging/` 下了：{}",
        s.path.display()
    );

    // 提升后再存一次也不炸（目标已存在就是它自己）
    s.save().expect("幂等");
    let _ = std::fs::remove_dir_all(&s.path);
}

// ---------------------------------------------------------------- 收件箱

/// 收件箱的消息在 apply point 变成历史里的 user 消息，并带上**来源**。
#[test]
fn inbox_messages_land_as_user_messages_with_source() {
    let mut s = session();
    let before = s.messages.len();
    s.inbox
        .push(
            crate::inbox::Source {
                session: "parent".into(),
                name: Some("agent-1".into()),
            },
            vec![Message::user("把那三个测试也补上")],
        )
        .expect("投递");
    assert_eq!(s.inbox.len(), 1);

    s.drain_inbox();

    assert_eq!(s.inbox.len(), 0, "取走后收件箱空了");
    assert_eq!(s.messages.len(), before + 1);
    let last = s.messages.last().expect("有一条");
    assert_eq!(last.role, "user");
    assert_eq!(last.content_text(), "把那三个测试也补上");
    assert!(
        matches!(&last.source, Some(crate::inbox::Source { name, .. }) if name.as_deref() == Some("agent-1")),
        "来源落进消息：{:?}",
        last.source
    );
    // agent 之间的话**不算用户轮次**（否则 turns 会被刷成天文数字）
    assert_eq!(s.turn_count, 0, "agent 消息不计轮次");
    assert!(s.title.is_none(), "标题也不该从 agent 的话里取");
}

/// `announce_running`：写 `custom{runtime}`（pid 落盘）+ 持有 `.running` 的独占锁；
/// drop 掉租约锁就释放（`task` 判活靠的正是这个"锁在不在"）。
#[test]
fn announce_running_records_pid_and_holds_the_lease() {
    let _g = crate::config::ENV_LOCK.lock_ok();
    let dir = tmp("runtime");
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
    let lease = s.announce_running().expect("该拿到租约");

    let raw = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
    assert!(
        raw.contains("\"custom_type\":\"runtime\""),
        "runtime entry 该落盘：{raw}"
    );
    assert!(
        raw.contains(&std::process::id().to_string()),
        "pid 该落盘：{raw}"
    );

    let probe = std::fs::OpenOptions::new()
        .read(true)
        .open(s.path.join(".running"))
        .unwrap();
    assert!(
        probe.try_lock_shared().is_err(),
        "有进程持锁时，判活该说“还活着”"
    );
    drop(lease);
    assert!(probe.try_lock_shared().is_ok(), "租约 drop 后锁该释放");
}

/// `task spawn` 通过环境变量把 prompt / tools / mode 传下来，账本要照收
/// （父不写子目录：子进程自己写自己的账本）。
#[test]
fn announce_running_records_task_metadata_from_env() {
    let _g = crate::config::ENV_LOCK.lock_ok();
    let dir = tmp("runtime-env");
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
    crate::config::set_env("PIE_TASK_PROMPT", "整理今天的论文");
    crate::config::set_env("PIE_TASK_TOOLS", "core,mail");
    crate::config::set_env("PIE_TASK_MODE", "resident");
    let _lease = s.announce_running().expect("该拿到租约");
    crate::config::unset_env("PIE_TASK_PROMPT");
    crate::config::unset_env("PIE_TASK_TOOLS");
    crate::config::unset_env("PIE_TASK_MODE");

    let raw = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
    assert!(raw.contains("\"prompt\":\"整理今天的论文\""), "{raw}");
    assert!(raw.contains("\"tools\":\"core,mail\""), "{raw}");
    assert!(raw.contains("\"mode\":\"resident\""), "{raw}");
}

/// 第二个 `announce_running`（同一会话、另一个进程的视角）拿不到锁时**不写**第二条
/// runtime —— 两条互相矛盾的 pid 记录比没有更糟。
#[test]
fn second_announce_does_not_add_a_conflicting_pid() {
    let _g = crate::config::ENV_LOCK.lock_ok();
    let dir = tmp("runtime-dup");
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
    let _first = s.announce_running().expect("第一个该拿到");
    let before = std::fs::read_to_string(s.path.join(crate::entry::FILE))
        .unwrap()
        .matches("custom_type\":\"runtime")
        .count();
    assert!(s.announce_running().is_none(), "锁被占 → 拿不到");
    let after = std::fs::read_to_string(s.path.join(crate::entry::FILE))
        .unwrap()
        .matches("custom_type\":\"runtime")
        .count();
    assert_eq!(after, before, "拿不到锁就不该再写一条 runtime");
}

/// **跨进程递话**：`inbox.jsonl` 里的完整行在回合边界变成带 `source` 的 user 消息；
/// pos 推进后不重复；**半行（没有 `\n` 结尾）留着下次**。
#[test]
fn inbox_file_is_drained_at_the_boundary_and_pos_advances() {
    let _g = crate::config::ENV_LOCK.lock_ok();
    let dir = tmp("inbox-file");
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
    std::fs::create_dir_all(&s.path).unwrap();
    let inbox = s.path.join("inbox.jsonl");

    // 一行完整 + 一行“写了一半”（没换行）—— 半行不该被消费
    std::fs::write(
        &inbox,
        "{\"from\":\"agent-a\",\"text\":\"第一句\"}\n{\"from\":\"agent-b\",\"text\":\"第二句\"}",
    )
    .unwrap();
    let before = s.messages.len();
    s.drain_inbox();
    assert_eq!(s.messages.len(), before + 1, "只该消费完整的那一行");
    let last = s.messages.last().unwrap();
    assert_eq!(last.content_text(), "第一句");
    assert!(
        matches!(&last.source, Some(crate::inbox::Source { session, .. }) if session == "agent-a"),
        "来源落进消息：{:?}",
        last.source
    );

    // 补上换行 → 下次消费第二句
    std::fs::write(
        &inbox,
        "{\"from\":\"agent-a\",\"text\":\"第一句\"}\n{\"from\":\"agent-b\",\"text\":\"第二句\"}\n",
    )
    .unwrap();
    s.drain_inbox();
    assert_eq!(s.messages.last().unwrap().content_text(), "第二句");

    // pos 已推进 → 再 drain 不重复
    let before = s.messages.len();
    s.drain_inbox();
    assert_eq!(s.messages.len(), before, "pos 已推进，不该重复消费");
}

/// **常驻模式**的入口：`next_inbox` 只**返回**投递的文本（不推进历史 —— 它的调用方
/// 把这段当成新一轮的**输入**交给 `aturn`）；空邮箱超时返回 `None`。
#[tokio::test]
async fn next_inbox_returns_text_without_touching_history() {
    let dir = tmp("next-inbox");
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
    std::fs::create_dir_all(&s.path).unwrap();

    // 空邮箱：超时（这里给 1ms）→ None，不能卡住
    let none = s.next_inbox(std::time::Duration::from_millis(1)).await;
    assert!(none.is_none(), "空邮箱不该返回消息：{none:?}");

    // 投两行 → 一次拿回两句（用空行连），且**不**进 messages
    std::fs::write(
        s.path.join("inbox.jsonl"),
        "{\"from\":\"agent-a\",\"text\":\"第一句\"}\n{\"from\":\"agent-b\",\"text\":\"第二句\"}\n",
    )
    .unwrap();
    let before = s.messages.len();
    let got = s.next_inbox(std::time::Duration::from_secs(2)).await;
    assert_eq!(got.as_deref(), Some("第一句\n\n第二句"));
    assert_eq!(
        s.messages.len(),
        before,
        "常驻模式的输入由调用方交给 aturn，不直接入历史"
    );

    // pos 推进了 → 再等也不会重复拿到
    let again = s.next_inbox(std::time::Duration::from_millis(1)).await;
    assert!(again.is_none(), "已消费过的不能重复返回：{again:?}");
}

/// **端到端**：一条投递从“写”到“读”再到“变成一条带 `source` 的 user 消息”。
///
/// 两条路都得对：同进程 → 内存队列；跨进程（把发送方/接收方分开）→ `inbox.jsonl`，
/// 且两边的格式对齐（`{"from","text"}`）。
#[tokio::test]
async fn delivered_line_is_what_drain_expects() {
    let _g = crate::config::ENV_LOCK.lock_ok();
    let dir = tmp("mail-e2e");
    std::fs::create_dir_all(&dir).unwrap();
    let sessions = dir.join("sessions");
    let target = crate::config::Storage::at(dir.clone()).session_dir("target");
    let mut s = Session::at(target.clone(), &Config::default(), llm(), registry());
    std::fs::create_dir_all(&s.path).unwrap();

    // 发送方目录（自己的会话目录）—— 给寻址一个起点
    let me = dir.join("sender");
    std::fs::create_dir_all(&me).unwrap();
    let say = || vec![crate::llm::Message::user("别改 tests，只补边界")];

    // ① 同进程：目标的路由还在 → 走内存队列（不碰磁盘）
    let got =
        crate::inbox::send(&me, "target", "sender", &say(), Some(&sessions)).expect("投递该成功");
    assert!(
        matches!(got, crate::inbox::Delivered::Memory(_)),
        "同进程该走内存队列：{got:?}"
    );
    s.drain_inbox();
    let last = s.messages.last().unwrap();
    assert_eq!(last.content_text(), "别改 tests，只补边界");
    assert!(
        matches!(&last.source, Some(crate::inbox::Source { session, .. }) if session == "sender"),
        "来源该是发送方的会话 id：{:?}",
        last.source
    );

    // ② 跨进程：把会话关掉（`drop` 注销路由）再发 → 落 `inbox.jsonl`；
    //    再开一条同目录的会话，`drain_inbox` 能从文件读回来（这就是子进程那条路）。
    drop(s);
    let got = crate::inbox::send(&me, "target", "sender", &say(), Some(&sessions))
        .expect("第二次投递该成功");
    assert!(
        matches!(got, crate::inbox::Delivered::File(_)),
        "没有活句柄 → 该走文件：{got:?}"
    );
    let inbox_path = target.join("inbox.jsonl");
    assert!(
        inbox_path.is_file(),
        "投递该落到 {}（durable={}）",
        inbox_path.display(),
        true
    );

    let mut again = Session::at(target, &Config::default(), llm(), registry());
    again.drain_inbox();
    let last = again.messages.last().unwrap();
    assert_eq!(last.content_text(), "别改 tests，只补边界");
    assert!(
        matches!(&last.source, Some(crate::inbox::Source { session, .. }) if session == "sender"),
        "文件那条路的来源也得对：{:?}",
        last.source
    );
}

/// 非 JSON / 缺 `text` 的行直接跳过（pos 照旧前进）—— 不让一行垃圾卡住整个信箱。
#[test]
fn inbox_file_skips_garbage_lines() {
    let _g = crate::config::ENV_LOCK.lock_ok();
    let dir = tmp("inbox-garbage");
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
    std::fs::create_dir_all(&s.path).unwrap();
    std::fs::write(
        s.path.join("inbox.jsonl"),
        "not json\n{\"from\":\"a\"}\n{\"from\":\"b\",\"text\":\"好\"}\n",
    )
    .unwrap();
    let before = s.messages.len();
    s.drain_inbox();
    assert_eq!(s.messages.len(), before + 1, "只有最后一行是有效投递");
    assert_eq!(s.messages.last().unwrap().content_text(), "好");
}

/// 投递方只需要一份句柄（`Arc` 克隆），不需要 `&mut Session`。
#[test]
fn inbox_handle_lets_outsiders_push_without_the_session() {
    let mut s = session();
    let inbox = s.inbox_handle();
    inbox
        .push(
            crate::inbox::Source {
                session: "watch".into(),
                name: None,
            },
            vec![Message::user("跑偏了")],
        )
        .expect("锁外投递");
    assert_eq!(s.inbox.len(), 1, "句柄与字段是同一个队列");
    s.drain_inbox();
    assert_eq!(
        s.messages.last().map(|m| m.content_text()),
        Some("跑偏了".to_string())
    );
}

/// `source` **不进 API**（模型看不出来源），但**进会话文件**（`-r` 复盘要看）。
#[test]
fn source_is_local_only() {
    let mut msg = Message::user("hi");
    msg.source = Some(crate::inbox::Source {
        session: "s".into(),
        name: None,
    });
    let api = msg.to_api();
    assert!(api.get("source").is_none(), "请求体里不该有 source：{api}");
    let line = serde_json::to_string(&msg).expect("序列化");
    assert!(line.contains("\"source\""), "会话文件里要有 source：{line}");
    let back: Message = serde_json::from_str(&line).expect("反序列化");
    assert!(back.source.is_some(), "读回来还在");
}

// ---------------------------------------------------------------- system prompt 的改法

/// `chat(messages)` 开头的 `system` = **换掉基础层**（不是又一条历史消息）：
/// 多条按 `\n\n` 合；`AGENTS.md` / 记忆 / 运行时状态那些层照旧拼。
#[test]
fn leading_system_messages_replace_the_prompt_verbatim() {
    let mut s = session();
    assert!(
        s.messages[0].content_text().contains("你是 pie"),
        "默认用内置基础提示"
    );

    s.push_messages(vec![
        Message::system("你是严格的代码评审"),
        Message::system("只输出 JSON"),
        Message::user("看这段"),
    ]);

    // **照抄**：给什么就是什么，一个字都不加（记忆 / AGENTS.md / 运行时状态都不拼）
    assert_eq!(
        s.messages[0].content_text(),
        "你是严格的代码评审\n\n只输出 JSON"
    );
    assert_eq!(s.messages.len(), 2, "system 不额外入历史：system + user");
    assert_eq!(s.messages[1].role, "user");
    assert_eq!(s.title.as_deref(), Some("看这段"), "标题照旧从 user 取");

    // 之后每轮开头也不会往它尾巴上补「运行时状态」（否则第一轮干净、第二轮又冒出来）
    s.sync_system(SystemSync::Runtime);
    assert_eq!(
        s.messages[0].content_text(),
        "你是严格的代码评审\n\n只输出 JSON"
    );
}

/// 中段（非开头）的 `system` 仍是普通消息，不换提示词。
#[test]
fn a_system_message_in_the_middle_stays_an_ordinary_message() {
    let mut s = session();
    s.push_messages(vec![
        Message::user("a"),
        Message::system("补充一句"),
        Message::user("b"),
    ]);
    assert!(
        s.messages[0].content_text().contains("你是 pie"),
        "基础层没动"
    );
    assert_eq!(s.messages.len(), 4, "system + 三条历史");
    assert_eq!(s.messages[2].role, "system");
    assert_eq!(s.messages[2].content_text(), "补充一句");
}

/// 覆盖要落盘（`custom{system}`，last-wins）：`-r` 之后还在 —— 否则注入的角色提示
/// 会在恢复会话时静默消失。
#[test]
fn system_override_survives_save_and_load() {
    let dir = std::env::temp_dir().join(format!("pie-sys-override-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = Config {
        storage: crate::config::Storage::at(&dir),
        ..Config::default()
    };
    let path = dir.join("s");
    let mut s = Session::at(path.clone(), &config, llm(), registry());
    s.push_messages(vec![
        Message::system("你是严格的代码评审"),
        Message::user("hi"),
    ]);
    s.save().expect("save");

    let loaded = Session::load(&path, &config, llm(), registry()).expect("load");
    let text = loaded.messages[0].content_text();
    assert!(
        text.starts_with("你是严格的代码评审"),
        "载入后还是它：{text}"
    );
    assert!(!text.contains("你是 pie"), "没被配置重建冲掉：{text}");
    assert_eq!(loaded.messages.len(), 2, "历史里不会多出第二条 system");
    let _ = std::fs::remove_dir_all(&dir);
}

/// system prompt 在会话文件里是**分节**的（`sections`），不是一大段字符串：
/// 那条 message 带 `sections`，另有一条 `type:"system"` 的快照条目；`to_api` 不带 `sections`。
#[test]
fn system_prompt_is_logged_as_sections() {
    let dir = std::env::temp_dir().join(format!("pie-sys-sections-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("ws")).unwrap();
    std::fs::write(dir.join("ws").join("AGENTS.md"), "项目约定").unwrap();
    let config = Config {
        storage: crate::config::Storage::at(&dir.join("data")),
        workspace: Some(dir.join("ws")),
        cwd: Some(dir.join("ws")),
        ..Config::default()
    };
    let mut s = Session::at(dir.join("s"), &config, llm(), registry());
    s.push_user("hi");
    s.save().expect("save");

    // 会话文件：system 那条 message 带分节；还有一条 `system` 快照条目（同内容）
    let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
    let log = crate::entry::parse(&text).expect("parse");
    let crate::entry::Entry::Message { message, .. } = &log.entries[0] else {
        panic!("第一条应当是 system 消息")
    };
    let names: Vec<&str> = message
        .sections
        .as_ref()
        .expect("system 消息要带分节")
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(names, vec!["preamble", "project_context", "runtime"]);
    assert!(
        text.contains("\"sections\":[{\"name\":\"preamble\""),
        "分节就写在 system 那条 message 上（对齐 pi 的 SystemMessage.sections）：{text}"
    );

    // 覆盖（`chat(messages)` 的 system）→ verbatim 快照 + 只有一个 preamble 节
    s.push_messages(vec![Message::system("你是评审"), Message::user("再看一次")]);
    s.save().expect("save");
    let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
    assert!(text.contains("\"verbatim\":true"), "{text}");
    assert_eq!(s.messages[0].content_text(), "你是评审");

    // 发出去的请求体里**没有** `sections`（只是本地字段）
    let api = s.messages[0].to_api();
    assert!(api.get("sections").is_none(), "{api}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `Entry::System` 是**增量**（对齐 pi 的 `diffSystemPromptSections`）：只写变了的那节；
/// 回放时按 `name` 折叠，而不是"最后一条整份替换"。
#[test]
fn system_patches_are_incremental_and_fold_by_name() {
    let _cwd = crate::config::cwd_guard(); // cwd 与 env 共用一个锁（见 cwd_guard 的注释）
    let saved = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("pie-sys-patch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("ws")).unwrap();
    std::fs::write(dir.join("ws").join("AGENTS.md"), "项目约定").unwrap();
    let config = Config {
        storage: crate::config::Storage::at(&dir.join("data")),
        workspace: Some(dir.join("ws")),
        // `cwd` 故意**不设**：这个用例测的是"进程 cwd 变了 → runtime 节跟着变"，
        // 设了会话级 cwd 就把这条路径锁死了（`effective_cwd()` 会用配置里的值）
        ..Config::default()
    };
    let mut s = Session::at(dir.join("s"), &config, llm(), registry());
    s.push_user("hi");

    // 建会话时提示词写在 system **消息**上（对齐 pi 的那条 leading system message），
    // 不额外记 `system` 条目 —— 条目只记"之后的变化"（patch）
    s.save().expect("save");
    let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
    assert!(
        !text.contains("\"type\":\"system\""),
        "没变化就不该有 `system` 条目：{text}"
    );

    // cwd 变了（`/cd`）：只该追加 **runtime 一节**
    let moved = dir.join("ws2");
    std::fs::create_dir_all(&moved).unwrap();
    std::env::set_current_dir(&moved).unwrap();
    s.sync_system(SystemSync::Runtime);
    s.save().expect("save");

    let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
    let last_sys = text
        .lines()
        .filter(|l| l.contains("\"type\":\"system\""))
        .next_back()
        .expect("有 system 条目");
    let entry: crate::entry::Entry =
        crate::entry::parse(&format!("{}\n{last_sys}\n", text.lines().next().unwrap()))
            .expect("parse")
            .entries
            .first()
            .and_then(|e| match e {
                crate::entry::Entry::System { .. } => Some(e.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("最后一条应当是 system：{last_sys}"));
    let crate::entry::Entry::System {
        sections, verbatim, ..
    } = entry
    else {
        unreachable!()
    };
    assert!(!verbatim, "分层拼的不是整份照抄");
    assert_eq!(
        sections.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        vec!["runtime"],
        "只写变了的那节（不是整份快照）"
    );
    assert!(
        s.messages[0]
            .content_text()
            .contains(&moved.display().to_string())
    );

    std::env::set_current_dir(&saved).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 插件动作 `inject` / `send` 走的是**同一个** `drain_actions`（排队档）：
/// 这里只测「插件发来的意图确实落到会话上」。
#[tokio::test]
async fn plugin_actions_inject_and_send() {
    let dir = std::env::temp_dir().join(format!("pie-act-msg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = Config {
        storage: crate::config::Storage::at(&dir),
        ..Config::default()
    };
    let parent = Session::at(dir.join("p"), &config, llm(), registry());
    let mut child = Session::at(
        dir.join("p").join("children").join("writer"),
        &config,
        llm(),
        registry(),
    );
    let handle = child.actions.clone();

    handle.submit(
        "inject",
        serde_json::json!({"type": "checks", "text": "cargo test: 3 passed", "display": false}),
    );
    child.drain_actions();
    let last = child.history().last().cloned().expect("有消息");
    assert_eq!(last.content_text(), "cargo test: 3 passed");
    assert!(last.synthetic && last.hidden, "注入的：synthetic + hidden");
    assert_eq!(
        last.source.as_ref().map(|s| s.session.as_str()),
        Some("custom:checks")
    );

    // 父 → 子 递话：按 `children/<名字>` 解析，落进子的收件箱
    let mut parent = parent;
    let handle = parent.actions.clone();
    handle.submit(
        "send",
        serde_json::json!({"to": "writer", "text": "做完了"}),
    );
    parent.drain_actions();
    assert_eq!(child.inbox.len(), 1, "子应当收到一条");

    // 发给自己 → 拒（死循环的种子）
    let parent_name = crate::config::name_of(&parent.path);
    handle.submit(
        "send",
        serde_json::json!({"to": parent_name, "text": "自己"}),
    );
    parent.drain_actions();
    assert!(parent.inbox.is_empty(), "send 不能发给自己");

    let _ = std::fs::remove_dir_all(&dir);
}

/// [`Session::inject`]（对齐 pi 的 `custom_message`）：模型看得到、用户没说过、`-r` 还在；
/// `display=false` 只是界面不画。注入的消息**不计轮数、不当标题**。
#[test]
fn inject_lands_in_context_without_being_a_turn() {
    let dir = std::env::temp_dir().join(format!("pie-custom-msg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = Config {
        storage: crate::config::Storage::at(&dir),
        ..Config::default()
    };
    let mut s = Session::at(dir.join("s"), &config, llm(), registry());
    s.inject("checks", "cargo test: 3 passed", false);
    assert_eq!(s.turn_count, 0, "注入的不算用户轮次");
    assert!(s.title.is_none(), "也不该当标题");
    let last = s.history().last().cloned().expect("有消息");
    assert_eq!(last.role, "user");
    assert!(last.synthetic, "synthetic：不构成轮次边界");
    assert!(last.hidden, "display=false → 界面不画");
    assert_eq!(
        last.source.as_ref().map(|x| x.session.as_str()),
        Some("custom:checks"),
        "-r 复盘能看出出处"
    );
    // 发出去的请求里照样带着（`hidden` 只影响渲染）
    assert_eq!(last.to_api()["role"], "user");
    assert!(last.to_api().get("hidden").is_none());

    // `-r` 回来还在（entry 流重放）
    s.save().expect("save");
    let loaded = Session::load(&dir.join("s"), &config, llm(), registry()).expect("load");
    assert!(
        loaded
            .history()
            .iter()
            .any(|m| m.content_text().contains("cargo test: 3 passed")),
        "重放要保住它"
    );
    // **不能重复**：`inject` 若既写 `CustomMessage` 又写 `Message`，
    // 载入时 `project()` 会把两条都投影成消息 → `-r` 后出现两遍。
    let hits = loaded
        .history()
        .iter()
        .filter(|m| m.content_text().contains("cargo test: 3 passed"))
        .count();
    assert_eq!(hits, 1, "注入的那条在 `-r` 之后该只有一条，实际 {hits} 条");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------- 一批工具的并发/串行

fn shell_call(id: &str, command: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: FunctionCall {
            name: "bash".into(),
            arguments: format!("{{\"command\": {command:?}}}"),
        },
    }
}

/// `tool_call` 的结果 → 可断言的文本（`None` = 被取消）。
fn texts(outcomes: &[Option<ToolOutput>]) -> Vec<String> {
    outcomes
        .iter()
        .map(|o| {
            o.clone()
                .map(|o| o.to_text())
                .unwrap_or_else(|| "[cancelled]".into())
        })
        .collect()
}

fn event_kinds(events: &[TurnEvent]) -> Vec<&'static str> {
    events
        .iter()
        .map(|e| match e {
            TurnEvent::ToolCall { .. } => "call",
            TurnEvent::ToolResult { .. } => "result",
            _ => "other",
        })
        .collect()
}

/// `Session::tool(name)` 给的句柄能真把工具调起来（扩展「包一层」就靠它）；
/// 未注册的名字给 `None`。
#[test]
fn tool_handle_calls_the_registered_tool() {
    let dir = std::env::temp_dir().join(format!("pie-tool-handle-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let file = dir.join("hello.txt");
    std::fs::write(&file, "hi there\n").expect("写临时文件");

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let s = session();
        let read = s.tool("read").expect("read 已注册");
        assert_eq!(read.name, "read");
        assert!(!read.description.is_empty());
        let out = read
            .call(json!({"path": file.to_str().unwrap()}))
            .await
            .expect("调用得到结果");
        assert!(out.to_text().contains("hi there"), "{}", out.to_text());

        assert!(s.tool("没这个工具").is_none(), "未注册的名字给 None");
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// 收本会话的**回合事件**（会话生命周期事件忽略）：事件现在走 `Session.bus`，
/// 不再按次传回调，所以测试也得先订阅一下。返回共享收集器 + 订阅凭据（后者要留到回合结束）。
fn collect_turn_events(
    session: &Session,
) -> (
    std::sync::Arc<std::sync::Mutex<Vec<TurnEvent>>>,
    Subscription,
) {
    let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sub = session.on("*", {
        let got = std::sync::Arc::clone(&got);
        move |e: &Event| {
            if let Event::Turn(t) = e {
                got.lock().unwrap().push(t.clone());
            }
            Ok(())
        }
    });
    (got, sub)
}

/// 并发执行：三个工具（两个 0.6s + 一个 0.05s）总耗时 ≈ 最慢那个（串行要 1.25s+）。
/// 同时验证：结果**按调用顺序**返回（快的先跑完也不抢位），
/// 事件形状是「先全部 tool_call、再按完成顺序 tool_result」。
#[test]
fn parallel_batch_overlaps_and_keeps_call_order() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let calls = vec![
            shell_call("c1", "sleep 0.6; echo one"),
            shell_call("c2", "sleep 0.6; echo two"),
            shell_call("c3", "sleep 0.05; echo three"),
        ];
        let s = session();
        let (events, _sub) = collect_turn_events(&s);
        let started = std::time::Instant::now();
        let outcomes = s.tool_call(&calls, true).await;
        // 结果与入参等长同序：慢的那两条仍占下标 0 / 1
        let texts = texts(&outcomes);
        assert!(texts[0].contains("one"), "{texts:?}");
        assert!(texts[1].contains("two"), "{texts:?}");
        assert!(texts[2].contains("three"), "{texts:?}");
        let elapsed = started.elapsed().as_secs_f64();
        assert!(
            elapsed < 1.1,
            "三个工具应当重叠执行（串行要 1.25s+），实际 {elapsed:.2}s"
        );

        let events = events.lock().unwrap();
        assert_eq!(
            event_kinds(&events),
            ["call", "call", "call", "result", "result", "result"]
        );
        // 完成顺序：最快的（three）先出结果 —— 证明真的并发，而不是串行跑完再补事件
        match &events[3] {
            TurnEvent::ToolResult { text, .. } => {
                assert!(text.contains("three"), "{text}")
            }
            other => panic!("第 4 个事件该是结果：{other:?}"),
        }
    });
}

/// 串行：同样的两个 0.6s 工具按调用顺序一个个跑（总耗时是两个之和），
/// 结果事件也按调用顺序。
#[test]
fn serial_batch_runs_in_call_order() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let calls = vec![
            shell_call("c1", "sleep 0.6; echo one"),
            shell_call("c2", "sleep 0.6; echo two"),
        ];
        let s = session();
        let (events, _sub) = collect_turn_events(&s);
        let started = std::time::Instant::now();
        s.tool_call(&calls, false).await;
        let elapsed = started.elapsed().as_secs_f64();
        assert!(elapsed > 1.1, "串行总耗时是两个之和，实际 {elapsed:.2}s");
        let events = events.lock().unwrap();
        assert_eq!(event_kinds(&events), ["call", "call", "result", "result"]);
        match &events[2] {
            TurnEvent::ToolResult { text, .. } => {
                assert!(text.contains("one"), "{text}")
            }
            other => panic!("第 3 个事件该是结果：{other:?}"),
        }
    });
}

/// 参数非法 JSON：**不执行工具**，把原文回给模型（但 `tool_call` / `tool_result` 事件照发）。
#[test]
fn invalid_arguments_are_reported_without_running_the_tool() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let calls = vec![ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: "{不是 JSON".into(),
            },
        }];
        let s = session();
        let (events, _sub) = collect_turn_events(&s);
        let outcomes = s.tool_call(&calls, true).await;
        let text = texts(&outcomes)[0].clone();
        assert!(text.starts_with("[参数解析失败]"), "{text}");
        assert!(!text.contains("[exit="), "没执行工具，不该有退出码：{text}");
        let events = events.lock().unwrap();
        assert_eq!(event_kinds(&events), ["call", "result"]);
    });
}

/// `/clear`：把当前窗口写进会话目录的 `windows/`、只留「system + 各窗口块的摘要/指针」，
/// 而且这段历史**能经 `full_history` 原样展开回来**（归档不能丢信息）。
#[test]
fn clear_window_archives_and_expands_back() {
    let _g = env_lock();
    let dir = pie_dir_tmp("clear");
    let mut s = Session::at(dir.join("s.jsonl"), &Config::default(), llm(), registry());
    s.push_user("第一问");
    s.messages.push(Message {
        role: "assistant".into(),
        content: Some(Content::Text("第一答".into())),
        ..Default::default()
    });
    s.push_user("第二问");

    assert_eq!(s.clear_window().expect("归档成功"), 1, "一个窗口块");

    // 新窗口 = system（重建）+ 窗口摘要（会话级，带指针）
    assert_eq!(s.messages.len(), 2, "{:?}", s.messages.len());
    assert_eq!(s.messages[0].role, "system");
    assert!(s.messages[0].compaction.is_none());
    assert!(matches!(
        s.messages[1].compaction,
        Some(Compaction::Session { .. })
    ));
    let block = PathBuf::from(s.messages[1].compaction.as_ref().unwrap().path().unwrap());
    assert!(block.starts_with(s.path.join("windows")), "{block:?}");
    assert!(block.exists(), "{block:?}");
    // 块里是**原文**（三条都在），且文件名最后一段就是内容 hash
    let raw = std::fs::read_to_string(&block).unwrap();
    for needle in ["第一问", "第一答", "第二问"] {
        assert!(raw.contains(needle), "块里丢了 {needle}：{raw}");
    }
    assert_eq!(
        block.file_name().unwrap().to_string_lossy(),
        format!("window-{}", config::hash_of(&block)),
        "窗口块名 = `window-<hash>`（与 `context/`、`files/` 同一套命名）：{block:?}"
    );
    // 内容寻址：同一段内容再归档一次 → 还是那个文件（已存在则不动）
    assert_eq!(
        storage()
            .store(Some(&s.path), config::StoreType::Window(&raw))
            .unwrap(),
        block,
        "同内容同路径"
    );
    // 摘要有窗口指针标记 + 首尾轮次
    let text = s.messages[1].content_text();
    assert!(text.contains("[历史窗口:"), "{text}");
    assert!(text.contains("第一问"), "{text}");

    // 压缩流水里记了一条会话级事件（就在 `Session.compaction.events`，随 save 落盘）
    let events: Vec<context::CompactEvent> = s
        .compaction
        .events
        .iter()
        .filter(|e| matches!(e, context::CompactEvent::Session { .. }))
        .cloned()
        .collect();
    assert_eq!(events.len(), 1, "{:?}", s.compaction.events);
    let (hash, path) = match &events[0] {
        context::CompactEvent::Session { hash, path, .. } => (hash.clone(), path.clone()),
        other => panic!("期望会话级事件：{other:?}"),
    };
    // `raw_hash` 是从落盘路径反推的（`store` 只返回路径）→ 必须等于文件名里那段
    assert_eq!(
        &hash,
        &config::hash_of(&block),
        "raw_hash 要跟文件名一致：{:?}",
        s.compaction.events
    );
    assert_eq!(&path, &block);

    // save → load：流水跟着日志里的 `custom` 条目往返（与消息里的指针同一趟车）
    s.save().expect("save"); // 落盘形状：类型看 `kind` 标签，不再写冗余的 `level`
    let saved = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
    let log = saved.as_str();
    assert!(log.contains("\"kind\":\"session\""), "{log}");
    assert!(!log.contains("\"level\""), "{log}");
    let back = Session::load(&s.path, &s.config, s.llm.clone(), s.registry.clone()).expect("load");
    assert_eq!(back.compaction.events.len(), s.compaction.events.len());
    assert_eq!(back.compaction.events[0].raw_path(), events[0].raw_path());

    // 归档的信息一条不少（展开回原样）
    let full = s.history();
    let roles: Vec<&str> = full.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"], "{roles:?}");

    // 第二次 /clear：新窗口里没东西可归档 → 块数不变
    assert_eq!(s.clear_window().expect("再来一次"), 1);
    assert_eq!(s.compaction.windows.len(), 1);
}

/// 工具输出**原样**推给嵌入方：Session 不在这里截断——少显示是展示层的事（TUI 按
/// `TOOL_BODY_LINES` 截、CLI 只取首行），
/// 少回传给模型是工具自己配容量上限的事。
#[test]
fn tool_result_event_keeps_the_full_output() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        // `seq 1 300` → 1000+ 字，远超 500
        let calls = vec![shell_call("c1", "seq 1 300")];
        let s = session();
        let (events, _sub) = collect_turn_events(&s);
        let outcomes = s.tool_call(&calls, true).await;
        let outcome = outcomes[0].clone().expect("跑成功了");
        assert!(
            outcome.to_text().len() > 500,
            "工具输出本来就很长：{} 字",
            outcome.to_text().len()
        );
        let events = events.lock().unwrap();
        match &events[1] {
            TurnEvent::ToolResult { text, .. } => {
                assert_eq!(text, &outcome.to_text(), "事件里的文本要原样（不截断）")
            }
            other => panic!("第 2 个事件该是结果：{other:?}"),
        }
    });
}

/// 取消信号是**会话级**的：`reset()` 之后照常干活（`aturn` 开头就 reset 一次，
/// 所以上一回合的取消不会污染下一回合）。
#[test]
fn cancel_is_reset_and_then_the_session_runs_again() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let s = session();
        let calls = vec![shell_call("c1", "echo hi")];
        s.cancel.cancel();
        assert!(s.tool_call(&calls, true).await[0].is_none(), "取消后不执行");
        s.cancel.reset();
        assert!(
            s.tool_call(&calls, true).await[0].is_some(),
            "复位后照常执行"
        );
    });
}

/// 整批开始前就已被取消：一条都不执行（全 `None`），但仍各推一条 `CANCEL_TEXT` 结果事件。
#[test]
fn cancelled_batch_skips_every_tool() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let calls = vec![shell_call("c1", "echo hi"), shell_call("c2", "echo hi")];
        let s = session();
        // 取消信号现在住在会话里
        s.cancel.cancel();
        let (events, _sub) = collect_turn_events(&s);
        let outcomes = s.tool_call(&calls, true).await;
        assert!(outcomes.iter().all(|o| o.is_none()));
        // 被取消的也要各推一条 `CANCEL_TEXT` 结果事件（每个 `tool_call_id` 都要有交代）
        let events = events.lock().unwrap();
        assert_eq!(event_kinds(&events), ["call", "call", "result", "result"]);
        for event in &events[2..] {
            match event {
                TurnEvent::ToolResult { text, status, .. } => {
                    assert!(text.contains(CANCEL_TEXT), "{text}");
                    assert_eq!(*status, Status::Cancelled);
                }
                other => panic!("第 3/4 个事件该是结果：{other:?}"),
            }
        }
    });
}

/// save → load 往返：消息（去掉旧 system 后重建）、title、turn_count、usage 都要活下来。
#[test]
fn downgrade_replaces_file_blocks_and_invalidates() {
    let config = Config::default();
    let path = tmp("downgrade.jsonl");
    let mut s = Session::new(&config, Some(path.as_path()), llm(), registry());
    // 历史里两条消息各带一个 file 块 + 一个普通 text 块
    s.messages.push(Message {
        role: "user".into(),
        content: Some(Content::Parts(vec![
            json!({"type": "text", "text": "看看这张图"}),
            json!({"type": "file", "file_id": "file-abc"}),
        ])),
        synthetic: true,
        ..Default::default()
    });
    s.messages.push(Message {
        role: "user".into(),
        content: Some(Content::Parts(vec![
            json!({"type": "file", "file_id": "file-xyz"}),
        ])),
        synthetic: true,
        ..Default::default()
    });
    s.attachments.files.insert(
        "file-1#user_data".into(),
        FileEntry {
            file_id: "file-abc".into(),
            expires_at: Some(9_999_999_999),
            kind: FileKind::Doc,
        },
    );

    assert!(s.downgrade_file_blocks());
    // file 块 → 文本占位；text 块原样（skip(1) 跳过开头的 system prompt）
    for msg in s.messages.iter().skip(1) {
        let Some(Content::Parts(parts)) = &msg.content else {
            panic!("仍是 parts")
        };
        assert!(
            parts.iter().all(|p| p["type"] != "file"),
            "file 块应已换成占位"
        );
    }
    // 记录被标失效 → 下次同图 / 同文档重传
    assert_eq!(s.attachments.files["file-1#user_data"].expires_at, Some(0));
    // 再调一次：已经没 file 块了 → 没改动
    assert!(!s.downgrade_file_blocks());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn blob_is_content_addressed_and_0600() {
    let _g = env_lock();
    let dir = pie_dir_tmp("blob");
    let p1 = blob(b"same-bytes", ".png");
    let p2 = blob(b"same-bytes", ".png");
    assert_eq!(p1, p2, "内容寻址：同内容落到同一份副本");
    // 文件名主干就是 id：`file-<sha256[:16]>`（附件那一档留扩展名，是给用户双击用的）
    let stem = p1.file_stem().unwrap().to_string_lossy().into_owned();
    assert!(stem.starts_with("file-") && stem.len() == 21, "{stem}");
    assert!(p1.to_string_lossy().ends_with(".png"), "{p1:?}");
    assert_eq!(std::fs::read(&p1).unwrap(), b"same-bytes");
    assert_ne!(
        stem,
        blob(b"other", ".png")
            .file_stem()
            .unwrap()
            .to_string_lossy(),
        "不同内容不同 id"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "图是用户数据，副本给 0o600");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 缓存条目能不能直接用：只看到期时间（`None` = 服务端永久件；`Some(0)` = 已标失效）。
///
/// `base_url` / `key_fp` 不再进条目：缓存每次会话都跟**当前**端点 + 当前 key 的
/// `GET /files` 对一次账，换了端点/key 的旧 id 自然查不到 → 掉出缓存 → 重传。
#[test]
fn image_entry_usability_depends_on_expiry_only() {
    let entry = |expires_at: Option<i64>| FileEntry {
        file_id: "f1".into(),
        expires_at,
        kind: FileKind::Image,
    };
    assert!(entry(None).usable(), "未记有效期 = 永久件");
    assert!(entry(Some(config::now().as_secs() as i64 + 3600)).usable());
    let soon = config::now().as_secs() as i64 + 30; // 不足 1 分钟余量
    assert!(!entry(Some(soon)).usable(), "留 1 分钟余量，别卡在过期边缘");
    assert!(!entry(Some(0)).usable(), "0 = 已被标失效");
}

/// 插件工具的裸 JSON（`tool:<owner>` 的 `data.tools`）跟着 `session.jsonl` 往返；
/// `reset` 清掉、`/clear` 不动。
#[test]
fn tool_states_survive_save_and_load() {
    let dir = std::env::temp_dir().join(format!("pie-tool-state-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = Config {
        storage: config::Storage::at(&dir),
        ..Default::default()
    };
    let mut s = Session::new(&config, Some(&dir.join("s")), llm(), registry());
    s.state
        .tool_states()
        .commit("counter", json!({"n": 3, "tags": ["a"]}));
    s.save().unwrap();

    let back = Session::load(&s.path, &s.config, llm(), registry()).expect("load");
    assert_eq!(
        back.state.tool_states().get("counter"),
        Some(json!({"n": 3, "tags": ["a"]}))
    );

    // `reset` 清（历史没了，这些引用就是噪声）
    let mut back = back;
    back.reset();
    assert_eq!(back.state.tool_states().get("counter"), None);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 图送不送只看两条投递路（`vision` 已移除，2026-11-29）：
/// `files.api = false` **且** `image_fallback = false` → 一张都不投，也不留上传记录。
#[test]
fn settle_output_skips_images_when_no_transport_is_available() {
    let _g = env_lock();
    let dir = std::env::temp_dir().join(format!("pie-noimg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let png = dir.join("x.png");
    std::fs::write(&png, b"fake-png").unwrap();

    let config = Config {
        files: config::FilesConfig {
            api: false,
            image_fallback: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut s = Session::staging(&config, llm(), registry());
    let mut out = ToolOutput {
        attachments: vec![Attachment::Image {
            path: png.clone(),
            mime: "image/png".into(),
            size: 8,
            dim: Some((13, 7)),
        }],
        ..ToolOutput::text("已读取图片（数据会随本次请求一起发送；看不到内容说明这次没能投递）")
    };
    let call = ToolCall {
        id: "call_1".into(),
        kind: "function".into(),
        function: FunctionCall {
            name: "read".into(),
            arguments: "{}".into(),
        },
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let files = rt.block_on(s.settle_output(&call, &mut out));
    assert!(files.is_empty(), "两条投递路都关着 → 不该传图");
    assert!(s.attachments.files.is_empty(), "也不该留上传记录");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `/thinking` 的候选：`none` + 当前模型 `effort.supported_levels`；没有能力信息就本地四档。
#[test]
fn thinking_levels_follow_the_model_entry() {
    let _g = env_lock();
    let config = Config::default();
    let mut s = Session::staging(&config, llm(), registry());
    assert_eq!(
        s.thinking_levels(),
        ["none", "low", "high", "max"],
        "回退四档"
    );

    s.llm.model = "m1".into();
    s.model_infos = Some(vec![crate::llm::ModelInfo {
        id: "m1".into(),
        effort: Some(crate::llm::ModelEffort {
            supported_levels: vec!["low".into(), "max".into()],
            default_level: Some("low".into()),
        }),
        ..Default::default()
    }]);
    assert_eq!(s.thinking_levels(), ["none", "low", "max"], "服务端说了算");

    // 别的模型 / 没有 effort 字段 → 回退
    s.llm.model = "m2".into();
    assert_eq!(s.thinking_levels(), ["none", "low", "high", "max"]);
}

/// 每个请求最多 20 个文档块（服务端硬限制，2026-11-29 实测）：超过就把**最老的**降级成
/// 占位文本；图片块不动；`all_parts = true`（服务端已报 400 的兜底）时连认不出的 id 也算。
#[test]
fn document_budget_downgrades_the_oldest_parts() {
    let _g = env_lock();
    let config = Config::default();
    let mut s = Session::staging(&config, llm(), registry());
    let push = |s: &mut Session, id: &str| {
        s.messages.push(Message::user_with_attachments(
            "",
            &[Delivered::Uploaded {
                file_id: id.to_string(),
            }],
        ));
    };
    for i in 0..21 {
        let id = format!("file-doc{i}");
        s.attachments.files.insert(
            format!("{id}#x"),
            FileEntry {
                file_id: id.clone(),
                expires_at: None,
                kind: FileKind::Doc,
            },
        );
        push(&mut s, &id);
    }
    // 一张图（`kind = Image`）不该被降级
    push(&mut s, "file-img");
    assert!(s.enforce_document_budget(false), "21 个文档 → 该降级最老的");
    let file_parts: Vec<String> = s
        .messages
        .iter()
        .filter_map(|m| match &m.content {
            Some(Content::Parts(parts)) => Some(
                parts
                    .iter()
                    .filter_map(|p| p.get("file_id").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(file_parts.len(), 21, "降级一个、剩 20 个文档 + 1 张图");
    assert!(
        !file_parts.contains(&"file-doc0".to_string()),
        "最老的被换掉"
    );
    assert!(file_parts.contains(&"file-img".to_string()), "图不动");
    // 再压一次就没得压了
    assert!(!s.enforce_document_budget(false), "已经不超了");

    // 兜底：认不出哪些是文档（`attachments` 里没登记）也要能压
    let mut blind = Session::staging(&config, llm(), registry());
    for i in 0..22 {
        push(&mut blind, &format!("file-x{i}"));
    }
    assert!(blind.enforce_document_budget(true), "all_parts 兜底该降级");
}

/// 文档**没有内联退路**：`files.api = false` 时一份都不投递（不像图片能回退 base64）。
///
/// 离线：`api = false` 压根走不到上传。
#[test]
fn settle_output_never_inlines_documents() {
    let _g = env_lock();
    let dir = pie_dir_tmp("doc-settle");
    std::fs::create_dir_all(&dir).unwrap();
    let pdf = dir.join("a.pdf");
    std::fs::write(&pdf, b"%PDF-1.7\n").unwrap();
    let config = Config {
        files: config::FilesConfig {
            api: false,
            image_fallback: true, // 即使开了内联，文档也没有这条路
            ..Default::default()
        },
        ..Default::default()
    };
    let mut s = Session::staging(&config, llm(), registry());
    let mut out = ToolOutput {
        attachments: vec![Attachment::File {
            path: pdf.clone(),
            mime: "application/pdf".into(),
            size: 9,
            purpose: Purpose::TextRecognition,
        }],
        ..ToolOutput::text("已读取文档（内容会随本次请求一起发送；看不到说明这次没能投递）")
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let call = ToolCall {
        id: "c1".into(),
        kind: "function".into(),
        function: FunctionCall {
            name: "read".into(),
            arguments: "{}".into(),
        },
    };
    let delivered = rt.block_on(s.settle_output(&call, &mut out));
    assert!(delivered.is_empty(), "文档没有内联退路：{delivered:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 头区的 `attachments`（插件交附件的唯一通道）：路径 → 与 `read` 同一条投递路，
/// 且**读出来就从头区摘掉**（宿主消费的键，模型看不到）；
/// 不存在的文件 / 不是图片也不是文档的扩展名 / 认不出的 `purpose` → 只告警跳过，不拖死同批其它条目。
#[test]
fn header_attachments_are_resolved_and_stripped_at_delivery() {
    let _g = env_lock();
    let dir = pie_dir_tmp("header-attachments");
    std::fs::create_dir_all(&dir).unwrap();
    let png = dir.join("x.png");
    std::fs::write(&png, b"fake-png").unwrap();
    let txt = dir.join("note.txt");
    std::fs::write(&txt, b"hi").unwrap();
    let pdf = dir.join("a.pdf");
    std::fs::write(&pdf, b"%PDF-1.7\n").unwrap();

    let config = Config {
        files: config::FilesConfig {
            api: false,
            // 内联那条路开着：能拿到 `Inline` 就证明这张图**真被解析成附件**了
            image_fallback: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut s = Session::staging(&config, llm(), registry());
    let mut out = ToolOutput::text("ok");
    out.headers.push(("lines".into(), json!("1-1")));
    out.headers.push((
        "attachments".into(),
        json!([
            png.display().to_string(),
            dir.join("missing.png").display().to_string(),
            txt.display().to_string(),
            {"path": pdf.display().to_string(), "purpose": "不是一档"},
        ]),
    ));
    let call = ToolCall {
        id: "c1".into(),
        kind: "function".into(),
        function: FunctionCall {
            name: "shot".into(),
            arguments: "{}".into(),
        },
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let delivered = rt.block_on(s.settle_output(&call, &mut out));

    assert!(
        matches!(&delivered[..], [Delivered::Inline { .. }]),
        "只该投递那张图（其余三条跳过）：{delivered:?}"
    );
    // 宿主消费的键摘掉了，别的键原样留着 —— 模型看到的文本里不能再有这一条
    assert!(
        !out.headers.iter().any(|(k, _)| k == "attachments"),
        "{out:?}"
    );
    assert!(out.headers.iter().any(|(k, _)| k == "lines"), "{out:?}");
    let text = out.to_text();
    assert!(!text.contains("attachments"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `files.api = false`（端点没有 Files API）+ `vision = true`（默认）+ `image_fallback = true`
/// → **回退内联 base64**：`settle_output` 产出 `Delivered::Inline`，消息 content 是 `image_url` part。
///
/// ⚠ `image_fallback` 默认是 `true`（`[files] api` 默认也关着 → 图默认靠内联给模型），
/// 所以这条退路现在要显式打开。
///
/// 用 `block_on` 而不是 `#[tokio::test]`：与旁边那个用例同款写法（不过这里没持环境锁）。
#[test]
fn settle_output_falls_back_to_inline_only_when_enabled() {
    let _g = env_lock();
    let dir = std::env::temp_dir().join(format!("pie-settle-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let png = dir.join("x.png");
    std::fs::write(&png, b"fake-png").unwrap();

    let config = Config {
        files: config::FilesConfig {
            api: false,
            image_fallback: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut s = Session::staging(&config, llm(), registry());
    let text = "已读取图片（数据会随本次请求一起发送；看不到内容说明这次没能投递）";
    let mut out = ToolOutput {
        attachments: vec![Attachment::Image {
            path: png.clone(),
            mime: "image/png".into(),
            size: 8,
            dim: Some((13, 7)),
        }],
        ..ToolOutput::text(text)
    };
    let call = ToolCall {
        id: "call_1".into(),
        kind: "function".into(),
        function: FunctionCall {
            name: "read".into(),
            arguments: "{}".into(),
        },
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let delivered = rt.block_on(s.settle_output(&call, &mut out));

    assert_eq!(delivered.len(), 1, "没有 Files API 就该内联");
    assert!(
        matches!(&delivered[0], Delivered::Inline { .. }),
        "{delivered:?}"
    );
    assert!(s.attachments.files.is_empty(), "内联不上传，不该有记录");
    let msg = Message::user_with_attachments(ATTACHMENTS_NOTE, &delivered);
    let Some(Content::Parts(parts)) = &msg.content else {
        panic!("内联后该是 parts：{:?}", msg.content);
    };
    assert!(parts.iter().any(|p| p["type"] == "image_url"), "{parts:?}");
    assert!(parts.iter().any(|p| p["type"] == "text"), "{parts:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 副本与上传解绑：`store_copy` 不管 `files.api` 都把字节落进**会话目录**（内容寻址、同内容只一份）。
#[test]
fn store_copy_lands_in_the_session_dir_regardless_of_files_api() {
    let _g = env_lock();
    let dir = pie_dir_tmp("copy");
    let config = Config {
        files: config::FilesConfig {
            api: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let s = Session::new(&config, Some(dir.join("s").as_path()), llm(), registry());
    let path = s.store_copy(b"bytes", ".png").expect("副本该落盘");
    assert!(
        path.starts_with(dir.join("s").join("files")),
        "落到会话目录：{}",
        path.display()
    );
    assert!(path.exists());
    assert_eq!(
        s.store_copy(b"bytes", ".png").expect("再来一次"),
        path,
        "内容寻址：同内容就同一份"
    );
    assert!(!storage().files().exists(), "durable 会话不写全局池");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 图片副本跟会话走（`<会话>/files/`）—— 暂存会话也一样，随它一起被回收。
#[test]
fn store_copy_lands_under_a_staging_session_too() {
    let _g = env_lock();
    let s = session();
    let path = s.store_copy(b"bytes", ".jpg").expect("跟会话落盘");
    assert!(
        path.starts_with(&s.path),
        "该落在会话目录下：{} vs {}",
        path.display(),
        s.path.display()
    );
}

/// 没开 `files.api`（或模型不支持）时不上传，但**会话里的副本照落**（那就是原件）；
/// 全局池 `files/` 不该因此多出一份。
///
/// 用 `block_on` 而不是 `#[tokio::test]`：环境锁的 guard 不能跨 await 持有。
#[test]
fn ensure_image_file_is_none_when_disabled() {
    let _g = env_lock();
    let dir = pie_dir_tmp("disabled");
    let config = Config {
        files: config::FilesConfig {
            api: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut s = Session::new(&config, Some(dir.join("s").as_path()), llm(), registry());
    let rt = tokio::runtime::Runtime::new().unwrap();
    assert!(
        rt.block_on(s.ensure_image_file(b"bytes", "image/png"))
            .is_none()
    );
    assert!(s.attachments.files.is_empty());
    assert!(
        std::fs::read_dir(dir.join("s").join("files"))
            .map(|d| d.count())
            .unwrap_or(0)
            == 1,
        "不开上传也要留一份会话里的副本"
    );
    assert!(
        !storage().files().exists(),
        "全局池只给没有会话语境的裸 `Ctx` 兜底"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 窗口摘要在 `load` 时要**重建**回来：文件里的旧 system 被丢掉，但 `meta.windows`
/// 记着窗口块，按当前 `head/tail` 重新生成摘要 system 消息。
/// （不重建的话 resume 后模型就看不到被归档的历史了。）
#[test]
fn load_rebuilds_window_summaries() {
    let _g = env_lock();
    let dir = pie_dir_tmp("win");
    std::fs::create_dir_all(storage().session_context("test-session")).unwrap();
    let block = storage()
        .session_context("test-session")
        .join("session-abc.txt");
    let raw = json!([
        {"role": "user", "content": "旧问题"},
        {"role": "assistant", "content": "旧答复"}
    ]);
    std::fs::write(&block, serde_json::to_string(&raw).unwrap()).unwrap();
    let path = dir.join("s.jsonl");
    let meta = json!({
        "windows": [block.display().to_string()],
        "usage": {"calls": 1}
    });
    write_session(
        &path,
        meta,
        &[json!({"role": "user", "content": "当前问题"})],
    );

    let config = Config {
        compaction: Some(config::CompactionConfig::default()),
        ..Config::default()
    };
    let s = Session::load(&path, &config, llm(), registry()).expect("load");
    assert_eq!(s.messages.len(), 3, "system prompt + 窗口摘要 + 真实消息");
    assert_eq!(s.messages[0].role, "system");
    assert!(s.messages[0].compaction.is_none(), "第一条是当前提示词");
    assert!(
        matches!(s.messages[1].compaction, Some(Compaction::Session { .. })),
        "窗口摘要要重建回来"
    );
    let text = s.messages[1].content_text();
    assert!(text.starts_with(context::WINDOW_SUMMARY_MARKER), "{text}");
    assert!(text.contains("旧问题") && text.contains("旧答复"), "{text}");
    assert_eq!(s.messages[2].role, "user");
    assert_eq!(s.turn_count, 1, "window 摘要不是轮次");
    let _ = std::fs::remove_dir_all(&dir);
}

/// TUI resume 回放用：`history()` 按消息顺序展开压缩指针。
#[test]
fn history_expands_compaction_pointers() {
    let _g = env_lock();
    let dir = pie_dir_tmp("full-history");
    std::fs::create_dir_all(storage().session_context("test-session")).unwrap();
    let config = Config::default();
    let mut s = Session::staging(&config, llm(), registry());

    // 工具级：落盘的是被截断的那份输出全文（纯文本，不是消息）
    let full_text = "line1\nline2\nline3\n";
    let spill = raw(full_text, "tool");
    let mut tool = Message::tool_result(
        "call_1",
        "bash",
        format!(
            "[exit=0]\n\n[工具输出全文已保存: {}]\n\nline1",
            spill.display()
        ),
    );
    tool.compaction = Some(Compaction::tool(&spill));
    s.messages.push(tool);

    // 轮次级：落盘的是整段原文（JSON 数组，首条是 user）
    let raws = [
        Message::user("旧问题"),
        Message {
            role: "assistant".into(),
            content: Some(Content::Text("旧答复".into())),
            ..Default::default()
        },
    ];
    let blob = serde_json::to_string(&Value::Array(
        raws.iter()
            .map(|m| serde_json::to_value(m).unwrap())
            .collect(),
    ))
    .unwrap();
    let turn = raw(&blob, "turn");
    let mut summary = Message::assistant(format!("[轮次原文已保存: {}]\n\n旧答复", turn.display()));
    summary.compaction = Some(Compaction::turn(Some(&turn), Some(3)));
    s.messages.push(summary);

    let full = s.history();
    let expanded = full
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("call_1"))
        .expect("工具级消息还在");
    let text = expanded.content_text();
    assert!(text.ends_with(full_text), "工具级展开成落盘全文：{text}");
    assert!(text.starts_with("[exit=0]"), "头区（退出码）要保住：{text}");
    assert!(
        full.iter()
            .any(|m| m.role == "assistant" && m.content_text() == "旧答复"),
        "轮次级展开成原文序列：{full:?}"
    );
    assert!(
        !full
            .iter()
            .any(|m| matches!(m.compaction, Some(Compaction::Turn { .. }))),
        "指针消息都展开完了"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 落盘文件不在了（被删了 / 换了数据根）→ 退回压缩形式本身，不装成功。
#[test]
fn history_falls_back_when_raw_is_gone() {
    let _g = env_lock();
    let dir = pie_dir_tmp("full-history-gone");
    std::fs::create_dir_all(storage().session_context("test-session")).unwrap();
    let config = Config::default();
    let mut s = Session::staging(&config, llm(), registry());

    let turn = raw("[]", "turn");
    let mut summary = Message::assistant(format!("[轮次原文已保存: {}]\n\n旧答复", turn.display()));
    summary.compaction = Some(Compaction::turn(Some(&turn), Some(3)));
    s.messages.push(summary);
    std::fs::remove_file(&turn).unwrap();

    let full = s.history();
    assert!(
        full.iter()
            .any(|m| m.content_text().contains("[轮次原文已保存")),
        "退回压缩形式：{full:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `history_arc` 是**失效缓存**：命中时**不读盘**（把落盘件删了照样给同一份展开结果），
/// 一旦有新写入（entries 变了）就重算。
#[test]
fn history_arc_caches_and_invalidates() {
    let _g = env_lock();
    let dir = pie_dir_tmp("history-cache");
    std::fs::create_dir_all(storage().session_context("test-session")).unwrap();
    let config = Config::default();
    let mut s = Session::staging(&config, llm(), registry());

    // 一条工具级指针：展开要读那个落盘件（这就是要省掉的那次磁盘 IO）
    let spill = raw("line1\nline2\n", "tool");
    let mut tool = Message::tool_result(
        "call_1",
        "bash",
        format!("[工具输出全文已保存: {}]\n\nline1", spill.display()),
    );
    tool.compaction = Some(Compaction::tool(&spill));
    s.push_message(tool);

    let first = s.history_arc();
    assert!(
        first
            .iter()
            .any(|m| m.content_text().ends_with("line1\nline2\n")),
        "展开成落盘全文：{first:?}"
    );
    // 删掉落盘件：命中缓存的话不再读盘，结果与刚才一模一样
    std::fs::remove_file(&spill).unwrap();
    let cached = s.history_arc();
    assert!(
        std::sync::Arc::ptr_eq(&first, &cached),
        "命中缓存：应当拿到同一个 Arc（没重算、没读盘）"
    );

    // 再写一条（entries 变了）→ 锚点失效 → 重算，这次发现落盘件没了 → 退回压缩形式
    s.push_message(Message::user("再来一句"));
    let rebuilt = s.history_arc();
    assert!(
        !std::sync::Arc::ptr_eq(&cached, &rebuilt),
        "有新 entry：缓存必须失效"
    );
    assert!(
        rebuilt
            .iter()
            .any(|m| m.content_text().contains("[工具输出全文已保存")),
        "重算时发现落盘件没了 → 退回压缩形式：{rebuilt:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 转录快照：每轮**重写**（不是追加），解释器的 `history()` 读它。
///
/// `exec` 的 `PIE_TRANSCRIPT` 就是**活的会话文件**（快照那套已删）。
///
/// - 普通（durable）会话：`Some(<会话目录>/session.jsonl)`，而且每事件落盘 → 随时能读到；
/// - 临时会话 / 还没写过消息的会话：`None`（解释器里 `history()` 空）。
#[test]
fn repl_transcript_is_the_live_session_file() {
    let dir = std::env::temp_dir().join(format!("pie-live-transcript-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = Config {
        storage: crate::config::Storage::at(&dir),
        ..Config::default()
    };
    let mut s = Session::at(dir.join("s1"), &config, llm(), registry());
    assert_eq!(s.transcript_for_tools(), None, "还没写过消息 → 文件都没有");

    s.push_user("第一问");
    let got = s.transcript_for_tools().expect("该有会话文件");
    assert_eq!(got, dir.join("s1").join(crate::entry::FILE));
    let body = std::fs::read_to_string(&got).unwrap();
    assert!(body.contains("第一问"), "{body:?}");

    // 临时会话：不落盘 → 没有转录文件
    let mut e = Session::staging(&config, llm(), registry());
    e.push_user("hi");
    assert_eq!(e.transcript_for_tools(), None);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 默认会话目录名：`chat-<本地时间 YYYYMMDD-HHMMSS>_<微秒 6 位>`（可读 + 可字典序排 + 不撞名）。
#[test]
fn new_session_dir_is_named_with_a_local_timestamp() {
    let config = Config {
        storage: crate::config::Storage::at("/tmp/pie-sessions"),
        ..Config::default()
    };
    let dir = Session::new(&config, None, llm(), registry()).path.clone();
    assert_eq!(
        dir.parent(),
        Some(std::path::Path::new("/tmp/pie-sessions/sessions"))
    );
    let name = dir.file_name().unwrap().to_str().unwrap();
    let stamp = name.strip_prefix("chat-").expect("前缀 chat-");
    let (time, micros) = stamp.split_once('_').expect("下划线分开时间与微秒");
    let (date, clock) = time.split_once('-').expect("日期与时间用 - 分开");
    assert_eq!((date.len(), clock.len(), micros.len()), (8, 6, 6), "{name}");
    assert!(
        date.chars()
            .chain(clock.chars())
            .chain(micros.chars())
            .all(|c| c.is_ascii_digit()),
        "全是数字，不能带负号/字母：{name}"
    );
}

/// 落盘是**原子**的（写同目录临时件再 `rename`）：内容整份替换、目录里不留临时件。
///
/// 为什么钉它：会话是**用户数据的唯一副本**，直接 `fs::write` 到目标上、写到一半崩就是
/// 一份截断的会话（目录里其它落盘早就是 temp + rename 了）。
#[test]
fn save_appends_when_nothing_was_compacted_and_rewrites_after() {
    let dir = std::env::temp_dir().join(format!("pie-save-atomic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = Config {
        storage: crate::config::Storage::at(&dir),
        ..Config::default()
    };
    let mut s = Session::new(&config, Some(&dir.join("atomic")), llm(), registry());
    s.push_user("第一轮");
    s.save().unwrap();
    let file = s.path.join(crate::entry::FILE);
    let first = std::fs::read_to_string(&file).unwrap();
    assert!(first.contains("第一轮"));

    // 没压缩过 → **只追加**：旧内容逐字节保留
    s.push_user("第二轮");
    s.save().unwrap();
    let after = std::fs::read_to_string(&file).unwrap();
    assert!(after.starts_with(&first), "旧内容必须逐字节保留（只追加）");
    assert!(after.contains("第二轮"));

    // 就地改过（压缩）→ 下次 save **整份重写**（压实），垃圾行不再留着
    {
        use std::io::Write;
        let mut fh = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        fh.write_all(b"{\"type\":\"title\",\"id\":\"e99\",\"title\":\"garbage\"}\n")
            .unwrap();
    }
    s.mark_dirty(); // 等价于"压缩过"
    s.save().unwrap();
    let compacted = std::fs::read_to_string(&file).unwrap();
    assert!(
        !compacted.contains("garbage"),
        "压实要整份重写：{compacted}"
    );

    // 目录里不留临时件
    let leftovers: Vec<String> = std::fs::read_dir(&s.path)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "残留临时件：{leftovers:?}");

    // 压实后再追加，仍然自洽（parent_id 续得上）
    s.push_user("第三轮");
    s.save().unwrap();
    let reloaded = Session::load(&s.path, &config, llm(), registry()).expect("load");
    assert!(
        reloaded
            .messages
            .iter()
            .any(|m| m.content_text().contains("第三轮"))
    );
}

/// fork-delta：子会话只存自己的增量，父历史由 `header.fork` 指过去。
#[test]
fn forked_child_stores_only_its_delta() {
    let root = std::env::temp_dir().join(format!("pie-fork-delta-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let config = Config {
        storage: crate::config::Storage::at(&root),
        ..Config::default()
    };
    let pdir = root.join("sessions").join("parent");
    let mut parent = Session::new(&config, Some(pdir.as_path()), llm(), registry());
    parent.push_user("父问题");
    parent.push_message(Message::assistant("父答复"));
    parent.save().expect("父落盘");
    let leaf = parent
        .journal
        .entries
        .last()
        .expect("fork 点")
        .id()
        .to_string();

    let cdir = pdir.join("children").join("k");
    let mut child = Session::new(&config, Some(cdir.as_path()), llm(), registry());
    child.fork_delta(
        &parent.messages.clone(),
        Some((
            crate::entry::Fork {
                session: "parent".to_string(),
                path: "../..".to_string(),
                entry: leaf,
            },
            Some("parent".to_string()),
        )),
    );
    child.push_user("子问题");
    child.save().expect("子落盘");

    // 子文件里**没有**父的正文（只多了 header.fork 一个指针）
    let raw = std::fs::read_to_string(cdir.join(crate::entry::FILE)).unwrap();
    assert!(!raw.contains("父问题"), "子文件不该复制父历史：{raw}");
    assert!(raw.contains("子问题"));
    assert!(raw.contains("\"fork\""), "{raw}");

    // 载入时按 fork 点物化 → 父的两条 + 自己那条都在
    let back = Session::load(&cdir, &config, llm(), registry()).expect("载入子会话");
    let texts: Vec<String> = back.messages.iter().map(|m| m.content_text()).collect();
    assert!(texts.iter().any(|t| t.contains("父问题")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("父答复")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("子问题")), "{texts:?}");
}

/// fork 点不在了（父被压实过 / 被手工改过）→ **明确报错**，不静默退化成空上下文。
#[test]
fn a_vanished_fork_point_is_an_error() {
    let root = std::env::temp_dir().join(format!("pie-fork-gone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let config = Config {
        storage: crate::config::Storage::at(&root),
        ..Config::default()
    };
    let pdir = root.join("sessions").join("parent");
    let mut parent = Session::new(&config, Some(pdir.as_path()), llm(), registry());
    parent.push_user("父问题");
    parent.save().expect("父落盘");

    let cdir = pdir.join("children").join("k");
    let mut child = Session::new(&config, Some(cdir.as_path()), llm(), registry());
    child.fork_delta(
        &parent.messages.clone(),
        Some((
            crate::entry::Fork {
                session: "parent".to_string(),
                path: "../..".to_string(),
                entry: "e999".to_string(), // 不存在的点
            },
            Some("parent".to_string()),
        )),
    );
    child.save().expect("子落盘");

    let err = Session::load(&cdir, &config, llm(), registry()).expect_err("应当报错");
    assert!(err.contains("fork 点"), "{err}");
    assert!(err.contains("Brief"), "要给出出路：{err}");
}

/// 压缩 = **一条 entry**（不再整份重写）：文件只追加、fork 点因此不会失效，
/// 载入时按 `range` 投影出摘要。
#[test]
fn compaction_is_an_entry_not_a_rewrite() {
    let root = std::env::temp_dir().join(format!("pie-compact-entry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let config = Config {
        storage: crate::config::Storage::at(&root),
        // 压缩默认是关的，这条用例要真压 → 显式打开
        compaction: Some(config::CompactionConfig::default()),
        ..Config::default()
    };
    let mut s = Session::new(&config, Some(&root.join("cmp")), llm(), registry());
    s.push_user("第一问");
    s.push_message(Message::assistant("第一答"));
    s.save().expect("save");
    let file = s.path.join(crate::entry::FILE);
    let before = std::fs::read_to_string(&file).unwrap();
    let fork_point = s.journal.entries.last().unwrap().id().to_string();

    s.push_user("第二问");
    s.push_message(Message::assistant("第二答"));
    let stats = s.compact(context::CompactMode::Turns);
    assert!(stats.turns >= 1, "应当压掉一轮：{stats:?}");
    s.save().expect("save");

    // ① 只追加：旧内容逐字节保留（没有压实重写）
    let after = std::fs::read_to_string(&file).unwrap();
    assert!(after.starts_with(&before), "文件被重写了：\n{after}");
    assert!(after.contains("\"kind\":\"turn\""), "缺少压缩条目：{after}");
    // ② 旧 fork 点仍然有效（父压缩不再让子会话失效）
    let reloaded_log = crate::entry::read(&file).unwrap();
    assert!(
        crate::entry::project(&reloaded_log, Some(&fork_point)).is_ok(),
        "压缩后 fork 点应当仍然可投影"
    );

    // ③ 载入后视图 = 摘要 + 最后一轮
    let back = Session::load(&s.path, &config, llm(), registry()).expect("load");
    let texts: Vec<String> = back.messages.iter().map(|m| m.content_text()).collect();
    assert!(texts.iter().any(|t| t.contains("第二答")), "{texts:?}");
    // 第一轮的叶子（第一答）已被摘要替代（引用块 + 头尾 + 指针那条）
    assert!(
        texts
            .iter()
            .any(|t| t.contains("第一答") && t.contains("saved")),
        "第一轮应被摘要替代：{texts:?}"
    );
    // 轮次级压缩不动 user
    assert!(texts.iter().any(|t| t == "第一问"), "{texts:?}");
}

/// **手动 `/compact` 之后旧水位作废** —— 否则下一句（用户实际遇到的那个“继续”）
/// 会因“水位超过软阈值”再自动压一次（因为服务器报的那个数不会因压缩而变小）。
#[test]
fn manual_compact_invalidates_the_watermark() {
    let root = std::env::temp_dir().join(format!("pie-watermark-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let config = Config {
        storage: crate::config::Storage::at(&root),
        compaction: Some(config::CompactionConfig::default()),
        // 软阈值压到 1000，方便“水位早已超标”这件事造出来（不依赖真窗口大小）
        auto_compact_threshold: Some(1000),
        ..Config::default()
    };
    let mut s = Session::new(&config, Some(&root.join("s")), llm(), registry());
    s.push_user("第一问");
    s.push_message(Message::assistant("第一答"));
    s.push_user("第二问");
    s.push_message(Message::assistant("第二答"));
    // 服务器报了一个远超软阈值的数（跟真实历史无关，这就是“旧水位”）
    s.usage.record(&usage(50_000));

    // 手动压（跳过水位）——真压了东西，于是水位作废
    let manual = s.compact(context::CompactMode::Auto);
    assert!(manual.turns >= 1, "手动压缩应当真压一轮：{manual:?}");
    assert!(s.compaction.watermark_stale, "压过之后水位就必须标成过时");

    // 用户接着说话（这就是他遇到的“继续”）：又一轮变“已完成”
    s.push_user("继续");
    s.push_message(Message::assistant("好的"));
    let (stats, _) = s.maybe_compact_tracked();
    assert_eq!(
        (stats.tools, stats.turns),
        (0, 0),
        "旧水位不能拿来再压一次：{stats:?}"
    );

    // 来了一次真上报（aturn 里也会这么清）→ 水位重新可信
    s.usage.record(&usage(50_000));
    s.compaction.watermark_stale = false;
    s.push_user("再继续");
    s.push_message(Message::assistant("好"));
    let (stats, _) = s.maybe_compact_tracked();
    assert!(stats.turns >= 1, "新上报后水位超标就该正常压：{stats:?}");
}

/// `-r` 回来时同样要判：日志里“压缩”晚于“最后一次用量上报” → 那个上报数是旧水位。
#[test]
fn load_marks_the_watermark_stale_when_a_compaction_came_last() {
    let root = std::env::temp_dir().join(format!("pie-wm-load-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let config = Config {
        storage: crate::config::Storage::at(&root),
        compaction: Some(config::CompactionConfig::default()),
        auto_compact_threshold: Some(1000),
        ..Config::default()
    };
    let mut s = Session::new(&config, Some(&root.join("s")), llm(), registry());
    s.push_user("一");
    s.push_message(Message::assistant("甲"));
    s.push_user("二");
    s.push_message(Message::assistant("乙"));
    s.usage.record(&usage(50_000));
    s.save().expect("save");

    // 没压过 → 水位可信
    let before = Session::load(&s.path, &config, llm(), registry()).expect("load");
    assert!(
        !before.compaction.watermark_stale,
        "未压过的会话，上报值仍然可信"
    );

    // 压一次再落盘 → 下次载入必须标成过时
    assert!(s.compact(context::CompactMode::Turns).turns >= 1);
    s.save().expect("save");
    let after = Session::load(&s.path, &config, llm(), registry()).expect("load");
    assert!(after.compaction.watermark_stale, "压缩晚于上报 → 水位过时");
}

/// 扩展排的队：**排队档**在 `submit` 时**不生效**（回执只说「已受理」），到 apply point 才落地；
/// **立即档**（`cancel`）当场生效（不碰 `&mut self`）。
#[test]
fn queued_actions_land_at_the_apply_point_and_immediate_ones_do_not_wait() {
    let mut s = session();
    s.push_user("hi");
    assert_eq!(s.messages.len(), 2, "system + user");

    let receipt = s.actions.submit("reset", json!({}));
    assert_eq!(receipt["effective"], "next_step");
    assert_eq!(s.messages.len(), 2, "排队档不该在 submit 时就生效");

    s.drain_actions();
    assert_eq!(s.messages.len(), 1, "apply point 之后只留 system prompt");

    let receipt = s.actions.submit("cancel", json!({}));
    assert_eq!(receipt["effective"], "now");
    assert!(s.cancel_handle().is_cancelled(), "cancel 是立即档");
}

/// 白名单外的动作当场拒绝，并把可用方法列出来（插件写错了要能自己看出来）。
#[test]
fn unknown_actions_are_rejected_with_the_whitelist() {
    let s = session();
    let receipt = s.actions.submit("rm_rf", json!({}));
    assert_eq!(receipt["ok"], false);
    assert!(
        receipt["error"].as_str().unwrap().contains("reset"),
        "报错要列出可用方法：{receipt}"
    );
}

/// 同步订阅者可以**否决**一次工具调用：`Err(理由)` → 那次调用**不执行**，
/// 但仍然落一条配对的 tool 消息（`[策略拒绝] …`）—— `tool_call` ↔ `tool` 配对不能破。
#[test]
fn a_sync_subscriber_can_veto_a_tool_call() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let marker = std::env::temp_dir().join(format!("pie-veto-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let s = session();
        // 只拦「命令里含 rm 」的 bash
        let _sub = s.on("tool_call", |ev| match ev {
            Event::Turn(TurnEvent::ToolCall { name, arguments })
                if name == "bash" && arguments.contains("rm ") =>
            {
                Err("检测到 rm".to_string())
            }
            _ => Ok(()),
        });
        // 跑得起来就会创建 marker
        let command = format!("rm -f /definitely/not/here && touch {}", marker.display());
        let outcomes = s.tool_call(&[shell_call("c1", &command)], true).await;
        let text = texts(&outcomes);
        assert!(text[0].starts_with("[策略拒绝]"), "{text:?}");
        assert!(text[0].contains("检测到 rm"), "{text:?}");
        assert!(!marker.exists(), "被否决的调用不该真的执行：{text:?}");
        let _ = std::fs::remove_file(&marker);
    });
}

/// 多个同步订阅者：**任一个 `Err` 就否决**，理由全收集（不短路）；没人否决 → 照常执行。
#[test]
fn any_denial_blocks_and_reasons_are_joined() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let s = session();
        let _a = s.on("tool_call", |_| Err("甲：危险命令".to_string()));
        let _b = s.on("tool_call", |_| Ok(()));
        let _c = s.on("tool_call", |_| Err("丙：不在白名单".to_string()));
        let outcomes = s.tool_call(&[shell_call("c1", "echo hi")], true).await;
        let text = texts(&outcomes);
        assert!(text[0].contains("甲：危险命令"), "{text:?}");
        assert!(
            text[0].contains("丙：不在白名单"),
            "理由要全（不短路）：{text:?}"
        );
        assert!(!text[0].contains("hi"), "没执行就不该有输出：{text:?}");

        // 退订之后（把前三个订阅都丢掉）就恢复了
        drop((_a, _b, _c));
        let outcomes = s.tool_call(&[shell_call("c1", "echo hi")], true).await;
        assert!(
            texts(&outcomes)[0].contains("hi"),
            "没人否决就该照常跑：{:?}",
            texts(&outcomes)
        );
    });
}

/// 一个插件脚本注册多个工具 → **一份** `tool:<owner>` entry（`data.tools` 自描述），
/// 载入时按 `data.tools` 拆回各工具；老数据（直接是状态）仍能读。
#[test]
fn tool_states_are_grouped_by_owner() {
    let dir = std::env::temp_dir().join(format!("pie-owner-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = Config {
        storage: crate::config::Storage::at(&dir),
        ..Config::default()
    };
    let reg = registry()
        .with_owner("gh_issue", "gh")
        .with_owner("gh_pr", "gh");
    let mut s = Session::new(&config, Some(&dir.join("own.jsonl")), llm(), reg);
    s.state
        .tool_states()
        .commit("gh_issue", json!({"repo": "o/r"}));
    s.state.tool_states().commit("gh_pr", json!({"n": 3}));
    s.save().expect("save");

    let text = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
    assert!(text.contains("\"custom_type\":\"tool:gh\""), "{text}");
    assert!(!text.contains("tool:gh_issue"), "同 owner 只写一条：{text}");

    let back = Session::load(&s.path, &config, llm(), registry()).expect("load");
    let states = back.state.tool_states();
    assert_eq!(states.get("gh_issue"), Some(json!({"repo": "o/r"})));
    assert_eq!(states.get("gh_pr"), Some(json!({"n": 3})));
    let _ = std::fs::remove_dir_all(&dir);
}

/// 插件级状态（动作 `set_hook_state` / `Session::set_hook_state` 写的那格）：
/// 纯钩子插件没有工具也能在会话里存东西；与同归属的工具共用一条 entry（`data.hooks`），
/// 落盘往返、`reset` 清掉。
#[test]
fn hook_state_shares_the_owner_entry_and_round_trips() {
    let dir = std::env::temp_dir().join(format!("pie-hook-state-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = Config {
        storage: crate::config::Storage::at(&dir),
        ..Config::default()
    };
    // `gh` 既是插件的名字（钩子写状态），又是它那个工具的归属
    let reg = registry().with_owner("gh_issue", "gh");
    let mut s = Session::new(&config, Some(&dir.join("hook.jsonl")), llm(), reg);
    s.set_hook_state("gh", json!({"cursor": "e42"}));
    s.set_hook_state("tagbot", json!({"turns": 2}));
    s.state
        .tool_states()
        .commit("gh_issue", json!({"repo": "o/r"}));
    s.save().expect("save");

    let text = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
    assert!(text.contains("\"custom_type\":\"tool:gh\""), "{text}");
    assert!(
        text.contains("\"custom_type\":\"tool:tagbot\""),
        "纯钩子插件也有 entry：{text}"
    );
    assert!(!text.contains("tool:gh_issue"), "同 owner 只写一条：{text}");

    let mut back = Session::load(&s.path, &config, llm(), registry()).expect("load");
    assert_eq!(
        back.state.tool_states().hook("gh"),
        Some(json!({"cursor": "e42"}))
    );
    assert_eq!(
        back.state.tool_states().hook("tagbot"),
        Some(json!({"turns": 2}))
    );
    // 同一个 owner 的工具状态与插件状态都在（两格不互踩）
    assert_eq!(
        back.state.tool_states().get("gh_issue"),
        Some(json!({"repo": "o/r"}))
    );
    // 再 `save` 一次：状态没变就不该重写（与工具状态同一个口径）
    back.save().expect("save again");
    let after = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
    assert_eq!(
        after.matches("\"custom_type\":\"tool:tagbot\"").count(),
        1,
        "没变就不重写：{after}"
    );

    back.reset();
    assert_eq!(
        back.state.tool_states().hook("tagbot"),
        None,
        "reset 清两格"
    );
    assert_eq!(back.state.tool_states().get("gh_issue"), None);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 事件帧里的 `ctx["state"]` / `ctx["hooks"]` 按事件分级带。

/// 事件没在 `Session::NAMES` 里？—— 无关键；这里钉的是：观察者返回 `Ok(())` 不影响任何东西，
/// 而 `ask` 在任何事件上都能收理由（只有 `tool_call` 拿它去做事）。
#[test]
fn ask_collects_reasons_for_any_event_but_only_tool_call_acts() {
    let s = session();
    let _sub = s.on("turn_done", |_| Err("不喜欢的答复".to_string()));
    let reasons = s
        .bus_handle()
        .ask(&Event::Session(crate::event::SessionEvent::TurnDone {
            answer: "x".into(),
            error: None,
            elapsed_ms: 1,
        }));
    assert_eq!(reasons, ["不喜欢的答复"]);
    assert!(
        s.bus_handle()
            .ask(&Event::Turn(TurnEvent::Answer { text: "x".into() }))
            .is_empty()
    );
}

/// 「运行时状态」节活在 `messages[0]` 末尾：每轮重拼、**幂等**（cwd 没变就逐字相同 →
/// 提示词前缀缓存不失效），cwd 变了只换尾部那节。
///
/// 它不进历史 → 轮次级压缩碰不到它：这正是「把状态变更插成一条 system 消息」那个做法
/// 的老病（span 就是「两个 user 之间的一切」）的解药。
#[test]
fn runtime_state_is_refreshed_in_place_on_the_system_prompt() {
    let _cwd = crate::config::cwd_guard(); // cwd 与 env 共用一个锁（见 cwd_guard 的注释）
    let saved = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("pie-rs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = Config {
        storage: crate::config::Storage::at(&dir),
        // 这条用例要真压一次（默认是关的）→ 显式打开
        compaction: Some(config::CompactionConfig::default()),
        ..Config::default()
    };
    let mut s = Session::staging(&config, llm(), registry());

    let before = s.messages[0].content_text();
    let heading = format!("<{}>", crate::config::RUNTIME);
    // 判据是「那节在**末尾**」，而且重拼不会凭空多出几节（别数绝对次数：正文里可能提到）。
    assert!(
        before.ends_with(&format!(
            "{heading}\n{}\n</{}>",
            crate::config::runtime_state(&std::env::current_dir().unwrap_or_default()),
            crate::config::RUNTIME
        )),
        "建会话时那节就该在末尾：{before}"
    );
    let sections = before.matches(&heading).count();
    let base = before[..before.rfind(&heading).unwrap()].to_string();

    // 幂等：故意连搅两次，逐字相同（不堆出第二节）
    s.sync_system(SystemSync::Runtime);
    s.sync_system(SystemSync::Runtime);
    assert_eq!(s.messages[0].content_text(), before, "cwd 没变就该逐字相同");

    // 轮到新 cwd：下一轮反映进去，而且**只有尾部那节变**（前面那段原样 → 缓存前缀照旧）
    let moved = std::env::temp_dir().join(format!("pie-rs-moved-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&moved);
    std::fs::create_dir_all(&moved).unwrap();
    let moved = moved.canonicalize().unwrap();
    std::env::set_current_dir(&moved).unwrap();
    s.sync_system(SystemSync::Runtime);
    let after = s.messages[0].content_text();
    assert!(after.starts_with(&base), "标题前面的那段不该变：{after}");
    assert_eq!(
        after.matches(&heading).count(),
        sections,
        "重拼不该多出几节：{after}"
    );
    assert!(
        after.contains(&moved.display().to_string()),
        "新 cwd 要写进去：{after}"
    );

    // 轮次级压缩压的是「两个 user 之间」→ system prompt 那节不受影响
    s.messages.push(Message::user("q1"));
    s.messages.push(Message::assistant("a1"));
    s.messages.push(Message::user("q2"));
    s.messages.push(Message::assistant("a2"));
    let (stats, _) = context::maybe_compact(&mut s.messages, &config, &s.path, Some(9_999_999));
    assert!(stats.turns > 0, "这一轮该被压掉");
    assert!(
        s.messages[0]
            .content_text()
            .contains(&moved.display().to_string()),
        "压缩后 cwd 还在：{}",
        s.messages[0].content_text()
    );

    std::env::set_current_dir(&saved).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&moved);
}

/// `/model`、`/thinking`：**只改本会话**（内存 + 客户端实例），**不写配置文件** ——
/// 会话级动作不该把"这次想换个模型"变成"以后所有会话的默认值"。
#[test]
fn set_model_and_thinking_are_session_scoped() {
    let _g = env_lock();
    let dir = pie_dir_tmp("setmodel");
    let path = dir.join("config.toml");
    let config = Config {
        config_file: Some(path.clone()),
        ..Default::default()
    };
    let mut s = Session::new(
        &config,
        Some(dir.join("s.jsonl").as_path()),
        llm(),
        registry(),
    );
    let model_before = s.config.model.clone();
    s.model("deepseek-v4-pro");
    assert_eq!(s.config.model, "deepseek-v4-pro");
    assert_eq!(s.llm.model, "deepseek-v4-pro", "客户端实例要同步");
    s.reasoning_effort("none");
    assert_eq!(s.config.reasoning_effort, "none");
    // **配置文件没被动过**：重的会话不该污染全项目 / 以后所有新会话的默认值
    assert!(
        !path.exists(),
        "`/model` / `/thinking` 不该写配置文件：{}",
        path.display()
    );
    assert_ne!(model_before, s.config.model);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `/stat` 报告：有会话文件行、有千分位、带用量 JSON。
#[test]
fn usage_report_mentions_budget_and_usage() {
    let _g = env_lock();
    let dir = pie_dir_tmp("stat");
    let path = dir.join("s.jsonl");
    let config = Config {
        context_window: Some(100_000),
        reserved_tokens: Some(4_000),
        ..Default::default()
    };
    let mut s = Session::new(&config, Some(path.as_path()), llm(), registry());
    s.push_user("hi");
    s.usage.record(&Usage {
        prompt_tokens: Some(1_234),
        ..Default::default()
    });
    let report = s.usage_report();
    assert!(report.contains("1,234"), "千分位：{report}");
    assert!(report.contains("输入预算"), "{report}");
    assert!(report.contains("上下文压缩：0 / 0 / 0"), "{report}");
    assert!(report.contains("API 用量"), "{report}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn round_trips_through_jsonl() {
    let config = Config::default();
    let path = tmp("rt.jsonl");
    let mut s = Session::new(&config, Some(path.as_path()), llm(), registry());
    assert_eq!(s.path, path);
    s.push_user("第一轮：读一下 Cargo.toml");
    // 走 `push_message`：真代码只这么加消息 —— 直接往 `messages`
    // 里塞会和 entry 流分叉，而「每事件落盘」之后 `save` 不再无条件从视图重建。
    s.push_message(Message::assistant("好的"));
    s.usage.record(&usage(10));
    s.save().expect("save");

    let back = Session::load(&path, &config, llm(), registry()).expect("load");
    assert_eq!(back.turn_count, 1);
    assert_eq!(back.title.as_deref(), Some("第一轮：读一下 Cargo.toml"));
    assert_eq!(back.usage.calls, 1);
    assert_eq!(back.usage.prompt_tokens, Some(10));
    assert_eq!(back.messages.len(), 3); // 重建的 system + user + assistant
    assert_eq!(back.messages[0].role, "system");
    assert_eq!(back.messages[1].role, "user");
    assert_eq!(back.messages[2].role, "assistant");
    let _ = std::fs::remove_file(&path);
}

/// 压缩事件的读回：旧键名（`raw_path` / `raw_hash` / 冗余 `level`）与新键名（`path` / `hash`）
/// 都能读（前者靠 `#[serde(alias)]`）；类型看 `kind`，坏的那条（未知 `kind`）只丢它自己。
#[test]
fn legacy_and_current_event_keys_both_load() {
    let config = Config::default();
    let dir = tmp("legacy-events");
    let old_path = PathBuf::from("/tmp/pie-legacy/context/bash-0123456789abcdef");
    let new_path = PathBuf::from("/tmp/pie-legacy/context/bash-fedcba9876543210");
    let meta = json!({
        "compaction_events": [
            {"ts": 1, "level": 1, "kind": "tool", "tool": "bash",
             "raw_path": old_path.display().to_string(), "raw_hash": "0123456789abcdef"},
            {"ts": 2, "level": 3, "kind": "session",
             "raw_path": "/tmp/pie-legacy/context/session-ff", "raw_hash": "ff", "summary": "旧摘要"},
            {"ts": 3, "kind": "tool", "tool": "bash",
             "path": new_path.display().to_string(), "hash": "fedcba9876543210"},
            {"ts": 4, "kind": "some-future-kind"},
        ]
    });
    write_session(&dir, meta, &[]);

    let s = Session::load(&dir, &config, llm(), registry()).expect("load");
    assert_eq!(
        s.compaction.events.len(),
        3,
        "未知 kind 只丢那条：{:?}",
        s.compaction.events
    );
    assert_eq!(s.compaction.events[0].level(), 1);
    assert_eq!(
        s.compaction.events[0].raw_path(),
        old_path.as_path(),
        "旧键 raw_path"
    );
    match &s.compaction.events[1] {
        context::CompactEvent::Session { summary, .. } => assert_eq!(summary, "旧摘要"),
        other => panic!("期望会话级事件：{other:?}"),
    }
    assert_eq!(
        s.compaction.events[2].raw_path(),
        new_path.as_path(),
        "新键 path"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 落盘把 C1 控制符 / U+2028 转义掉：否则按「Unicode 行边界」切行的读者（`splitlines()`）
/// 会把 U+0085 当换行 → 一条消息被劈成两半、整份 JSONL 读不出来。
#[test]
fn save_escapes_control_chars_that_break_line_readers() {
    let config = Config::default();
    let dir = tmp("c1");
    let mut s = Session::at(dir.clone(), &config, llm(), registry());
    let payload = "a\u{85}b\u{2028}c\u{9f}d";
    s.messages
        .push(Message::tool_result("call_1", "bash", payload));
    s.save().expect("save");

    let escape_check = |text: &str| {
        for c in text.chars() {
            assert!(
                !matches!(c, '\u{80}'..='\u{9f}' | '\u{2028}' | '\u{2029}'),
                "还有没转义的字符: U+{:04X}",
                c as u32
            );
        }
    };
    // meta.json 已经退场（会话真相全在 `session.jsonl`）→ 只查日志的转义
    let text = std::fs::read_to_string(dir.join(crate::entry::FILE)).expect("read");
    escape_check(&text);
    assert!(text.contains(r"\u0085"), "{text}");
    // 剩下的换行只有真正的行分隔 → 就是「splitlines 类读者也切不开」
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() >= 3, "header + system + tool：{lines:?}");
    for line in &lines {
        serde_json::from_str::<Value>(line).expect("每行都是合法 JSON");
    }
    // 转义对语义透明：读回来还是原来的字符
    let back = Session::load(&dir, &config, llm(), registry()).expect("load");
    let Some(Content::Text(back_text)) = back.messages.last().unwrap().content.as_ref() else {
        panic!("最后一条该是 tool 文本消息");
    };
    assert_eq!(back_text, payload);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 模型请求失败（外部因素）→ 历史里补一条带错误信息的 assistant 消息，**不留悬空提问**。
#[test]
fn failed_model_call_leaves_an_error_assistant_message() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        // 故意给个 reqwest 解析不了的地址：请求立刻失败、不联网、不重试
        let config = Config {
            base_url: "不是地址".into(),
            max_retries: 0,
            ..Config::default()
        };
        let mut s = Session::staging(
            &config,
            LlmClient::new(&config).expect("client"),
            registry(),
        );
        let err = s
            .aturn(
                "看一下这个 bug",
                None,
                None,
                RequestOptions::default().with_stream(Some(false)),
            )
            .await
            .expect_err("请求必定失败");
        let last = s.messages.last().expect("有消息");
        assert_eq!(last.role, "assistant", "失败后历史末尾该是一条 assistant");
        let Some(Content::Text(text)) = last.content.as_ref() else {
            panic!("错误回合该是纯文本 assistant");
        };
        assert!(text.starts_with(ERROR_TURN_PREFIX), "{text}");
        assert!(text.contains(&err.to_string()), "{text} / {err}");
        // user 后面跟着 assistant，不再是连续两条 user
        let roles: Vec<&str> = s.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["system", "user", "assistant"], "{roles:?}");
    });
}

/// 重试：**不新增 user 消息**，且把上一次的 `[请求失败] …` 清掉再发 ——
/// 否则"继续/重试"会在历史里攒下一堆重复提问 + 一堆报错文本。
#[test]
fn retry_reuses_the_same_user_message_and_drops_the_error_turn() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let config = Config {
            base_url: "不是地址".into(),
            max_retries: 0,
            ..Config::default()
        };
        let mut s = Session::staging(
            &config,
            LlmClient::new(&config).expect("client"),
            registry(),
        );
        let options = || RequestOptions::default().with_stream(Some(false));
        s.aturn("看一下这个 bug", None, None, options())
            .await
            .expect_err("请求必定失败");
        let after_turn: Vec<String> = s
            .messages
            .iter()
            .map(|m| m.content_text().chars().take(8).collect())
            .collect();

        // 连续重试两次（都失败）：提问只该有一条、报错只该有一条（旧的先被清掉）
        for _ in 0..2 {
            s.retry(None, None, options())
                .await
                .expect_err("重试也会失败（地址是坏的）");
            let roles: Vec<&str> = s.messages.iter().map(|m| m.role.as_str()).collect();
            assert_eq!(roles, vec!["system", "user", "assistant"], "{roles:?}");
            assert!(
                s.messages[1].content_text().contains("看一下这个 bug"),
                "重试后留下的还是原来那句提问"
            );
        }
        // 历史长度没有因为重试而增长（除了那条错误收尾始终只有一条）
        assert_eq!(
            after_turn.len(),
            s.messages.len(),
            "重试不该往历史里添消息：{after_turn:?}"
        );
        // 轮数也不该被重试抬高（它不是新的一问）
        assert_eq!(s.turn_count, 1);
        // 出错的那条还在末尾（界面会把它画成 ✗），且它就是最近一次的错误
        assert!(is_error_turn(s.messages.last().expect("有消息")));
    });
}

/// 历史里没有用户输入（比如 `/reset` 之后）→ 重试什么都不做，
/// 不能发一轮只有 system 的空请求。
#[test]
fn retry_without_history_is_a_no_op() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let config = Config::default();
        let mut s = Session::staging(&config, llm(), registry());
        let before = s.messages.len();
        let answer = s
            .retry(None, None, RequestOptions::default())
            .await
            .expect("空历史重试不算错");
        assert!(answer.is_empty());
        assert_eq!(s.messages.len(), before, "什么消息都不该多出来");
    });
}

/// `has_pending_turn`：载入的会话末尾悬着一轮没跑完（`-r` 之后空输入回车就是「继续」）。
///
/// 只看最后一条：`user`（问了没答）算；`assistant` 收尾（含取消的终止消息）不算；
/// `tool` 收尾**不算**（可能是“一批工具只跑了一半”，续跑会被 API 判配对错）。
#[test]
fn has_pending_turn_tracks_a_dangling_question() {
    let config = Config::default();
    let mut s = Session::staging(&config, llm(), registry());
    assert!(!s.has_pending_turn(), "新会话（只有 system）没有可接的");
    s.push_user("在看吗？");
    assert!(s.has_pending_turn(), "问了没人答 → 可以接");
    s.push_message(Message::assistant("在"));
    assert!(!s.has_pending_turn(), "答过了就不该再“继续”");
    // 工具结果收尾不当作可继续（可能是半批，续跑会 400）
    s.push_message(Message::tool_result("call_1", "bash", "out"));
    assert!(!s.has_pending_turn(), "tool 收尾不算可继续");
    // 取消的终止消息也不等
    s.push_user("再来");
    s.push_message(Message::assistant(crate::cancel::CANCEL_TEXT));
    assert!(!s.has_pending_turn());
}

/// `aturn` 的入口 / 出口各推一条会话生命周期事件：`TurnStart`（带原始输入）+ `TurnDone`
/// （带答复 / 错误 / 耗时）——**请求失败也要发**，否则订阅方永远等不到「回合结束」。
#[test]
fn aturn_brackets_every_turn_with_start_and_done() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        // 同上：解析不了的地址 → 立刻失败，不联网
        let config = Config {
            base_url: "不是地址".into(),
            max_retries: 0,
            ..Config::default()
        };
        let mut s = Session::staging(
            &config,
            LlmClient::new(&config).expect("client"),
            registry(),
        );
        // 会话生命周期事件也在这里收（这轮要断言的就是它们），所以不用 `collect_turn_events`
        let events: std::sync::Arc<std::sync::Mutex<Vec<Event>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let _sub = s.on("*", {
            let events = std::sync::Arc::clone(&events);
            move |e: &Event| {
                events.lock().unwrap().push(e.clone());
                Ok(())
            }
        });
        let _ = s
            .aturn(
                "看一下这个 bug",
                None,
                None,
                RequestOptions::default().with_stream(Some(false)),
            )
            .await
            .expect_err("请求必定失败");

        let events = events.lock().unwrap();
        match events.first() {
            Some(Event::Session(SessionEvent::TurnStart { input })) => {
                assert_eq!(input, "看一下这个 bug")
            }
            other => panic!("第一条该是 TurnStart：{other:?}"),
        }
        match events.last() {
            Some(Event::Session(SessionEvent::TurnDone { answer, error, .. })) => {
                assert_eq!(answer, "");
                assert!(error.is_some(), "失败也要带上原因");
            }
            other => panic!("最后一条该是 TurnDone：{other:?}"),
        }
    });
}

/// `message` 事件 = 刚写进历史的那条消息：一轮请求失败也照样各推一次（user → 失败回执），
/// 与 `messages` 逐条对得上（`system` 不在本回合的写入里）。
#[test]
fn message_events_mirror_the_written_history() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let config = Config {
            base_url: "不是地址".into(),
            max_retries: 0,
            ..Config::default()
        };
        let mut s = Session::staging(
            &config,
            LlmClient::new(&config).expect("client"),
            registry(),
        );
        let seen: std::sync::Arc<std::sync::Mutex<Vec<Message>>> = Default::default();
        let _sub = s.on("*", {
            let seen = std::sync::Arc::clone(&seen);
            move |e: &Event| {
                if let Event::Turn(TurnEvent::Message { message }) = e {
                    seen.lock().unwrap().push(message.clone());
                }
                Ok(())
            }
        });
        let _ = s
            .aturn(
                "看一下这个 bug",
                None,
                None,
                RequestOptions::default().with_stream(Some(false)),
            )
            .await
            .expect_err("请求必定失败");

        let pairs = |ms: &[Message]| -> Vec<(String, String)> {
            ms.iter()
                .map(|m| (m.role.clone(), m.content_text()))
                .collect()
        };
        let seen = seen.lock().unwrap();
        assert_eq!(
            pairs(&seen),
            pairs(&s.messages[1..]),
            "事件要与历史逐条对应"
        );
        assert_eq!(seen.len(), 2, "user + 失败回执：{seen:?}");
        assert_eq!(seen[0].role, "user");
        assert!(seen[1].content_text().starts_with(ERROR_TURN_PREFIX));
    });
}

/// 会话销毁时推一条 `Close`（与 `Start` 对应）。
#[test]
fn dropping_a_session_broadcasts_close() {
    let s = session();
    let id = config::name_of(&s.path);
    let got: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let _sub = s.on("close", {
        let got = std::sync::Arc::clone(&got);
        move |e: &Event| {
            if let Event::Session(SessionEvent::Close { id }) = e {
                got.lock().unwrap().push(id.clone());
            }
            Ok(())
        }
    });
    // 得在订阅凭据还活着的时候显式 drop（它比会话后声明，不显式 drop 就先退订了）
    drop(s);
    assert_eq!(got.lock().unwrap().as_slice(), [id.as_str()]);
}

/// 用量是「最近一次上报值 + calls 累计」（不求和）。
#[test]
fn usage_tracker_overwrites_tokens_but_counts_calls() {
    let mut t = UsageTracker::default();
    t.record(&usage(10));
    t.record(&usage(30));
    assert_eq!(t.prompt_tokens, Some(30));
    assert_eq!(t.calls, 2);
    let json = serde_json::to_string(&t).unwrap();
    assert!(json.contains(r#""calls":2"#), "{json}");
    assert!(json.contains(r#""prompt_tokens":30"#), "{json}");
}

/// **向后兼容**：旧版写下的会话（含未知字段 / 旧 system / null token）必须能读。
#[test]
fn load_drops_stale_system_and_fills_reasoning() {
    let config = Config::default();
    let dir = tmp("hand-written");
    let meta = json!({
        "usage": {"prompt_tokens": 123, "completion_tokens": null, "total_tokens": null,
                  "prompt_cache_hit_tokens": null, "prompt_cache_miss_tokens": null,
                  "reasoning_tokens": null, "calls": 3},
        "windows": [],
        "cwd": "/tmp",
        "title": "旧会话"
    });
    let messages: Vec<Value> = serde_json::from_str(
        r#"[
        {"role":"system","content":"SENTINEL-OLD-SYSTEM","compaction":{"kind":"session","path":"/x"}},
        {"role":"user","content":"你好","synthetic":false},
        {"role":"assistant","content":"在的","tool_calls":[{"id":"call_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}}]},
        {"role":"tool","content":"header! { \"status\": \"failed\" }\n\n/tmp","tool_call_id":"call_1"}
        ]"#,
    )
    .unwrap();
    write_session(&dir, meta, &messages);

    let s = Session::load(&dir, &config, llm(), registry()).expect("load");
    assert_eq!(s.title.as_deref(), Some("旧会话"));
    assert_eq!(s.usage.calls, 3);
    assert_eq!(s.usage.prompt_tokens, Some(123));
    assert_eq!(s.turn_count, 1);
    assert_eq!(s.messages.len(), 4); // 重建的 system + user + assistant + tool
    assert!(
        !matches!(&s.messages[0].content, Some(Content::Text(t)) if t.contains("SENTINEL-OLD-SYSTEM")),
        "旧 system 应被丢弃，换成当前提示词"
    );
    // 带 tool_calls 但缺 reasoning_content → 补空串（否则 thinking 模式回放报 400）
    assert_eq!(s.messages[2].reasoning_content.as_deref(), Some(""));
    let _ = std::fs::remove_dir_all(&dir);
}

/// 断流留下的「半条回复」（只有 `reasoning_content`、没正文也没 `tool_calls`）：回放时服务端
/// 会判 400，**整个会话从此每一轮都失败** —— 载入时就地换成占位，而不是把后面一起丢掉。
///
/// （2026-11-23 的回归：以前是「从第一条坏消息起截断到尾巴」，于是一次断流就把之后真实聊过的
/// 几十条一起抹掉。数据是 append-only 的，坏消息**会**出现在历史中间，不能连坐。）
#[test]
fn load_patches_a_damaged_message_instead_of_truncating() {
    let config = Config::default();
    let dir = tmp("empty-assistant");
    let meta = json!({"usage": {"calls": 1}, "windows": [], "cwd": "/tmp"});
    let messages: Vec<Value> = serde_json::from_str(
        r#"[
        {"role":"user","content":"你好"},
        {"role":"assistant","reasoning_content":"The"},
        {"role":"user","content":"继续"},
        {"role":"assistant","content":"好"}
        ]"#,
    )
    .unwrap();
    write_session(&dir, meta, &messages);

    let s = Session::load(&dir, &config, llm(), registry()).expect("load");
    assert!(
        !s.messages.iter().any(|m| m.is_empty_assistant()),
        "空 assistant 不该留在历史里：{:?}",
        s.messages
    );
    // 坏消息**就地换成占位**，后面的对话全部保留
    assert_eq!(s.messages.len(), 5, "system + 4 条：{:?}", s.messages);
    assert_eq!(s.messages[2].content_text(), INTERRUPTED_REPLY);
    assert!(s.messages[2].synthetic, "占位不是模型说的话 → 不计轮次");
    assert_eq!(s.messages[3].content_text(), "继续");
    assert_eq!(s.messages[4].content_text(), "好");
    assert_eq!(s.turn_count, 2, "「你好」「继续」两问都还在");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **只在尾巴上**剪「请求失败」记账；中间的保留（标注成 synthetic），后面的对话一条不丢。
///
/// 尾巴那几条（`继续` → `[请求失败]` → …）是那件事的残渣，剪掉；但历史中间那条
/// `[请求失败]` 之后**用户真的又聊过**，不能连坐（2026-11-23 那个 bug 就是连坐了 68 条）。
/// 相邻的 user 也**不合并**（那会拼出一条用户没写过的消息）。
#[test]
fn load_trims_only_the_tail_and_keeps_mid_history_failures() {
    let config = Config::default();
    let dir = tmp("error-tail");
    let meta = json!({"usage": {"calls": 3}, "windows": [], "cwd": "/tmp"});
    let messages: Vec<Value> = serde_json::from_str(
        r#"[
        {"role":"user","content":"前一轮的提问"},
        {"role":"assistant","content":"前一轮的答复"},
        {"role":"user","content":"回到本项目，channel 能写进配置吗？"},
        {"role":"user","content":"你好"},
        {"role":"assistant","content":"[请求失败] HTTP 400: boom"},
        {"role":"user","content":"继续"},
        {"role":"assistant","content":"[请求失败] HTTP 400: boom"}
        ]"#,
    )
    .unwrap();
    write_session(&dir, meta, &messages);

    let s = Session::load(&dir, &config, llm(), registry()).expect("load");
    // 尾巴上那条 `[请求失败]` 剪掉（这一轮确实没跑完）
    assert!(
        !s.messages.last().is_some_and(is_error_turn),
        "尾巴上的失败记账要剪掉：{:?}",
        s.messages
    );
    let roles: Vec<&str> = s.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(
        roles,
        vec![
            "system",
            "user",
            "assistant",
            "user",
            "user",
            "assistant",
            "user"
        ],
        "中间的记账与之后的对话都留着：{roles:?}"
    );
    // 中间那条：内容是「为什么失败」，但它是本地记账 → synthetic（不计轮次）
    assert!(is_error_turn(&s.messages[5]));
    assert!(s.messages[5].synthetic);
    // 用户真问过的句子一句不少、不合并
    assert_eq!(
        s.messages[3].content_text(),
        "回到本项目，channel 能写进配置吗？"
    );
    assert_eq!(s.messages[4].content_text(), "你好");
    assert_eq!(s.messages[6].content_text(), "继续");
    assert_eq!(
        s.turn_count, 4,
        "四问都还在（前一轮 / 回到本项目 / 你好 / 继续）"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 发请求前的自洽检查：运行中（或手改过以后）历史里就是有这种消息，每轮开头修一次。
///
/// 现在是**就地换成占位**（不再 `retain` 掉）：删掉会让 `ids` 与 `messages` 错位，
/// 也会让后面那条消息接到前面那条 user 上（拼出一条用户没写过的消息）。
#[test]
fn sanitize_history_patches_empty_assistant_before_a_request() {
    let config = Config::default();
    let mut s = Session::staging(&config, llm(), registry());
    s.push_user("你好");
    s.push_message(crate::llm::Message {
        role: "assistant".into(),
        reasoning_content: Some("The".into()),
        ..Default::default()
    });
    assert_eq!(s.sanitize_history(), 1);
    assert!(s.messages.iter().all(|m| !m.is_empty_assistant()));
    assert_eq!(
        s.messages.last().map(|m| m.content_text()),
        Some(INTERRUPTED_REPLY.into())
    );
    assert_eq!(s.ids.len(), s.messages.len(), "ids 与 messages 不能错位");
    // 幂等：干净的历再清就是 0
    assert_eq!(s.sanitize_history(), 0);
    // 有正文或有 tool_calls 的 assistant 一律不动
    s.push_message(crate::llm::Message::assistant("好"));
    assert_eq!(s.sanitize_history(), 0);
    assert_eq!(
        s.messages.last().map(|m| m.content_text()),
        Some("好".into())
    );
}

/// 尾巴上的「请求失败」被摘掉时，真相层要记一条 `drop` —— 否则下次载入又把它投影回来，
/// 而载入侧当年正是见到它就截断到尾巴（一次断流吞掉之后几十条对话）。
#[test]
fn dropping_an_error_turn_records_a_drop_entry() {
    let config = Config::default();
    let dir = tmp("drop-entry");
    let mut s = Session::at(dir.clone(), &config, llm(), registry());
    s.push_user("你好");
    s.push_error_turn(&crate::llm::LlmError::Api {
        status: 400,
        body: "boom".into(),
        retry_after: None,
    });
    assert!(s.messages.last().is_some_and(is_error_turn));
    assert_eq!(s.sanitize_history(), 1, "尾巴上的记账摘掉了");
    s.save().expect("save");

    // 重新载入：那条记账不该再出现在历史里（`drop` 记录生效）
    let back = Session::load(&dir, &config, llm(), registry()).expect("load");
    assert!(
        !back.messages.iter().any(is_error_turn),
        "drop 记录没生效：{:?}",
        back.messages
    );
    assert_eq!(
        back.messages.last().map(|m| m.content_text()),
        Some("你好".into())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 暂时会话：**消息只进内存**（`autosave = false`）：`save()` 提升时才一次写清。
#[test]
fn a_staging_session_keeps_messages_in_memory_until_saved() {
    let mut s = session();
    assert!(!s.is_durable());
    s.push_user("你好");
    assert!(!s.path.exists(), "暂存会话不该建目录：{}", s.path.display());
    s.save().expect("提升时一次写清");
    assert!(s.path.join(crate::entry::FILE).exists());
    let _ = std::fs::remove_dir_all(&s.path);
}

/// 一行坏就整份会话打不开（`-r` 报错）比丢那一行差得多：残行 / 非法 UTF-8 都要忍。
#[test]
fn load_skips_unreadable_lines_instead_of_failing() {
    let config = Config::default();
    let dir = tmp("half-written");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("meta.json"), json!({"windows": []}).to_string()).unwrap();
    // 1) 正常行  2) 写了一半的残行  3) 被砍在多字节字符中间的 UTF-8  4) 正常行
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(b"{\"role\":\"user\",\"content\":\"hi\"}\n");
    body.extend_from_slice(b"{\"role\":\"assistant\",\"content\":\"\xe5\xa5\n");
    body.extend_from_slice(b"{\"role\":\"user\",\"content\":\"\xe4\xbd");
    body.push(b'\n');
    body.extend_from_slice(b"{\"role\":\"assistant\",\"content\":\"ok\"}\n");
    std::fs::write(dir.join("messages.jsonl"), body).unwrap();

    let s = Session::load(&dir, &config, llm(), registry()).expect("残行不该让整份会话读不出来");
    let kept: Vec<String> = s
        .messages
        .iter()
        .filter(|m| m.role == "user" || m.role == "assistant")
        .map(|m| m.content_text())
        .collect();
    assert_eq!(kept, ["hi", "ok"], "好的行要留下：{kept:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// resume 的阶梯：**同 cwd → 同 workspace（项目根，含子目录）→ 没找到（新建）**。
#[test]
fn resume_ladder_cwd_then_workspace_then_none() {
    let config = Config::default();
    let dir = std::env::temp_dir().join(format!("pie-sessdir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, cwd: &str| {
        let session = dir.join(name);
        let meta = json!({"usage": {"calls": 1}, "windows": [], "cwd": cwd, "title": name});
        write_session(&session, meta, &[json!({"role": "user", "content": "hi"})]);
        session
    };
    let a = write("a", "/w/proj/src"); // 同 cwd（旧）
    std::thread::sleep(std::time::Duration::from_millis(20));
    write("b", "/elsewhere"); // 别的目录
    std::thread::sleep(std::time::Duration::from_millis(20));
    write("c", "/w/proj/docs"); // 同项目、别的子目录
    std::thread::sleep(std::time::Duration::from_millis(20));
    let d = write("d", "/w/proj"); // 项目根本身（最新）
    std::thread::sleep(std::time::Duration::from_millis(20));
    write("f", "/w/proj3"); // ⚠ 名字像，但**不是** `/w/proj` 的子目录
    std::thread::sleep(std::time::Duration::from_millis(20));
    // 更新的**子会话**（有 `parent`）不参与 `-r`：否则工具每跑一次就把用户上次的对话挤掉
    write_session(
        &dir.join("child"),
        json!({"usage": {"calls": 1}, "windows": [], "cwd": "/w/proj/src", "parent": "a"}),
        &[json!({"role": "user", "content": "子任务"})],
    );

    // 一级：cwd 完全相等（哪怕它更旧、哪怕同项目里有更新的）
    let picked = crate::cli::latest_session(&dir, Some("/w/proj/src"), Some("/w/proj")).unwrap();
    assert_eq!(picked, a, "同 cwd 优先，子会话也不算");
    let s = Session::load(&picked, &config, llm(), registry()).unwrap();
    assert_eq!(s.title.as_deref(), Some("a"));

    // 二级：cwd 没有 → 同一个 workspace 里最新的（跨子目录，`/w/proj3` 与 `elsewhere` 不算）
    assert_eq!(
        crate::cli::latest_session(&dir, Some("/w/proj/src/deep"), Some("/w/proj")).unwrap(),
        d,
        "项目里别的子目录聊过 → 接项目里最新那条"
    );
    // 边界按**路径分量**算：`/w/proj3` 不是 `/w/proj` 的子目录（换个只有它的数据根来看）
    let other = std::env::temp_dir().join(format!("pie-sessdir2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&other);
    std::fs::create_dir_all(&other).unwrap();
    write_session(
        &other.join("x"),
        json!({"usage": {"calls": 1}, "windows": [], "cwd": "/w/proj3"}),
        &[json!({"role": "user", "content": "hi"})],
    );
    assert!(
        crate::cli::latest_session(&other, Some("/w/proj/src"), Some("/w/proj")).is_none(),
        "`/w/proj3` 不该被当 `/w/proj` 的子目录"
    );
    let _ = std::fs::remove_dir_all(&other);
    // 三级：都不匹配 → None（调用方新建），不再拿「全局最新」凑数
    assert!(
        crate::cli::latest_session(&dir, Some("/nope"), Some("/nope")).is_none(),
        "项目外 + 目录外的旧会话不是「上次」"
    );
    // 没有 workspace（cwd 解析不出来那种）→ 只剩一级
    assert!(crate::cli::latest_session(&dir, None, None).is_none());

    // 同 cwd 有多个 → 取 mtime 最新的那个
    std::thread::sleep(std::time::Duration::from_millis(20));
    let newer = write("g", "/w/proj/src");
    assert_eq!(
        crate::cli::latest_session(&dir, Some("/w/proj/src"), Some("/w/proj")).unwrap(),
        newer,
        "同 cwd 取最新"
    );

    // 空目录 → 没有历史会话
    let empty = std::env::temp_dir().join(format!("pie-sessempty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&empty);
    std::fs::create_dir_all(&empty).unwrap();
    assert!(
        crate::cli::latest_session(&empty, Some("/w/proj"), Some("/w/proj")).is_none(),
        "空目录 → 没有历史会话（调用方报错）"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&empty);
}
