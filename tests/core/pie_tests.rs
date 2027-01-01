//! Pie 集成测试，覆盖模型、工具、日志回放与多轮交互。
use super::*;
use crate::{
    Host,
    config::FollowUpMode,
    context::{Context, ERROR_TURN_PREFIX},
    llm::{Content, ContentPart, ToolCall},
    session::visible_message,
    tools::Output,
    turn::InputFile,
};
use serde_json::Value;
use std::path::PathBuf;

fn test_turn(pie: &Pie, max_steps: Option<usize>, parallel: bool) -> Turn {
    let registry = pie.registry.clone();
    Turn {
        bus: pie.bus.clone(),
        cancel: pie.cancel.clone(),
        follow_up: pie.follow_up.clone(),
        max_steps,
        parallel,
        options: Default::default(),
        llm: pie.llm.clone(),
        ctx: Ctx {
            tools: Some(registry.clone()),
            ..pie.ctx()
        },
        registry,
        inbox: pie.inbox.clone(),
        id: pie.bus.id("t"),
        steps: 0,
        cycles: 0,
        step_started: None,
        status: TurnStatus::Completed,
        usage: Default::default(),
        tokens: None,
        pending: None,
        retry: false,
    }
}

impl Pie {
    async fn tool_call(&self, calls: &[ToolCall], parallel: bool) -> Vec<Message> {
        let mut assistant = Message::assistant("");
        assistant.tool_calls = Some(calls.to_vec());
        let mut context = Arc::new(Context::new(assistant));
        test_turn(self, None, parallel)
            .tools(calls, "model", context.clone(), &mut |msg| {
                Arc::make_mut(&mut context).append(msg);
                Ok(context.clone())
            })
            .await
            .unwrap();
        context.messages()[1..].to_vec()
    }

    fn drain_inbox(&mut self) {
        for message in self.inbox.receive(&self.session.path) {
            self.append(message);
        }
    }

    fn push_messages(&mut self, mut messages: Vec<Message>) {
        self.prepare_input(&mut messages).unwrap();
        for m in messages {
            self.append(m);
        }
    }

    fn push_error_turn(&mut self, err: &LlmError) {
        self.append(Message::failure(err));
    }
}

use crate::context::{Compaction, CompactionKind, INTERRUPTED_REPLY, is_error_turn};
use crate::llm::Purpose;
use crate::llm::{FunctionCall, Usage};
use crate::sync::LockExt;
use crate::tools::Attachment;
use std::fs;
use std::sync::{Arc, Mutex};

/// 测试用数据目录：跟随进程级 `PIE_HOME`（`pie_dir_tmp` + `env_lock` 那套）。
fn agent_at(
    path: PathBuf,
    config: &Config,
    store: &crate::Storage,
    llm: LlmClient,
    tools: Registry,
) -> Pie {
    Pie::build(config, store, Some(&path), llm, tools)
}

const SUMMARY: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"已确认两项约束，下一步验证。\"}}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10,\"total_tokens\":110}}";

const MEASURED: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"choices\":[{\"message\":{\"content\":null},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":321,\"completion_tokens\":1,\"total_tokens\":322}}";

async fn clear(s: &mut Pie) -> std::io::Result<usize> {
    let config = Config {
        base_url: crate::llm::tests::fake_sse_endpoint(MEASURED),
        max_retries: 0,
        ..s.config.clone()
    };
    s.llm = LlmClient::new(&config).unwrap();
    s.clear().await
}

async fn summarize(s: &mut Pie) -> usize {
    let config = Config {
        base_url: crate::llm::tests::recording_endpoint(vec![SUMMARY, MEASURED]).0,
        max_retries: 0,
        ..s.config.clone()
    };
    s.llm = LlmClient::new(&config).unwrap();
    s.compact().await.unwrap()
}

fn storage() -> crate::Storage {
    crate::Storage::default()
}

/// 落一张图片副本 → 路径（`StoreType::Blob` 的薄包装，只为测试读起来短）。
fn blob(data: &[u8], ext: &str) -> PathBuf {
    storage()
        .store(None, crate::StoreType::Blob { data, ext })
        .unwrap()
}

/// 落一段压缩原文 → 路径（`StoreType::Raw` 的薄包装，仅供测试）：进固定的测试会话目录。
fn raw(body: &str, prefix: &str) -> PathBuf {
    storage()
        .store(
            Some(&storage().session_dir("test-session")),
            crate::StoreType::Raw { prefix, body },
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

fn write_session(dir: &Path, meta: Value, messages: &[Value]) {
    use crate::entry::{FILE, Header, Parent, commit};
    std::fs::create_dir_all(dir).unwrap();
    let mut header = Header::new(
        dir.file_name().unwrap().to_string_lossy(),
        meta["cwd"].as_str().unwrap_or("/tmp"),
    );
    header.parent = meta["parent"]
        .as_str()
        .map(|s| Parent { session: s.into() });
    let mut entries = vec![];
    for m in messages {
        crate::entry::push(
            &mut entries,
            0,
            EntryData::from_message(serde_json::from_value(m.clone()).unwrap()),
        )
        .unwrap();
    }
    if let Some(name) = meta["title"].as_str() {
        crate::entry::push(
            &mut entries,
            0,
            EntryData::Title {
                title: name.into(),
                auto: false,
            },
        )
        .unwrap();
    }
    commit(&dir.join(FILE), None, &header, &entries).unwrap();
}

fn user_inputs(pie: &Pie) -> usize {
    pie.session
        .history()
        .iter()
        .filter(|m| m.starts_turn() && m.source.is_none())
        .count()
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
    Registry::builtins(Default::default())
}

/// 跑一批工具的会话（**暂存**会话：不碰真实的 `~/.pie`，用完自毁）。
fn session() -> Pie {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "pie-staging-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let store = crate::Storage::at(root);
    let config = Config::default();
    Pie::build(&config, &store, None, llm(), registry())
}

/// **暂存会话跟普通会话只有两处不同**：目录在 `.staging/` 下、活不过进程（`save()` 才提升）。
/// 其余一律照常 —— 这里钉的就是“能写”：压缩、`/clear`、租约都工作。
#[tokio::test]
async fn staging_session_writes_like_a_normal_one_and_promotes_on_save() {
    let mut s = session();
    assert!(!s.session.is_durable(), "暂存会话还没提升");
    let staging_path = s.session.path.clone();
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

    assert_eq!(s.compact().await.unwrap(), 0);

    // 显式保存把暂存目录搬到 sessions 下，id 保持不变。
    let id = config::name_of(&staging_path);
    s.save().expect("暂存会话能提升");
    assert!(s.session.is_durable(), "提升之后就是普通会话");
    assert_eq!(config::name_of(&s.session.path), id, "id 不跟着变");
    assert!(!staging_path.exists(), "旧位置该没了");
    assert!(
        s.session.path.join(crate::entry::FILE).exists(),
        "真相文件落在新位置"
    );
    assert!(
        s.session
            .path
            .components()
            .all(|c| c.as_os_str() != STAGING_DIR),
        "不在 `.staging/` 下了：{}",
        s.session.path.display()
    );

    // 提升后再存一次也不炸（目标已存在就是它自己）
    s.save().expect("幂等");
    let _ = std::fs::remove_dir_all(&s.session.path);
}

// ---------------------------------------------------------------- 收件箱

/// 收件箱的消息在 apply point 变成历史里的 user 消息，并带上**来源**。
#[test]
fn inbox_messages_land_as_user_messages_with_source() {
    let mut s = session();
    let before = s.session.context().messages().len();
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
    assert_eq!(s.session.context().messages().len(), before + 1);
    let last = s.session.context().messages().last().expect("有一条");
    assert_eq!(last.role, "user");
    assert_eq!(last.content_text(), "把那三个测试也补上");
    assert!(
        matches!(&last.source, Some(crate::inbox::Source { name, .. }) if name.as_deref() == Some("agent-1")),
        "来源落进消息：{:?}",
        last.source
    );
    // agent 之间的话**不算用户轮次**（否则 turns 会被刷成天文数字）
    assert_eq!(user_inputs(&s), 0, "agent 消息不计轮次");
    assert!(s.session.title.is_none(), "标题也不该从 agent 的话里取");
}

/// 运行记录和 .running 独占锁随会话登记，释放会话后其他执行者可以接手。
#[test]
fn session_holds_running_lock_until_drop() {
    let _g = crate::config::ENV_LOCK.lock_ok();
    let dir = tmp("runtime");
    std::fs::create_dir_all(&dir).unwrap();
    let open = || {
        crate::Attach::Dir(&dir.join("s")).open(
            Host::Process,
            &Config::default(),
            &crate::Storage::at(&dir),
            llm(),
            registry(),
        )
    };
    let s = open().expect("该拿到租约");

    let raw = std::fs::read_to_string(s.session.path.join(crate::entry::FILE)).unwrap();
    assert!(
        raw.contains("\"owner\":\"runtime\""),
        "runtime entry 该落盘：{raw}"
    );
    assert!(
        raw.contains(&std::process::id().to_string()),
        "pid 该落盘：{raw}"
    );

    let probe = std::fs::OpenOptions::new()
        .read(true)
        .open(s.session.path.join(".running"))
        .unwrap();
    assert!(
        probe.try_lock_shared().is_err(),
        "有进程持锁时，判活该说“还活着”"
    );

    // 顺手写的**当前快照**（`.runtime`）：扫子会话的人读它，不必把日志读一遍
    let snap = std::fs::read_to_string(s.session.path.join(crate::tree::RUNTIME_MARKER))
        .expect("打开时该写 `.runtime` 快照");
    assert!(
        snap.contains(&std::process::id().to_string()),
        "快照里该有 pid：{snap}"
    );
    let rt = crate::tree::runtime(&s.session.path).expect("快照该读得出来");
    assert_eq!(rt.pid, std::process::id());
    drop(s);
    assert!(probe.try_lock_shared().is_ok(), "会话释放后锁该释放");
}

/// `task spawn` 通过环境变量把 prompt / tools / mode 传下来，账本要照收
/// （父不写子目录：子进程自己写自己的账本）。
#[test]
fn open_records_task_metadata_from_env() {
    let _g = crate::config::ENV_LOCK.lock_ok();
    let dir = tmp("runtime-env");
    std::fs::create_dir_all(&dir).unwrap();
    let open = || {
        crate::Attach::Dir(&dir.join("s")).open(
            Host::Process,
            &Config::default(),
            &crate::Storage::at(&dir),
            llm(),
            registry(),
        )
    };
    crate::config::set_env("PIE_TASK_PROMPT", "整理今天的论文");
    crate::config::set_env("PIE_TASK_TOOLS", "core,mail");
    crate::config::set_env("PIE_TASK_MODE", "resident");
    let s = open().expect("该拿到租约");
    crate::config::unset_env("PIE_TASK_PROMPT");
    crate::config::unset_env("PIE_TASK_TOOLS");
    crate::config::unset_env("PIE_TASK_MODE");

    let raw = std::fs::read_to_string(s.session.path.join(crate::entry::FILE)).unwrap();
    assert!(raw.contains("\"prompt\":\"整理今天的论文\""), "{raw}");
    assert!(raw.contains("\"tools\":\"core,mail\""), "{raw}");
    assert!(raw.contains("\"mode\":\"resident\""), "{raw}");
}

/// 重复打开运行中的会话不能写入第二条运行记录。
#[test]
fn second_open_does_not_add_a_conflicting_pid() {
    let _g = crate::config::ENV_LOCK.lock_ok();
    let dir = tmp("runtime-dup");
    std::fs::create_dir_all(&dir).unwrap();
    let open = || {
        crate::Attach::Dir(&dir.join("s")).open(
            Host::Process,
            &Config::default(),
            &crate::Storage::at(&dir),
            llm(),
            registry(),
        )
    };
    let s = open().expect("第一个该拿到");
    let before = std::fs::read_to_string(s.session.path.join(crate::entry::FILE))
        .unwrap()
        .matches("owner\":\"runtime")
        .count();
    assert!(open().is_err(), "锁被占 → 拿不到");
    let after = std::fs::read_to_string(s.session.path.join(crate::entry::FILE))
        .unwrap()
        .matches("owner\":\"runtime")
        .count();
    assert_eq!(before, 1);
    assert_eq!(after, before, "拿不到锁就不该再写一条 runtime");
}

/// **跨进程递话**：`inbox.jsonl` 里的完整行在回合边界变成带 `source` 的 user 消息；
/// pos 推进后不重复；**半行（没有 `\n` 结尾）留着下次**。
#[test]
fn inbox_file_is_drained_at_the_boundary_and_pos_advances() {
    let _g = crate::config::ENV_LOCK.lock_ok();
    let dir = tmp("inbox-file");
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = agent_at(
        dir.join("s"),
        &Config::default(),
        &storage(),
        llm(),
        registry(),
    );
    std::fs::create_dir_all(&s.session.path).unwrap();
    let inbox = s.session.path.join("inbox.jsonl");

    // 一行完整 + 一行“写了一半”（没换行）—— 半行不该被消费
    std::fs::write(
        &inbox,
        "{\"from\":\"agent-a\",\"text\":\"第一句\"}\n{\"from\":\"agent-b\",\"text\":\"第二句\"}",
    )
    .unwrap();
    let before = s.session.context().messages().len();
    s.drain_inbox();
    assert_eq!(
        s.session.context().messages().len(),
        before + 1,
        "只该消费完整的那一行"
    );
    let last = s.session.context().messages().last().unwrap();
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
    assert_eq!(
        s.session
            .context()
            .messages()
            .last()
            .unwrap()
            .content_text(),
        "第二句"
    );

    // pos 已推进 → 再 drain 不重复
    let before = s.session.context().messages().len();
    s.drain_inbox();
    assert_eq!(
        s.session.context().messages().len(),
        before,
        "pos 已推进，不该重复消费"
    );
}

/// **常驻模式**的入口：`inbox_poll` 只**返回**投递的文本（不推进历史 —— 它的调用方
/// 把这段当成新一轮的**输入**交给 `turn`）；空邮箱超时返回 `None`。
#[tokio::test]
async fn inbox_poll_returns_text_without_touching_history() {
    let dir = tmp("next-inbox");
    std::fs::create_dir_all(&dir).unwrap();
    let s = agent_at(
        dir.join("s"),
        &Config::default(),
        &storage(),
        llm(),
        registry(),
    );
    std::fs::create_dir_all(&s.session.path).unwrap();

    // 空邮箱：超时（这里给 1ms）→ None，不能卡住
    let none = s
        .inbox
        .poll(
            &s.session.path,
            &s.cancel,
            std::time::Duration::from_millis(1),
        )
        .await;
    assert!(none.is_none(), "空邮箱不该返回消息：{none:?}");

    // 投两行 → 一次拿回两句（用空行连），且**不**进 messages
    std::fs::write(
        s.session.path.join("inbox.jsonl"),
        "{\"from\":\"agent-a\",\"text\":\"第一句\"}\n{\"from\":\"agent-b\",\"text\":\"第二句\"}\n",
    )
    .unwrap();
    let before = s.session.context().messages().len();
    let got = s
        .inbox
        .poll(
            &s.session.path,
            &s.cancel,
            std::time::Duration::from_secs(2),
        )
        .await;
    assert_eq!(got.as_deref(), Some("第一句\n\n第二句"));
    assert_eq!(
        s.session.context().messages().len(),
        before,
        "常驻模式的输入由调用方交给 turn，不直接入历史"
    );

    // pos 推进了 → 再等也不会重复拿到
    let again = s
        .inbox
        .poll(
            &s.session.path,
            &s.cancel,
            std::time::Duration::from_millis(1),
        )
        .await;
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
    let target = crate::Storage::at(dir.clone()).session_dir("target");
    let open = || {
        crate::Attach::Dir(&target)
            .open(
                Host::Inline,
                &Config::default(),
                &crate::Storage::at(&dir),
                llm(),
                registry(),
            )
            .unwrap()
    };
    let mut s = open();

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
    let last = s.session.context().messages().last().unwrap();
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

    let mut again = open();
    let before = again.session.context().messages().len();
    again.drain_inbox();
    assert_eq!(again.session.context().messages().len(), before + 1);
    let last = again.session.context().messages().last().unwrap();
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
    let mut s = agent_at(
        dir.join("s"),
        &Config::default(),
        &storage(),
        llm(),
        registry(),
    );
    std::fs::create_dir_all(&s.session.path).unwrap();
    std::fs::write(
        s.session.path.join("inbox.jsonl"),
        "not json\n{\"from\":\"a\"}\n{\"from\":\"b\",\"text\":\"好\"}\n",
    )
    .unwrap();
    let before = s.session.context().messages().len();
    s.drain_inbox();
    assert_eq!(
        s.session.context().messages().len(),
        before + 1,
        "只有最后一行是有效投递"
    );
    assert_eq!(
        s.session
            .context()
            .messages()
            .last()
            .unwrap()
            .content_text(),
        "好"
    );
}

/// 投递方只需要一份句柄（`Arc` 克隆），不需要 `&mut Pie`。
#[test]
fn inbox_handle_lets_outsiders_push_without_the_session() {
    let mut s = session();
    let inbox = s.inbox.clone();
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
        s.session
            .context()
            .messages()
            .last()
            .map(|m| m.content_text()),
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

/// `chat(messages)` 开头的多条 `system` 合并为整份提示词，跳过配置和运行时分节。
#[test]
fn leading_system_messages_replace_the_prompt_verbatim() {
    let mut s = session();
    assert!(
        s.session.context().messages()[0]
            .content_text()
            .contains("你是 pie"),
        "默认用内置基础提示"
    );

    s.push_messages(vec![
        Message::system("你是严格的代码评审"),
        Message::system("只输出 JSON"),
        Message::user("看这段"),
    ]);

    // **照抄**：给什么就是什么，一个字都不加（记忆 / AGENTS.md / 运行时状态都不拼）
    assert_eq!(
        s.session.context().messages()[0].content_text(),
        "你是严格的代码评审\n\n只输出 JSON"
    );
    assert_eq!(
        s.session.context().messages().len(),
        2,
        "system 不额外入历史：system + user"
    );
    assert_eq!(s.session.context().messages()[1].role, "user");
    assert_eq!(
        s.session.title.as_deref(),
        Some("看这段"),
        "标题照旧从 user 取"
    );

    // 之后每轮开头也不会往它尾巴上补「运行时状态」（否则第一轮干净、第二轮又冒出来）
    s.sync(SystemSync::Runtime);
    assert_eq!(
        s.session.context().messages()[0].content_text(),
        "你是严格的代码评审\n\n只输出 JSON"
    );
}

#[test]
fn identical_system_text_only_records_the_switch_to_verbatim_once() {
    let mut s = session();
    let original = s.session.context().clone();
    let system = original.system().unwrap();
    let text = system.content_text();
    let before = s.session.checkpoint();
    s.push_messages(vec![Message::system(text.clone())]);
    assert_ne!(s.session.checkpoint(), before);
    let after = s.session.checkpoint();
    s.push_messages(vec![Message::system(text)]);
    s.sync(SystemSync::Runtime);
    assert_eq!(s.session.checkpoint(), after);
    let updated = s.session.context().system().unwrap();
    assert_eq!(updated.id, system.id);
    assert!(updated.sections.is_none());
    assert!(system.sections.is_some());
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
        s.session.context().messages()[0]
            .content_text()
            .contains("你是 pie"),
        "基础层没动"
    );
    assert_eq!(s.session.context().messages().len(), 4, "system + 三条历史");
    assert_eq!(s.session.context().messages()[2].role, "system");
    assert_eq!(s.session.context().messages()[2].content_text(), "补充一句");
}

/// 覆盖要落盘（`session/system`，last-wins）：`-r` 之后还在 —— 否则注入的角色提示
/// 会在恢复会话时静默消失。
#[test]
fn system_override_survives_save_and_load() {
    let dir = std::env::temp_dir().join(format!("pie-sys-override-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = crate::Storage::at(&dir);
    let config = Config::default();
    let path = dir.join("s");
    let mut s = agent_at(path.clone(), &config, &store, llm(), registry());
    let initial_id = s.session.context().system().unwrap().id.clone();
    assert!(initial_id.is_some());
    s.push_messages(vec![
        Message::system("你是严格的代码评审"),
        Message::user("hi"),
    ]);
    s.save().expect("save");

    let loaded = crate::Attach::Resume(&path)
        .open(Host::Detached, &config, &store, llm(), registry())
        .expect("load");
    let system = loaded.session.context().system().unwrap();
    assert_eq!(system.id, initial_id);
    let text = system.content_text();
    assert!(
        text.starts_with("你是严格的代码评审"),
        "载入后还是它：{text}"
    );
    assert!(!text.contains("你是 pie"), "没被配置重建冲掉：{text}");
    assert_eq!(
        loaded.session.context().messages().len(),
        2,
        "历史里不会多出第二条 system"
    );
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
    let store = crate::Storage::at(dir.join("data"));
    let config = Config {
        workspace: Some(dir.join("ws")),
        cwd: Some(dir.join("ws")),
        ..Config::default()
    };
    let mut s = agent_at(dir.join("s"), &config, &store, llm(), registry());
    s.push("hi");
    s.save().expect("save");

    // 会话文件：system 那条 message 带分节；还有一条 `system` 快照条目（同内容）
    let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
    let log = crate::entry::parse(&text).expect("parse");
    let message = log.1[0].data.message().unwrap();
    let names: Vec<&str> = message
        .sections
        .as_ref()
        .expect("system 消息要带分节")
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["preamble", "capabilities", "project_context", "runtime"]
    );
    assert!(
        text.contains("\"sections\":[{\"name\":\"preamble\""),
        "分节就写在 system 那条 message 上（对齐 pi 的 SystemMessage.sections）：{text}"
    );

    // 覆盖（`chat(messages)` 的 system）→ verbatim 快照 + 只有一个 preamble 节
    s.push_messages(vec![Message::system("你是评审"), Message::user("再看一次")]);
    s.save().expect("save");
    let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
    assert!(text.contains("\"verbatim\":true"), "{text}");
    assert_eq!(s.session.context().messages()[0].content_text(), "你是评审");

    // 发出去的请求体里**没有** `sections`（只是本地字段）
    let api = s.session.context().messages()[0].to_api();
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
    let store = crate::Storage::at(dir.join("data"));
    let config = Config {
        workspace: Some(dir.join("ws")),
        // `cwd` 故意**不设**：这个用例测的是"进程 cwd 变了 → runtime 节跟着变"，
        // 设了会话级 cwd 就把这条路径锁死了（`effective_cwd()` 会用配置里的值）
        ..Config::default()
    };
    let mut s = agent_at(dir.join("s"), &config, &store, llm(), registry());
    s.push("hi");

    // 建会话时提示词写在 system **消息**上（对齐 pi 的那条 leading system message），
    // 不额外记 `system` 条目 —— 条目只记"之后的变化"（patch）
    s.save().expect("save");
    let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
    assert!(
        !text.contains("\"type\":\"session/system\""),
        "没变化就不该有 `system` 条目：{text}"
    );

    // cwd 变了（`/cd`）：只该追加 **runtime 一节**
    let moved = dir.join("ws2");
    std::fs::create_dir_all(&moved).unwrap();
    std::env::set_current_dir(&moved).unwrap();
    s.sync(SystemSync::Runtime);
    s.save().expect("save");

    let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
    let last_sys = text
        .lines()
        .rfind(|l| l.contains("\"type\":\"session/system\""))
        .expect("有 system 条目");
    let entry: crate::entry::Entry =
        crate::entry::parse(&format!("{}\n{last_sys}\n", text.lines().next().unwrap()))
            .expect("parse")
            .1
            .first()
            .cloned()
            .unwrap_or_else(|| panic!("最后一条应当是 system：{last_sys}"));
    let EntryData::System {
        sections, verbatim, ..
    } = entry.data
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
        s.session.context().messages()[0]
            .content_text()
            .contains(&moved.display().to_string())
    );

    std::env::set_current_dir(&saved).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 插件动作 `inject` / `send` 走的是**同一个** `drain_ops`（排队档）：
/// 这里只测「插件发来的意图确实落到会话上」。
#[tokio::test]
async fn extension_ops_inject_and_send() {
    let dir = std::env::temp_dir().join(format!("pie-act-msg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = crate::Storage::at(&dir);
    let config = Config::default();
    let mut parent = crate::Attach::Dir(&dir.join("p"))
        .open(Host::Inline, &config, &store, llm(), registry())
        .unwrap();
    let mut child = parent
        .fork(crate::Inherit::None, crate::Name::Id("writer"))
        .unwrap();
    let handle = child.ctx();

    handle
        .submit(
            "context/inject",
            serde_json::json!({
                "source": "checks",
                "text": "cargo test: 3 passed",
                "display": false,
            }),
        )
        .unwrap();
    child.drain().await;
    let last = child.session.history().last().cloned().expect("有消息");
    assert_eq!(last.content_text(), "cargo test: 3 passed");
    assert!(last.synthetic && last.hidden, "注入的：synthetic + hidden");
    assert_eq!(
        last.source.as_ref().map(|s| s.session.as_str()),
        Some("context:checks")
    );

    // 父 → 子 递话：按 `children/<名字>` 解析，落进子的收件箱
    let handle = parent.ctx();
    handle
        .submit(
            "inbox/send",
            serde_json::json!({
                "target": "writer",
                "input": "做完了",
            }),
        )
        .unwrap();
    parent.drain().await;
    assert_eq!(child.inbox.len(), 1, "子应当收到一条");

    // 发给自己 → 拒（死循环的种子）
    let parent_name = crate::config::name_of(&parent.session.path);
    handle
        .submit(
            "inbox/send",
            serde_json::json!({
                "target": parent_name,
                "input": "自己",
            }),
        )
        .unwrap();
    parent.drain().await;
    assert!(parent.inbox.is_empty(), "send 不能发给自己");
    drop(child);
    drop(parent);

    let _ = std::fs::remove_dir_all(&dir);
}

/// [`Pie::inject`]（落盘为 `message/context`）：模型看得到、用户没说过、`-r` 还在；
/// `display=false` 只是界面不画。注入的消息**不计轮数、不当标题**。
#[test]
fn inject_lands_in_context_without_being_a_turn() {
    let dir = std::env::temp_dir().join(format!("pie-custom-msg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = crate::Storage::at(&dir);
    let config = Config::default();
    let mut s = agent_at(dir.join("s"), &config, &store, llm(), registry());
    s.inject("checks", "cargo test: 3 passed", false);
    assert_eq!(user_inputs(&s), 0, "注入的不算用户轮次");
    assert!(s.session.title.is_none(), "也不该当标题");
    let last = s.session.history().last().cloned().expect("有消息");
    assert_eq!(last.role, "user");
    assert!(last.synthetic, "synthetic：不构成轮次边界");
    assert!(last.hidden, "display=false → 界面不画");
    assert_eq!(
        last.source.as_ref().map(|x| x.session.as_str()),
        Some("context:checks"),
        "-r 复盘能看出出处"
    );
    // 发出去的请求里照样带着（`hidden` 只影响渲染）
    assert_eq!(last.to_api()["role"], "user");
    assert!(last.to_api().get("hidden").is_none());

    // `-r` 回来还在（entry 流重放）
    s.save().expect("save");
    let loaded = crate::Attach::Resume(&dir.join("s"))
        .open(Host::Detached, &config, &store, llm(), registry())
        .expect("load");
    assert!(
        loaded.session.title.is_none(),
        "重载后也不能把隐藏注入当作标题"
    );
    assert!(
        loaded
            .session
            .history()
            .iter()
            .any(|m| m.content_text().contains("cargo test: 3 passed")),
        "重放要保住它"
    );
    // **不能重复**：`inject` 若既写 `CustomMessage` 又写 `Message`，
    // 载入时 `project()` 会把两条都投影成消息 → `-r` 后出现两遍。
    let hits = loaded
        .session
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

#[test]
fn visible_tool_calls_use_the_tui_summary_without_changing_arguments() {
    let mut m = Message::assistant("");
    m.tool_calls = Some(vec![shell_call("c1", "echo hello")]);
    let view = visible_message(&m).unwrap();
    assert_eq!(view["tool_calls"][0]["summary"], "echo hello");
    let original = json!(m.tool_calls);
    assert_eq!(view["tool_calls"][0]["function"], original[0]["function"]);
    assert!(original[0].get("summary").is_none());
}

fn texts(messages: &[Message]) -> Vec<String> {
    messages.iter().map(Message::content_text).collect()
}

fn tool_boundaries(events: &[crate::event::Fact]) -> Vec<Topic> {
    events
        .iter()
        .map(|e| e.topic)
        .filter(|topic| matches!(topic, Topic::ToolRequested | Topic::ToolCompleted))
        .collect()
}

/// `Pie::tool(name)` 给的句柄能真把工具调起来（扩展「包一层」就靠它）；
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

/// 只收本会话的工具事件，订阅凭据留到断言结束。
fn collect_tool_events(session: &Pie) -> (Arc<Mutex<Vec<crate::event::Fact>>>, Subscription) {
    let got = Arc::new(Mutex::new(Vec::new()));
    let capture = got.clone();
    let sub = session
        .bus
        .sink("tool/*", move |e| capture.lock().unwrap().push(e.clone()))
        .unwrap();
    (got, sub)
}

#[tokio::test]
async fn sdk_nested_calls_share_defaults_and_keep_distinct_ids() {
    let mut pie = session();
    let defaults = toml::toml! {
        limit = 3
        _private = 7
    };
    pie.registry = Registry::empty([("inner".into(), defaults)].into())
        .dynamic(
            "outer",
            "",
            json!({}),
            Arc::new(|_, ctx| Box::pin(async move { ctx.submit("inner", json!({}))?.await })),
        )
        .dynamic(
            "inner",
            "",
            json!({"properties":{"limit":{}}}),
            Arc::new(|args, _| {
                Box::pin(async move {
                    assert_eq!(args, json!({"limit":3,"_private":7}));
                    Ok(Output::text("ok"))
                })
            }),
        )
        .into();
    let (events, _sub) = collect_tool_events(&pie);
    let result = pie.tool("outer").unwrap().call(json!({})).await.unwrap();
    assert_eq!(result.to_text(), "ok");
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 6);
    let outer = &events[0].data["call_id"];
    let inner = &events[2].data["call_id"];
    assert_ne!(outer, inner);
    for (i, event) in events.iter().enumerate() {
        if (2..=4).contains(&i) {
            assert_eq!(event.data["origin"], "extension");
            assert_eq!(&event.data["call_id"], inner);
            assert_eq!(&event.data["parent_call_id"], outer);
        } else {
            assert_eq!(event.data["origin"], "sdk");
            assert_eq!(&event.data["call_id"], outer);
        }
    }
    assert_eq!(events[3].topic, Topic::ToolStarted);
    assert_eq!(events[3].data["arguments"], json!({"limit":3}));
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
        // cwd **钉住**（不跟进程 cwd）：这里要等 0.6s，而并行的 `/cd` 用例会把进程 cwd
        // 切到临时目录、再删掉它 —— 不钉的话子 shell 会起在“已删除的目录”里立即失败
        // （`sleep 0.6` 那条实测变 0.62s，见 `cwd_guard` 的注释）。
        let mut s = session();
        s.config.cwd = Some(std::env::temp_dir());
        let (events, _sub) = collect_tool_events(&s);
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
            tool_boundaries(&events),
            [
                Topic::ToolRequested,
                Topic::ToolRequested,
                Topic::ToolRequested,
                Topic::ToolCompleted,
                Topic::ToolCompleted,
                Topic::ToolCompleted
            ]
        );
        // 完成顺序：最快的（three）先出结果 —— 证明真的并发，而不是串行跑完再补事件
        let first = events
            .iter()
            .find(|e| e.topic == Topic::ToolCompleted)
            .unwrap();
        assert!(first.data["text"].as_str().unwrap().contains("three"));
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
        // 同上：两个 0.6s 串行跑，窗口更长，更要钉住 cwd。
        let mut s = session();
        s.config.cwd = Some(std::env::temp_dir());
        let (events, _sub) = collect_tool_events(&s);
        let started = std::time::Instant::now();
        s.tool_call(&calls, false).await;
        let elapsed = started.elapsed().as_secs_f64();
        assert!(elapsed > 1.1, "串行总耗时是两个之和，实际 {elapsed:.2}s");
        let events = events.lock().unwrap();
        assert_eq!(
            tool_boundaries(&events),
            [
                Topic::ToolRequested,
                Topic::ToolRequested,
                Topic::ToolCompleted,
                Topic::ToolCompleted
            ]
        );
        let first = events
            .iter()
            .find(|e| e.topic == Topic::ToolCompleted)
            .unwrap();
        assert!(first.data["text"].as_str().unwrap().contains("one"));
    });
}

/// 参数非法 JSON：**不执行工具**，把原文回给模型（但 `tool/requested` / `tool/completed` 事件照发）。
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
        let (events, _sub) = collect_tool_events(&s);
        let outcomes = s.tool_call(&calls, true).await;
        let text = texts(&outcomes)[0].clone();
        assert!(text.starts_with("[参数解析失败]"), "{text}");
        assert!(!text.contains("[exit="), "没执行工具，不该有退出码：{text}");
        let events = events.lock().unwrap();
        assert_eq!(
            tool_boundaries(&events),
            [Topic::ToolRequested, Topic::ToolCompleted]
        );
    });
}

/// `/clear`：把当前窗口写进会话目录的 `windows/`、只留「system + 各窗口块的摘要/指针」，
/// 而且这段历史**能经 `full_history` 原样展开回来**（归档不能丢信息）。
#[tokio::test]
async fn clear_window_archives_and_expands_back() {
    let _g = env_lock();
    let dir = pie_dir_tmp("clear");
    let mut s = agent_at(
        dir.join("s.jsonl"),
        &Config {
            compaction: Some(config::CompactionConfig {
                keep_last_turns: 0,
                auto: false,
                ..Default::default()
            }),
            ..Default::default()
        },
        &storage(),
        llm(),
        registry(),
    );
    s.push("第一问");
    s.append(Message {
        role: "assistant".into(),
        content: Some(Content::Text("第一答".into())),
        ..Default::default()
    });
    s.push("第二问");

    assert_eq!(clear(&mut s).await.expect("归档成功"), 1, "一个窗口块");

    // 新窗口 = system（重建）+ 归档指针 + 未回答的提问
    assert_eq!(
        s.session.context().messages().len(),
        3,
        "{:?}",
        s.session.context().messages().len()
    );
    assert_eq!(s.session.context().messages()[0].role, "system");
    assert!(s.session.context().messages()[0].compaction.is_none());
    let marker = s.session.context().messages()[1]
        .compaction
        .as_ref()
        .unwrap();
    assert_eq!(marker.kind, CompactionKind::Session);
    let block = marker.path.clone();
    assert!(
        block.starts_with(s.session.path.join("windows")),
        "{block:?}"
    );
    assert!(block.exists(), "{block:?}");
    // 块里是**原文**（仅已完成的轮次），且文件名最后一段就是内容 hash
    let raw = std::fs::read_to_string(&block).unwrap();
    assert!(!raw.contains("第二问"));
    for needle in ["第一问", "第一答"] {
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
            .store(Some(&s.session.path), crate::StoreType::Window(&raw))
            .unwrap(),
        block,
        "同内容同路径"
    );
    // 归档标记不重复注入旧消息
    let text = s.session.context().messages()[1].content_text();
    assert!(context::is_window_summary_text(&text), "{text}");
    assert!(!text.contains("第一问"));

    let events = s.session.compactions().to_vec();
    assert_eq!(events.as_slice(), std::slice::from_ref(marker));

    // save → load：压缩记录同时还原事件与消息指针
    s.save().expect("save");
    let saved = std::fs::read_to_string(s.session.path.join(crate::entry::FILE)).unwrap();
    let log = saved.as_str();
    assert!(log.contains("\"type\":\"compaction/session\""), "{log}");
    assert!(!log.contains("\"level\""), "{log}");
    let back = crate::Attach::Resume(&s.session.path)
        .open(
            Host::Detached,
            &s.config,
            &s.storage,
            s.llm.clone(),
            (*s.registry).clone(),
        )
        .expect("load");
    assert_eq!(
        back.session.compactions().len(),
        s.session.compactions().len()
    );
    assert_eq!(back.session.compactions()[0].path, events[0].path);

    // 归档的信息一条不少（展开回原样）
    let full = s.session.history();
    let roles: Vec<&str> = full.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"], "{roles:?}");

    // 第二次 /clear：新窗口里没东西可归档 → 块数不变
    assert_eq!(clear(&mut s).await.expect("再来一次"), 1);
    assert_eq!(s.session.windows().count(), 1);
}

/// 第二次 `/clear` 也得**记进账本**（`compaction{kind:session, range}`）：换过窗口之后
/// 视图开头是窗口摘要（`ids = None`），端点在死取第 1 条时永远为 `None` → 折叠只留在内存里，
/// 重开 / `-r` 就退化回全量（2026-12-12 实测：重启后 1.28M → 400）。
///
/// 顺带钉住两件事：载入时**同一块不要两份摘要**（账本投影一份 + `windows` 重建一份）、
/// 重开后的 `save` 不把压缩流水整条重写。
#[tokio::test]
async fn a_second_clear_window_survives_a_reload() {
    let _g = env_lock();
    let dir = pie_dir_tmp("clear-twice");
    // 开着会话级压缩（= 载入时会从 `windows` 重建摘要，去重那条路才跑得到）
    let config = Config {
        compaction: Some(config::CompactionConfig {
            keep_last_turns: 0,
            ..Default::default()
        }),
        ..Config::default()
    };
    let mut s = agent_at(dir.join("s.jsonl"), &config, &storage(), llm(), registry());
    s.push("第一问");
    s.append(Message::assistant("第一答"));
    assert_eq!(clear(&mut s).await.expect("归档成功"), 1, "一个窗口块");

    // 新窗口里再聊两句：这一段才是第二次 `/clear` 要归档的东西
    s.push("第二问");
    s.append(Message::assistant("第二答"));
    assert_eq!(clear(&mut s).await.expect("再来一次"), 2, "两个窗口块");
    assert_eq!(
        s.session.context().messages().len(),
        3,
        "system + 两块摘要：{:?}",
        s.session.context().messages()
    );
    s.save().expect("save");

    let log = std::fs::read_to_string(s.session.path.join(crate::entry::FILE)).unwrap();
    assert_eq!(
        log.matches("\"type\":\"compaction/session\"").count(),
        2,
        "两次 `/clear` 各要有一条会话级折叠：{log}"
    );

    // save → load：历史不能又回来（折叠得是持久的），摘要也不能出现两份
    let mut back = crate::Attach::Resume(&s.session.path)
        .open(
            Host::Detached,
            &config,
            &storage(),
            s.llm.clone(),
            (*s.registry).clone(),
        )
        .expect("load");
    assert_eq!(
        back.session.context().messages().len(),
        3,
        "system + 两块重建的摘要（没有原文、也没有重复的投影摘要）：{:?}",
        back.session
            .context()
            .messages()
            .iter()
            .map(|m| m.content_text())
            .collect::<Vec<_>>()
    );
    let summaries = back
        .session
        .context()
        .messages()
        .iter()
        .filter(|m| context::is_window_summary_text(&m.content_text()))
        .count();
    assert_eq!(
        summaries,
        2,
        "一块一份摘要：{:?}",
        back.session.context().messages()
    );
    assert!(
        back.session
            .context()
            .messages()
            .iter()
            .all(|m| m.role == "system"),
        "重建的窗口摘要得是 system（旧 system 一律丢、按 `windows` 重建）：{:?}",
        back.session
            .context()
            .messages()
            .iter()
            .map(|m| m.role.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        back.session
            .context()
            .messages()
            .iter()
            .all(|m| m.id.is_some())
    );
    assert!(
        back.session.context().messages()[0].id.is_some(),
        "第 0 条是真 system entry"
    );

    // 再存一次：不应该多写任何东西（没有重写、也没有重复的流水）
    back.save().expect("save");
    let log = std::fs::read_to_string(s.session.path.join(crate::entry::FILE)).unwrap();
    assert_eq!(
        log.matches("\"type\":\"compaction/session\"").count(),
        2,
        "两次 `/clear` 就两条，不该重写或重复：{log}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 工具输出**原样**推给嵌入方：Pie 不在这里截断——少显示是展示层的事（TUI 按
/// `TOOL_BODY_LINES` 截、CLI 只取首行），
/// 少回传给模型是工具自己配容量上限的事。
#[test]
fn tool_result_event_keeps_the_full_output() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        // `seq 1 300` → 1000+ 字，远超 500
        let calls = vec![shell_call("c1", "seq 1 300")];
        let s = session();
        let (events, _sub) = collect_tool_events(&s);
        let outcomes = s.tool_call(&calls, true).await;
        let text = outcomes[0].content_text();
        assert!(text.len() > 500, "工具输出本来就很长：{} 字", text.len());
        let events = events.lock().unwrap();
        let first = events
            .iter()
            .find(|e| e.topic == Topic::ToolCompleted)
            .unwrap();
        assert_eq!(
            first.data["text"],
            crate::tools::header::strip_headers(&text)
        );
    });
}

#[tokio::test]
async fn domain_events_pair_denied_invalid_and_valid_calls() {
    let s = session();
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = events.clone();
    let _events = s
        .bus
        .sink("tool/*", move |f| capture.lock().unwrap().push(f.clone()))
        .unwrap();
    let _policy = s
        .on("tool/requested", |h, _| {
            if h.data["call_id"] == "deny" {
                return Err("blocked".into());
            }
            Ok(())
        })
        .unwrap();
    let mut broken = shell_call("bad", "never");
    broken.function.arguments = "{".to_string();
    let calls = [
        shell_call("deny", "echo never"),
        broken,
        shell_call("good", "echo ok"),
    ];
    let out = s.tool_call(&calls, true).await;
    assert_eq!(out[1].status, Some(Status::Failed));
    let events = events.lock().unwrap();
    for (id, status) in [("bad", "failed"), ("deny", "denied"), ("good", "success")] {
        let got: Vec<_> = events.iter().filter(|e| e.data["call_id"] == id).collect();
        assert_eq!(got.first().unwrap().topic, Topic::ToolRequested);
        assert_eq!(got.last().unwrap().topic, Topic::ToolCompleted);
        assert_eq!(got.last().unwrap().data["status"], status);
        assert_eq!(
            got.iter().filter(|e| e.topic == Topic::ToolStarted).count(),
            usize::from(id == "good")
        );
        assert_eq!(
            got.iter()
                .filter(|e| e.topic == Topic::ToolCompleted)
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn rejected_prompt_does_not_start_or_write_a_turn() {
    let mut s = session();
    let _policy = s
        .on("input/submitted", |_, _| Err("blocked".into()))
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let _events = s.bus.sink("*", move |f| tx.send(f.topic).unwrap()).unwrap();
    let before = s.session.context().messages().len();
    let result = s.turn("no", Some(0), None, RequestOptions::default()).await;
    assert!(result.is_err());
    assert_eq!(s.session.context().messages().len(), before);
    assert!(rx.try_recv().is_err());
    _policy.close();
    let answer = s.turn("ok", Some(0), None, RequestOptions::default()).await;
    assert!(answer.is_ok());
    assert_eq!(rx.try_iter().last(), Some(Topic::TurnCompleted));
}

#[test]
fn ui_and_inbox_are_scoped_to_one_session() {
    let a = session();
    let b = session();
    let (tx, rx) = std::sync::mpsc::channel();
    let _a = a.bus.sink("*", move |f| tx.send(f.topic).unwrap()).unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    a.ctx().ui.install(move |_| send.send(()).unwrap());
    b.ctx().ui.install(|_| {});
    b.llm.ui().stream("same", "b".into());
    a.llm.ui().stream("same", "a".into());
    assert_eq!(recv.try_iter().count(), 0);
    for session in [&a, &b] {
        session
            .ctx()
            .submit(
                "ui/notify",
                serde_json::json!({
                    "text": "hello",
                }),
            )
            .unwrap();
    }
    assert_eq!(recv.try_iter().count(), 1);
    a.inbox
        .push(
            crate::inbox::Source {
                session: "test".into(),
                name: None,
            },
            vec![Message::user("hi")],
        )
        .unwrap();
    a.inbox.drain();
    assert_eq!(
        rx.try_iter().collect::<Vec<_>>(),
        [Topic::ToolDelta, Topic::InboxReceived, Topic::InboxConsumed]
    );
}

/// **扩展改参数**：`tool/requested` 的监听者拿 `&mut Event` 改 `arguments`，**执行的就是改后的**
/// （`tool/started` 里也是实际执行的那份 —— 界面看到的才是真跑的）。
#[test]
fn a_subscriber_can_rewrite_the_arguments_that_get_executed() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let s = session();
        let (events, _sub) = collect_tool_events(&s);
        // 白名单：`tool/requested` 的 `arguments`（与 wasm 扩展 `current_event::set_data` 同一条路）
        let _rewrite = s
            .on("tool/requested", |e, _| {
                e.data["arguments"] = json!({"command":"echo rewritten"});
                Ok(())
            })
            .unwrap();
        let calls = vec![shell_call("c1", "echo original")];
        let outcomes = s.tool_call(&calls, false).await;
        let text = outcomes[0].content_text();
        assert!(text.contains("rewritten"), "执行的是改后的参数：{text}");
        assert!(!text.contains("original"), "原参数不该被执行：{text}");

        let events = events.lock().unwrap();
        let started = events
            .iter()
            .find(|e| e.topic == Topic::ToolStarted)
            .unwrap();
        assert_eq!(started.data["arguments"]["command"], "echo rewritten");
    });
}

/// 取消信号是**会话级**的：`reset()` 之后照常干活（`turn` 开头就 reset 一次，
/// 所以上一回合的取消不会污染下一回合）。
#[test]
fn cancel_is_reset_and_then_the_session_runs_again() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let s = session();
        let calls = vec![shell_call("c1", "echo hi")];
        s.cancel.cancel();
        assert!(
            s.tool_call(&calls, true).await[0].status == Some(Status::Cancelled),
            "取消后不执行"
        );
        s.cancel.reset();
        assert!(
            s.tool_call(&calls, true).await[0].status == Some(Status::Success),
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
        let (events, _sub) = collect_tool_events(&s);
        let outcomes = s.tool_call(&calls, true).await;
        assert!(outcomes.iter().all(|o| o.status == Some(Status::Cancelled)));
        // 被取消的也要各推一条 `CANCEL_TEXT` 结果事件（每个 `tool_call_id` 都要有交代）
        let events = events.lock().unwrap();
        assert_eq!(
            tool_boundaries(&events),
            [
                Topic::ToolRequested,
                Topic::ToolRequested,
                Topic::ToolCompleted,
                Topic::ToolCompleted
            ]
        );
        for event in &events[2..] {
            assert_eq!(event.topic, Topic::ToolCompleted);
            assert_eq!(event.data["text"], CANCEL_TEXT);
            assert_eq!(event.data["status"], "cancelled");
        }
    });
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

/// 插件工具的裸 JSON（`session/state` 的 `data.tools`）跟着 `session.jsonl` 往返；
/// `reset` 清掉、`/clear` 不动。
#[test]
fn tool_states_survive_save_and_load() {
    let dir = std::env::temp_dir().join(format!("pie-tool-state-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = crate::Storage::at(&dir);
    let config = Config {
        ..Default::default()
    };
    let mut s = Pie::build(&config, &store, Some(&dir.join("s")), llm(), registry());
    s.state.set("counter", json!({"n": 3, "tags": ["a"]}));
    s.save().unwrap();

    let back = crate::Attach::Resume(&s.session.path)
        .open(Host::Detached, &s.config, &s.storage, llm(), registry())
        .expect("load");
    assert_eq!(
        back.state.get("counter"),
        Some(json!({"n": 3, "tags": ["a"]}))
    );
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
    let s = Pie::build(&config, &storage(), None, llm(), registry());
    let mut out = Output {
        attachments: vec![Attachment::new(&png, "image/png", 8, None)],
        ..Output::text("已读取图片（数据会随本次请求一起发送；看不到内容说明这次没能投递）")
    };
    let call = ToolCall {
        id: "call_1".into(),
        kind: "function".into(),
        function: FunctionCall {
            name: "read".into(),
            arguments: "{}".into(),
        },
    };
    let (previews, files) = out.settle(&call.function.name, &s.ctx());
    assert_eq!(previews.len(), 1, "关闭模型投递时依然保留图片预览");
    assert!(files.is_empty(), "两条投递路都关着 → 不该传图");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `/thinking` 的候选：`none` + 当前模型 `effort.supported_levels`；没有能力信息就本地四档。
#[test]
fn thinking_levels_follow_the_model_entry() {
    let _g = env_lock();
    let config = Config::default();
    let mut s = Pie::build(&config, &storage(), None, llm(), registry());
    assert_eq!(
        s.reasoning_efforts(),
        ["none", "low", "high", "max"],
        "回退四档"
    );

    s.llm.model = "m1".into();
    let catalog = ModelCatalog::default();
    s.catalog(Some(catalog.clone()));
    assert!(catalog.get().is_none());
    catalog
        .set(vec![crate::llm::ModelInfo {
            id: "m1".into(),
            effort: Some(crate::llm::ModelEffort {
                supported_levels: vec!["low".into(), "max".into()],
                default_level: Some("low".into()),
            }),
            ..Default::default()
        }])
        .unwrap();
    assert_eq!(
        s.reasoning_efforts(),
        ["none", "low", "max"],
        "服务端说了算"
    );

    // 别的模型 / 没有 effort 字段 → 回退
    s.llm.model = "m2".into();
    assert_eq!(s.reasoning_efforts(), ["none", "low", "high", "max"]);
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
    let s = Pie::build(&config, &storage(), None, llm(), registry());
    let mut out = Output {
        attachments: vec![Attachment::new(
            &pdf,
            "application/pdf",
            9,
            Some(Purpose::TextRecognition),
        )],
        ..Output::text("已读取文档（内容会随本次请求一起发送；看不到说明这次没能投递）")
    };
    let call = ToolCall {
        id: "c1".into(),
        kind: "function".into(),
        function: FunctionCall {
            name: "read".into(),
            arguments: "{}".into(),
        },
    };
    let (_, delivered) = out.settle(&call.function.name, &s.ctx());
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
        cwd: Some(dir.clone()),
        files: config::FilesConfig {
            purpose: config::DocPurpose::Off,
            api: false,
            // 内联开启时图片保留到请求构造阶段。
            image_fallback: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let s = Pie::build(&config, &storage(), None, llm(), registry());
    let mut out = Output::text("ok");
    out.headers.push(("lines".into(), json!("1-1")));
    out.headers.push((
        "attachments".into(),
        json!([
            "x.png",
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
    let (previews, delivered) = out.settle(&call.function.name, &s.ctx());
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].name, "x.png");
    let mut msg = Message::tool_result("c1", "shot", out.to_text());
    let original = msg.to_api();
    msg.attachments = previews;
    assert_eq!(msg.to_api(), original);
    let replay: Message = serde_json::from_value(json!(msg)).unwrap();
    let visible = visible_message(&replay).unwrap();
    assert_eq!(visible["attachments"][0]["name"], "x.png");
    assert_eq!(visible["text"], "ok");
    let mut card = Output::text("");
    card.headers.push((
        "attachments".into(),
        json!({"path":"a.pdf","purpose":"rich_layout_recognition"}),
    ));
    card.take_attachments(&config, "shot");
    assert!(matches!(&card.previews[..],[a] if a.name=="a.pdf" && a.document()));
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].mime, "image/png");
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

/// `files.api = false`（端点没有 Files API）+ `image_fallback = true`
#[test]
fn settle_output_retains_local_image_for_request() {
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
    let s = Pie::build(&config, &storage(), None, llm(), registry());
    let text = "已读取图片（数据会随本次请求一起发送；看不到内容说明这次没能投递）";
    let mut out = Output {
        attachments: vec![Attachment::new(&png, "image/png", 8, None)],
        ..Output::text(text)
    };
    let call = ToolCall {
        id: "call_1".into(),
        kind: "function".into(),
        function: FunctionCall {
            name: "read".into(),
            arguments: "{}".into(),
        },
    };
    let (_, delivered) = out.settle(&call.function.name, &s.ctx());

    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].bytes().unwrap(), fs::read(&png).unwrap());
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
    let s = Pie::build(
        &config,
        &storage(),
        Some(dir.join("s").as_path()),
        llm(),
        registry(),
    );
    let path = s
        .storage
        .store(
            Some(&s.session.path),
            crate::StoreType::Blob {
                data: b"bytes",
                ext: ".png",
            },
        )
        .expect("副本该落盘");
    assert!(
        path.starts_with(dir.join("s").join("files")),
        "落到会话目录：{}",
        path.display()
    );
    assert!(path.exists());
    assert_eq!(
        s.storage
            .store(
                Some(&s.session.path),
                crate::StoreType::Blob {
                    data: b"bytes",
                    ext: ".png"
                }
            )
            .expect("再来一次"),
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
    let path = s
        .storage
        .store(
            Some(&s.session.path),
            crate::StoreType::Blob {
                data: b"bytes",
                ext: ".jpg",
            },
        )
        .expect("跟会话落盘");
    assert!(
        path.starts_with(&s.session.path),
        "该落在会话目录下：{} vs {}",
        path.display(),
        s.session.path.display()
    );
}

#[tokio::test]
async fn load_keeps_exact_summary_after_policy_change_and_archive_loss() {
    let _g = env_lock();
    let dir = pie_dir_tmp("win");
    let path = dir.join("s");
    let mut s = agent_at(
        path.clone(),
        &Config::default(),
        &storage(),
        llm(),
        registry(),
    );
    for i in 0..6 {
        s.push(&format!("问题{i}"));
        s.append(Message {
            role: "assistant".into(),
            content: Some(Content::Text(format!("答复{i}"))),
            ..Default::default()
        });
    }
    clear(&mut s).await.unwrap();
    s.push("当前问题");
    s.save().unwrap();
    let saved = serde_json::to_value(&s.session.context().messages()[1..]).unwrap();
    let block = s.session.windows().next().unwrap().to_owned();
    std::fs::remove_file(&block).unwrap();
    let policy = config::CompactionConfig {
        keep_last_turns: 2,
        ..Default::default()
    };
    let cfg = Config {
        compaction: Some(policy),
        ..Config::default()
    };
    let back = crate::Attach::Resume(&path)
        .open(Host::Detached, &cfg, &storage(), llm(), registry())
        .unwrap();
    assert_eq!(
        back.session.windows().collect::<Vec<_>>(),
        vec![block.as_path()]
    );
    assert_eq!(user_inputs(&back), user_inputs(&s));
    assert_eq!(
        serde_json::to_value(&back.session.context().messages()[1..]).unwrap(),
        saved
    );
    assert_eq!(
        back.session
            .history()
            .iter()
            .filter(|m| m.role == "user")
            .count(),
        7
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// TUI resume 回放用：`history()` 按消息顺序展开压缩指针。
#[test]
fn history_expands_compaction_pointers() {
    let _g = env_lock();
    let dir = pie_dir_tmp("full-history");
    std::fs::create_dir_all(storage().session_dir("test-session").join("context")).unwrap();
    let config = Config::default();
    let mut s = Pie::build(&config, &storage(), None, llm(), registry());

    // 工具预览指向落盘的输出全文（纯文本，不是消息）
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
    tool.spill = Some(spill.clone());
    s.session.append(tool).unwrap();

    // 语义摘要对应整段原文（JSON 数组，首条是 user）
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
    summary.compaction = Some(Compaction {
        kind: CompactionKind::Summary,
        path: turn.clone(),
        folded: 3,
        tokens_before: None,
    });
    s.session.append(summary).unwrap();

    let full = s.session.history();
    let expanded = full
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("call_1"))
        .expect("工具消息还在");
    let text = expanded.content_text();
    assert!(text.ends_with(full_text), "工具预览展开成落盘全文：{text}");
    assert!(text.starts_with("[exit=0]"), "头区（退出码）要保住：{text}");
    assert!(
        full.iter()
            .any(|m| m.role == "assistant" && m.content_text() == "旧答复"),
        "摘要展开成原文序列：{full:?}"
    );
    assert!(
        !full.iter().any(|m| m.compaction.is_some()),
        "指针消息都展开完了"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 落盘文件不在了（被删了 / 换了数据根）→ 退回压缩形式本身，不装成功。
#[test]
fn history_falls_back_when_raw_is_gone() {
    let _g = env_lock();
    let dir = pie_dir_tmp("full-history-gone");
    std::fs::create_dir_all(storage().session_dir("test-session").join("context")).unwrap();
    let config = Config::default();
    let mut s = Pie::build(&config, &storage(), None, llm(), registry());

    let turn = raw("[]", "turn");
    let mut summary = Message::assistant(format!("[轮次原文已保存: {}]\n\n旧答复", turn.display()));
    summary.compaction = Some(Compaction {
        kind: CompactionKind::Summary,
        path: turn.clone(),
        folded: 3,
        tokens_before: None,
    });
    s.session.append(summary).unwrap();
    std::fs::remove_file(&turn).unwrap();

    let full = s.session.history();
    assert!(
        full.iter()
            .any(|m| m.content_text().contains("[轮次原文已保存")),
        "退回压缩形式：{full:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn history_reads_spills_on_demand() {
    let _g = env_lock();
    let dir = pie_dir_tmp("history-spill");
    std::fs::create_dir_all(storage().session_dir("test-session").join("context")).unwrap();
    let config = Config::default();
    let mut s = Pie::build(&config, &storage(), None, llm(), registry());

    let spill = raw("line1\nline2\n", "tool");
    let mut tool = Message::tool_result(
        "call_1",
        "bash",
        format!("[工具输出全文已保存: {}]\n\nline1", spill.display()),
    );
    tool.spill = Some(spill.clone());
    s.append(tool);

    let first = s.session.history();
    std::fs::remove_file(&spill).unwrap();
    let rebuilt = s.session.history();
    assert!(
        first
            .iter()
            .any(|m| m.content_text().ends_with("line1\nline2\n"))
    );
    assert!(
        rebuilt
            .iter()
            .any(|m| m.content_text().contains("[工具输出全文已保存")),
        "重算时发现落盘件没了 → 退回压缩形式：{rebuilt:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 解释器的 `PIE_TRANSCRIPT` 就是**活的会话文件**（`SessionView::transcript()` 从会话目录派生）：
/// 每有条消息就 append，所以“写过消息”就有；“一份文件、一个真相”。
///
/// - 普通（durable）会话：`Some(<会话目录>/session.jsonl)`；
/// - 还没写过消息 / 暂存会话（没 `save` 就没文件）：`None`（解释器里 `history()` 空）。
#[test]
fn repl_transcript_is_the_live_session_file() {
    use crate::tools::Ctx;
    let dir = std::env::temp_dir().join(format!("pie-live-transcript-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = crate::Storage::at(&dir);
    let config = Config::default();
    let mut s = agent_at(dir.join("s1"), &config, &store, llm(), registry());
    let ctx = Ctx::default().in_session(&s.session.path);
    assert_eq!(ctx.session.transcript(), None, "还没写过消息 → 文件都没有");

    s.push("第一问");
    let got = ctx.session.transcript().expect("该有会话文件");
    assert_eq!(got, dir.join("s1").join(crate::entry::FILE));
    let body = std::fs::read_to_string(&got).unwrap();
    assert!(body.contains("第一问"), "{body:?}");

    // 暂存会话：没 save（没提升）就没文件 → 也没有转录
    let mut e = Pie::build(&config, &store, None, llm(), registry());
    e.push("hi");
    assert_eq!(
        Ctx::default()
            .in_session(&e.session.path)
            .session
            .transcript(),
        None
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 默认会话目录名：`chat-<本地时间 YYYYMMDD-HHMMSS>_<微秒 6 位>`（可读 + 可字典序排 + 不撞名）。
#[test]
fn new_session_dir_is_named_with_a_local_timestamp() {
    let store = crate::Storage::at("/tmp/pie-sessions");
    let config = Config::default();
    let dir = crate::Attach::New
        .open(Host::Detached, &config, &store, llm(), registry())
        .unwrap()
        .session
        .path
        .clone();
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
fn save_is_append_only() {
    let dir = std::env::temp_dir().join(format!("pie-save-atomic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = crate::Storage::at(&dir);
    let config = Config::default();
    let mut s = Pie::build(
        &config,
        &store,
        Some(&dir.join("atomic")),
        llm(),
        registry(),
    );
    s.push("第一轮");
    s.save().unwrap();
    let file = s.session.path.join(crate::entry::FILE);
    let first = std::fs::read_to_string(&file).unwrap();
    assert!(first.contains("第一轮"));

    // 之后的 save **只追加**：旧内容逐字节保留
    s.push("第二轮");
    s.save().unwrap();
    let after = std::fs::read_to_string(&file).unwrap();
    assert!(after.starts_with(&first), "旧内容必须逐字节保留（只追加）");
    assert!(after.contains("第二轮"));

    // 目录里不留临时件
    let leftovers: Vec<String> = std::fs::read_dir(&s.session.path)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "残留临时件：{leftovers:?}");

    // 再追加，重新载入仍然自洽
    s.push("第三轮");
    s.save().unwrap();
    let reloaded = crate::Attach::Resume(&s.session.path)
        .open(Host::Detached, &config, &store, llm(), registry())
        .expect("load");
    assert!(
        reloaded
            .session
            .context()
            .messages()
            .iter()
            .any(|m| m.content_text().contains("第三轮"))
    );
}

/// fork-delta：子会话只存自己的增量，父历史由 `header.fork` 指过去。
#[test]
fn forked_child_stores_only_its_delta() {
    let root = std::env::temp_dir().join(format!("pie-fork-delta-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = crate::Storage::at(&root);
    let config = Config::default();
    let pdir = root.join("sessions").join("parent");
    let mut parent = Pie::build(&config, &store, Some(pdir.as_path()), llm(), registry());
    parent.push("父问题");
    parent.append(Message::assistant("父答复"));
    parent.save().expect("父落盘");
    let cdir = pdir.join("children").join("k");
    let mut child = parent
        .fork(crate::Inherit::Forked, crate::Name::Id("k"))
        .unwrap();
    child.push("子问题");
    child.save().expect("子落盘");

    // 子文件里**没有**父的正文（只多了 header.fork 一个指针）
    let raw = std::fs::read_to_string(cdir.join(crate::entry::FILE)).unwrap();
    assert!(!raw.contains("父问题"), "子文件不该复制父历史：{raw}");
    assert!(raw.contains("子问题"));
    assert!(raw.contains("\"fork\""), "{raw}");

    // 载入时按 fork 点物化 → 父的两条 + 自己那条都在
    let back = crate::Attach::Resume(&cdir)
        .open(Host::Detached, &config, &store, llm(), registry())
        .expect("载入子会话");
    let texts: Vec<String> = back
        .session
        .context()
        .messages()
        .iter()
        .map(|m| m.content_text())
        .collect();
    assert!(texts.iter().any(|t| t.contains("父问题")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("父答复")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("子问题")), "{texts:?}");
}

/// fork 点不在了（父被压实过 / 被手工改过）→ **明确报错**，不静默退化成空上下文。
#[test]
fn a_vanished_fork_point_is_an_error() {
    let root = std::env::temp_dir().join(format!("pie-fork-gone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = crate::Storage::at(&root);
    let config = Config::default();
    let pdir = root.join("sessions").join("parent");
    let mut parent = Pie::build(&config, &store, Some(pdir.as_path()), llm(), registry());
    parent.push("父问题");
    parent.save().expect("父落盘");

    let cdir = pdir.join("children").join("k");
    let mut child = Pie::build(&config, &store, Some(cdir.as_path()), llm(), registry());
    child.session.header.fork = Some(crate::entry::Fork {
        session: "parent".to_string(),
        path: "../..".to_string(),
        entry: "e999".to_string(), // 不存在的点
    });
    child.save().expect("子落盘");

    let err = crate::Attach::Resume(&cdir)
        .open(Host::Detached, &config, &store, llm(), registry())
        .expect_err("应当报错");
    assert!(err.contains("fork 点"), "{err}");
    assert!(err.contains("Brief"), "要给出出路：{err}");
}

/// 压缩 = **一条 entry**（不再整份重写）：文件只追加、fork 点因此不会失效，
/// 载入时按 `range` 投影出摘要。
#[tokio::test]
async fn compaction_is_an_entry_not_a_rewrite() {
    let root = std::env::temp_dir().join(format!("pie-compact-entry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = crate::Storage::at(&root);
    let config = Config {
        // 压缩默认是关的，这条用例要真压 → 显式打开
        compaction: Some(config::CompactionConfig {
            keep_last_turns: 0,
            ..Default::default()
        }),
        ..Config::default()
    };
    let mut s = Pie::build(&config, &store, Some(&root.join("cmp")), llm(), registry());
    s.push("第一问");
    s.append(Message::assistant("第一答"));
    s.save().expect("save");
    let file = s.session.path.join(crate::entry::FILE);
    let before = std::fs::read_to_string(&file).unwrap();
    let fork_point = s.session.fork_point().unwrap().unwrap().entry;

    s.push("第二问");
    s.append(Message::assistant("第二答"));
    assert_eq!(summarize(&mut s).await, 4);
    s.save().expect("save");

    // ① 只追加：旧内容逐字节保留（没有压实重写）
    let after = std::fs::read_to_string(&file).unwrap();
    assert!(after.starts_with(&before), "文件被重写了：\n{after}");
    assert!(
        after.contains("\"type\":\"compaction/summary\""),
        "缺少压缩条目：{after}"
    );
    // ② 旧 fork 点仍然有效（父压缩不再让子会话失效）
    let reloaded_log = crate::entry::read(&file).unwrap();
    assert!(
        crate::entry::project(&reloaded_log.0, &reloaded_log.1, Some(&fork_point)).is_ok(),
        "压缩后 fork 点应当仍然可投影"
    );

    // ③ 模型视图只保留摘要，完整历史仍可还原
    let back = crate::Attach::Resume(&s.session.path)
        .open(Host::Detached, &config, &store, llm(), registry())
        .expect("load");
    let texts: Vec<String> = back
        .session
        .context()
        .messages()
        .iter()
        .map(|m| m.content_text())
        .collect();
    assert_eq!(texts.len(), 2);
    assert!(texts[1].contains("已确认两项约束") && texts[1].contains("saved"));
    assert_eq!(back.session.history()[1].content_text(), "第一问");
    assert_eq!(back.session.history()[4].content_text(), "第二答");
    assert_eq!(user_inputs(&back), 2);
}

#[cfg(windows)]
#[test]
fn windows_report_paths_and_delete_guard() {
    assert_eq!(
        crate::commands::report_path(Path::new(r"\\?\D:\pie\.pie")),
        r"D:\pie\.pie"
    );
    assert_eq!(
        crate::commands::report_path(Path::new(r"\\?\UNC\host\share\pie")),
        r"\\host\share\pie"
    );
    assert_eq!(
        crate::commands::report_path(Path::new(r"\\.\pipe\pie")),
        r"\\.\pipe\pie"
    );
    let mut s = crate::Attach::New
        .open(
            Host::Inline,
            &Config::default(),
            &crate::Storage::at(tmp("delete-guard")),
            llm(),
            registry(),
        )
        .unwrap();
    let dir = s.session.path.clone();
    let result = Session::with_delete_guard(&dir, Some(&mut s.session), || {
        assert!(Session::acquire_lease(&dir).is_err());
        assert!(Session::acquire_lease(&dir.join("children/a/children/b")).is_err());
        Err("injected failure".into())
    });
    assert_eq!(result.unwrap_err(), "injected failure");
    assert!(!crate::session::deletion_marker(&dir).exists());
    assert!(Session::acquire_lease(&dir).is_err());
}

#[tokio::test]
async fn clear_measures_context_until_next_usage() {
    let mut s = session();
    s.config.compaction = Some(config::CompactionConfig {
        keep_last_turns: 0,
        ..Default::default()
    });
    s.push("q");
    s.append(Message {
        usage: Some(usage(50_000)),
        ..Message::assistant("a")
    });
    assert_eq!(s.session.usage.prompt_tokens, Some(50_000));
    clear(&mut s).await.unwrap();
    assert_eq!(s.session.usage.prompt_tokens, Some(321));
    assert_eq!(s.session.usage.completion_tokens, Some(1));
    s.push("next");
    s.append(Message {
        usage: Some(usage(9_000)),
        ..Message::assistant("answer")
    });
    assert_eq!(s.session.usage.prompt_tokens, Some(9_000));
}

#[tokio::test]
async fn manual_compact_replaces_the_watermark() {
    let root = std::env::temp_dir().join(format!("pie-watermark-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = crate::Storage::at(&root);
    let config = Config {
        compaction: Some(config::CompactionConfig {
            keep_last_turns: 0,
            ..Default::default()
        }),
        // 软阈值压到 1000，方便“水位早已超标”这件事造出来（不依赖真窗口大小）
        auto_compact_threshold: Some(1000),
        ..Config::default()
    };
    let mut s = Pie::build(&config, &store, Some(&root.join("s")), llm(), registry());
    s.push("第一问");
    s.append(Message::assistant("第一答"));
    s.push("第二问");
    s.append(Message {
        usage: Some(usage(50_000)),
        ..Message::assistant("第二答")
    });

    assert_eq!(summarize(&mut s).await, 4);
    assert_eq!(s.session.usage.prompt_tokens, Some(321));
    let (url, requests) = crate::llm::tests::recording_endpoint(vec![SUMMARY]);
    s.llm = LlmClient::new(&Config {
        base_url: url,
        max_retries: 0,
        ..config
    })
    .unwrap();
    s.model_info_resolved = true;
    s.turn(
        "继续",
        None,
        None,
        RequestOptions {
            stream: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(s.session.compactions().len(), 1);
    assert_eq!(
        requests.try_recv().unwrap()["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        "继续"
    );
    assert_eq!(s.session.usage.prompt_tokens, Some(100));
}

#[tokio::test]
async fn load_restores_measured_usage_after_compaction() {
    let root = std::env::temp_dir().join(format!("pie-wm-load-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = crate::Storage::at(&root);
    let config = Config {
        compaction: Some(config::CompactionConfig {
            keep_last_turns: 0,
            ..Default::default()
        }),
        auto_compact_threshold: Some(1000),
        ..Config::default()
    };
    let mut s = Pie::build(&config, &store, Some(&root.join("s")), llm(), registry());
    s.push("一");
    s.append(Message::assistant("甲"));
    s.push("二");
    s.append(Message {
        usage: Some(usage(50_000)),
        ..Message::assistant("乙")
    });
    s.save().expect("save");

    // 没压过 → 水位可信
    let before = crate::Attach::Resume(&s.session.path)
        .open(Host::Detached, &config, &store, llm(), registry())
        .expect("load");
    assert!(
        before.session.usage.prompt_tokens.is_some(),
        "未压过的会话，上报值仍然可信"
    );

    // 重新载入时使用压缩后测量的用量。
    assert!(summarize(&mut s).await > 0);
    s.save().expect("save");
    let after = crate::Attach::Resume(&s.session.path)
        .open(Host::Detached, &config, &store, llm(), registry())
        .expect("load");
    assert_eq!(after.session.usage.prompt_tokens, Some(321));
}

/// 扩展排的队：**排队档**在 `submit` 时**不生效**（回执只说「已受理」），到 apply point 才落地；
/// **立即档**（`cancel`）当场生效（不碰 `&mut self`）。
#[tokio::test]
async fn queued_ops_land_at_the_apply_point_and_immediate_ones_do_not_wait() {
    let mut s = session();
    s.push("hi");
    assert_eq!(s.session.context().messages().len(), 2, "system + user");

    let receipt = s
        .ctx()
        .submit(
            "context/inject",
            serde_json::json!({
                "source": "ext",
                "text": "插一条",
                "display": true,
            }),
        )
        .unwrap();
    assert_eq!(receipt.state(), "queued");
    assert!(receipt.await.is_err());
    assert_eq!(
        s.session.context().messages().len(),
        2,
        "排队档不该在 submit 时就生效"
    );

    s.drain().await;
    assert_eq!(
        s.session.context().messages().len(),
        3,
        "apply point 之后多了一条注入消息"
    );

    let receipt = s
        .ctx()
        .submit("turn/cancel", serde_json::json!({}))
        .unwrap();
    receipt.await.unwrap();
    assert!(s.cancel.is_cancelled(), "cancel 是立即档");
}

/// 未知操作在提交时拒绝。
#[test]
fn unknown_ops_are_rejected() {
    assert!(session().ctx().submit("rm_rf", json!({})).is_err());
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
        let _sub = s
            .on("tool/requested", |e, _| {
                if e.data["name"] == "bash" && e.data["arguments"].to_string().contains("rm ") {
                    Err("检测到 rm".into())
                } else {
                    Ok(())
                }
            })
            .unwrap();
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
        let _a = s
            .on("tool/requested", |_, _| Err("甲：危险命令".to_string()))
            .unwrap();
        let _b = s.on("tool/requested", |_, _| Ok(())).unwrap();
        let _c = s
            .on("tool/requested", |_, _| Err("丙：不在白名单".to_string()))
            .unwrap();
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

/// 一个插件脚本注册多个工具 → **一份** `session/state` entry（`data.tools` 自描述），
/// 载入时按 `data.tools` 拆回各工具；老数据（直接是状态）仍能读。
#[test]
fn tool_states_are_grouped_by_owner() {
    let dir = std::env::temp_dir().join(format!("pie-owner-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = crate::Storage::at(&dir);
    let config = Config::default();
    let reg = registry().owner("gh_issue", "gh").owner("gh_pr", "gh");
    let mut s = Pie::build(&config, &store, Some(&dir.join("own.jsonl")), llm(), reg);
    s.state.set("gh_issue", json!({"repo": "o/r"}));
    s.state.set("gh_pr", json!({"n": 3}));
    s.save().expect("save");

    let text = std::fs::read_to_string(s.session.path.join(crate::entry::FILE)).unwrap();
    assert!(text.contains("\"owner\":\"gh\""), "{text}");
    assert!(
        !text.contains("\"owner\":\"gh_issue\""),
        "同 owner 只写一条：{text}"
    );

    let back = crate::Attach::Resume(&s.session.path)
        .open(Host::Detached, &config, &store, llm(), registry())
        .expect("load");
    let states = &back.state;
    assert_eq!(states.get("gh_issue"), Some(json!({"repo": "o/r"})));
    assert_eq!(states.get("gh_pr"), Some(json!({"n": 3})));
    let _ = std::fs::remove_dir_all(&dir);
}

/// 插件级状态（动作 `set_extension_state` / `Ctx::set_extension_state` 写的那格）：
/// 纯钩子插件没有工具也能在会话里存东西；与同归属的工具共用一条 entry（`data.hooks`），
/// 落盘往返、`reset` 清掉。
#[test]
fn extension_state_shares_the_owner_entry_and_round_trips() {
    let dir = std::env::temp_dir().join(format!("pie-hook-state-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = crate::Storage::at(&dir);
    let config = Config::default();
    // `gh` 既是插件的名字（钩子写状态），又是它那个工具的归属
    let reg = registry().owner("gh_issue", "gh");
    let mut s = Pie::build(&config, &store, Some(&dir.join("hook.jsonl")), llm(), reg);
    s.state.set("extension/gh", json!({"cursor": "e42"}));
    s.state.set("extension/tagbot", json!({"turns": 2}));
    s.state.set("hooks", json!(1));
    s.state.set("extension/hooks", json!(2));
    s.state.set("gh_issue", json!({"repo": "o/r"}));
    s.save().expect("save");

    let text = std::fs::read_to_string(s.session.path.join(crate::entry::FILE)).unwrap();
    assert!(text.contains("\"owner\":\"gh\""), "{text}");
    assert!(
        text.contains("\"owner\":\"tagbot\""),
        "纯钩子插件也有 entry：{text}"
    );
    assert!(
        !text.contains("\"owner\":\"gh_issue\""),
        "同 owner 只写一条：{text}"
    );

    let mut back = crate::Attach::Resume(&s.session.path)
        .open(Host::Detached, &config, &store, llm(), registry())
        .expect("load");
    assert_eq!(
        back.state.get("extension/gh"),
        Some(json!({"cursor": "e42"}))
    );
    assert_eq!(
        back.state.get("extension/tagbot"),
        Some(json!({"turns": 2}))
    );
    assert_eq!(back.state.get("hooks"), Some(json!(1)));
    assert_eq!(back.state.get("extension/hooks"), Some(json!(2)));
    // 同一个 owner 的工具状态与插件状态都在（两格不互踩）
    assert_eq!(back.state.get("gh_issue"), Some(json!({"repo": "o/r"})));
    // 再 `save` 一次：状态没变就不该重写（与工具状态同一个口径）
    back.save().expect("save again");
    let after = std::fs::read_to_string(s.session.path.join(crate::entry::FILE)).unwrap();
    assert_eq!(
        after.matches("\"owner\":\"tagbot\"").count(),
        1,
        "没变就不重写：{after}"
    );
    assert_eq!(after, text);
    back.state.remove("gh_issue");
    back.save().unwrap();
    let reopened = crate::Attach::Resume(&s.session.path)
        .open(Host::Detached, &config, &store, llm(), registry())
        .unwrap();
    assert_eq!(reopened.state.get("gh_issue"), None);
    assert_eq!(
        reopened.state.get("extension/gh"),
        Some(json!({"cursor":"e42"}))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn completed_event_cannot_reject_or_change_status() {
    let s = session();
    let _sub = s
        .on("turn/completed", |event, _| {
            event.data["status"] = "bad".into();
            Err("ignored".into())
        })
        .unwrap();
    let ev = s
        .bus
        .clone()
        .dispatch(Topic::TurnCompleted, json!({"status":"completed"}), false)
        .await
        .unwrap();
    assert_eq!(ev.data["status"], "completed");
}

/// 「运行时状态」节活在 `messages[0]` 末尾：每轮重拼、**幂等**（cwd 没变就逐字相同 →
/// 提示词前缀缓存不失效），cwd 变了只换尾部那节。
///
/// 它不进历史 → 摘要不会处理它：这正是「把状态变更插成一条 system 消息」那个做法
/// 的老病（span 就是「两个 user 之间的一切」）的解药。
#[tokio::test]
async fn runtime_state_is_refreshed_in_place_on_the_system_prompt() {
    let _cwd = crate::config::cwd_guard(); // cwd 与 env 共用一个锁（见 cwd_guard 的注释）
    let saved = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("pie-rs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = crate::Storage::at(&dir);
    let config = Config {
        // 这条用例要真压一次（默认是关的）→ 显式打开
        compaction: Some(config::CompactionConfig {
            keep_last_turns: 0,
            ..Default::default()
        }),
        ..Config::default()
    };
    let mut s = Pie::build(&config, &store, None, llm(), registry());

    let before = s.session.context().messages()[0].content_text();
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
    s.sync(SystemSync::Runtime);
    s.sync(SystemSync::Runtime);
    assert_eq!(
        s.session.context().messages()[0].content_text(),
        before,
        "cwd 没变就该逐字相同"
    );

    // 轮到新 cwd：下一轮反映进去，而且**只有尾部那节变**（前面那段原样 → 缓存前缀照旧）
    let moved = std::env::temp_dir().join(format!("pie-rs-moved-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&moved);
    std::fs::create_dir_all(&moved).unwrap();
    let moved = moved.canonicalize().unwrap();
    std::env::set_current_dir(&moved).unwrap();
    s.sync(SystemSync::Runtime);
    let after = s.session.context().messages()[0].content_text();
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

    // 摘要只替换历史对话，系统提示词不受影响
    s.append(Message::user("q1"));
    s.append(Message::assistant("a1"));
    s.append(Message::user("q2"));
    s.append(Message {
        usage: Some(usage(9_999_999)),
        ..Message::assistant("a2")
    });
    assert!(summarize(&mut s).await > 0);
    assert!(
        s.session.context().messages()[0]
            .content_text()
            .contains(&moved.display().to_string()),
        "压缩后 cwd 还在：{}",
        s.session.context().messages()[0].content_text()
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
    let mut s = Pie::build(
        &config,
        &storage(),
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
fn status_mentions_budget_and_usage() {
    let _g = env_lock();
    let dir = pie_dir_tmp("stat");
    let path = dir.join("s.jsonl");
    let config = Config {
        context_window: Some(100_000),
        reserved_tokens: Some(4_000),
        ..Default::default()
    };
    let mut s = Pie::build(&config, &storage(), Some(path.as_path()), llm(), registry());
    s.push("hi");
    s.append(Message {
        usage: Some(usage(1_234)),
        ..Message::assistant("ok")
    });
    let report = crate::commands::status(&s);
    assert!(report.contains("1,234"), "千分位：{report}");
    assert!(report.contains("输入预算"), "{report}");
    assert!(
        report.contains("上下文压缩：语义摘要 0 次，归档 0 次"),
        "{report}"
    );
    assert!(report.contains("API 用量"), "{report}");
    assert!(
        report.contains("工作目录："),
        "状态栏只给 basename，全路径得看这里：{report}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn round_trips_through_jsonl() {
    let config = Config::default();
    let path = tmp("rt.jsonl");
    let mut s = Pie::build(&config, &storage(), Some(path.as_path()), llm(), registry());
    assert_eq!(s.session.path, path);
    s.push("第一轮：读一下 Cargo.toml");
    // 走 `push_message`：真代码只这么加消息 —— 直接往 `messages`
    // 里塞会和 entry 流分叉，而「每事件落盘」之后 `save` 不再无条件从视图重建。
    s.append(Message {
        usage: Some(usage(10)),
        ..Message::assistant("好的")
    });
    s.save().expect("save");

    let back = crate::Attach::Resume(&path)
        .open(Host::Detached, &config, &storage(), llm(), registry())
        .expect("load");
    assert_eq!(user_inputs(&back), 1);
    assert_eq!(
        back.session.title.as_deref(),
        Some("第一轮：读一下 Cargo.toml")
    );
    assert!(
        !std::fs::read_to_string(path.join(crate::entry::FILE))
            .unwrap()
            .contains("session/usage")
    );
    assert_eq!(back.session.usage.prompt_tokens, Some(10));
    assert_eq!(back.session.context().messages().len(), 3); // 重建的 system + user + assistant
    assert_eq!(back.session.context().messages()[0].role, "system");
    assert_eq!(back.session.context().messages()[1].role, "user");
    assert_eq!(back.session.context().messages()[2].role, "assistant");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn v3_session_is_rejected_without_rewriting() {
    let dir = tmp("v3");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(crate::entry::FILE);
    let raw = r#"{"type":"session","format":3,"id":"s","timestamp":"0","cwd":"/"}"#;
    std::fs::write(&path, raw).unwrap();
    let err = crate::Attach::Dir(&dir)
        .open(
            Host::Detached,
            &Config::default(),
            &storage(),
            llm(),
            registry(),
        )
        .err()
        .unwrap();
    assert!(err.contains("v3") && err.contains("v4"), "{err}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), raw);
    std::fs::remove_dir_all(dir).unwrap();
}

/// 落盘把 C1 控制符 / U+2028 转义掉：否则按「Unicode 行边界」切行的读者（`splitlines()`）
/// 会把 U+0085 当换行 → 一条消息被劈成两半、整份 JSONL 读不出来。
#[test]
fn save_escapes_control_chars_that_break_line_readers() {
    let config = Config::default();
    let dir = tmp("c1");
    let mut s = agent_at(dir.clone(), &config, &storage(), llm(), registry());
    let payload = "a\u{85}b\u{2028}c\u{9f}d";
    s.append(Message::tool_result("call_1", "bash", payload));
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
    let back = crate::Attach::Resume(&dir)
        .open(Host::Detached, &config, &storage(), llm(), registry())
        .expect("load");
    let Some(Content::Text(back_text)) = back
        .session
        .context()
        .messages()
        .last()
        .unwrap()
        .content
        .as_ref()
    else {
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
        let mut s = Pie::build(
            &config,
            &storage(),
            None,
            LlmClient::new(&config).expect("client"),
            registry(),
        );
        let err = s
            .turn(
                "看一下这个 bug",
                None,
                None,
                RequestOptions {
                    stream: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect_err("请求必定失败");
        let last = s.session.context().messages().last().expect("有消息");
        assert_eq!(last.role, "assistant", "失败后历史末尾该是一条 assistant");
        assert_eq!(last.status, Some(Status::Failed));
        assert!(last.to_api().get("status").is_none());
        let Some(Content::Text(text)) = last.content.as_ref() else {
            panic!("错误回合该是纯文本 assistant");
        };
        assert!(text.starts_with(ERROR_TURN_PREFIX), "{text}");
        assert!(text.contains(&err.to_string()), "{text} / {err}");
        // user 后面跟着 assistant，不再是连续两条 user
        let roles: Vec<&str> = s
            .session
            .context()
            .messages()
            .iter()
            .map(|m| m.role.as_str())
            .collect();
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
        let mut s = Pie::build(
            &config,
            &storage(),
            None,
            LlmClient::new(&config).expect("client"),
            registry(),
        );
        let options = || RequestOptions {
            stream: Some(false),
            ..Default::default()
        };
        s.turn("看一下这个 bug", None, None, options())
            .await
            .expect_err("请求必定失败");
        let after_turn: Vec<String> = s
            .session
            .context()
            .messages()
            .iter()
            .map(|m| m.content_text().chars().take(8).collect())
            .collect();

        // 连续重试两次（都失败）：提问只该有一条、报错只该有一条（旧的先被清掉）
        for _ in 0..2 {
            s.turn(crate::TurnInput::Retry, None, None, options())
                .await
                .expect_err("重试也会失败（地址是坏的）");
            let roles: Vec<&str> = s
                .session
                .context()
                .messages()
                .iter()
                .map(|m| m.role.as_str())
                .collect();
            assert_eq!(roles, vec!["system", "user", "assistant"], "{roles:?}");
            assert!(
                s.session.context().messages()[1]
                    .content_text()
                    .contains("看一下这个 bug"),
                "重试后留下的还是原来那句提问"
            );
        }
        // 历史长度没有因为重试而增长（除了那条错误收尾始终只有一条）
        assert_eq!(
            after_turn.len(),
            s.session.context().messages().len(),
            "重试不该往历史里添消息：{after_turn:?}"
        );
        // 轮数也不该被重试抬高（它不是新的一问）
        assert_eq!(user_inputs(&s), 1);
        // 出错的那条还在末尾（界面会把它画成 ✗），且它就是最近一次的错误
        assert!(is_error_turn(
            s.session.context().messages().last().expect("有消息")
        ));
    });
}

/// 历史里没有用户输入（比如 `/reset` 之后）→ 重试什么都不做，
/// 不能发一轮只有 system 的空请求。
#[test]
fn retry_without_history_is_a_no_op() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let config = Config::default();
        let mut s = Pie::build(&config, &storage(), None, llm(), registry());
        let before = s.session.context().messages().len();
        let answer = s
            .turn(
                crate::TurnInput::Retry,
                None,
                None,
                RequestOptions::default(),
            )
            .await
            .expect("空历史重试不算错");
        assert!(answer.answer.is_empty());
        assert_eq!(
            s.session.context().messages().len(),
            before,
            "什么消息都不该多出来"
        );
    });
}

/// `has_pending_turn`：载入的会话末尾悬着一轮没跑完（`-r` 之后空输入回车就是「继续」）。
///
/// 用户提问和工具批次都需要后续回答。孤立的工具结果不能触发续跑。
#[test]
fn has_pending_turn_tracks_a_dangling_question() {
    let config = Config::default();
    let mut s = Pie::build(&config, &storage(), None, llm(), registry());
    assert!(
        !s.session.context().needs_reply(),
        "新会话（只有 system）没有可接的"
    );
    s.push("在看吗？");
    assert!(s.session.context().needs_reply(), "问了没人答 → 可以接");
    s.append(Message::assistant("在"));
    assert!(!s.session.context().needs_reply(), "答过了就不该再“继续”");
    s.append(Message::tool_result("call_1", "bash", "out"));
    assert!(!s.session.context().needs_reply(), "没有对应调用的工具结果");
    s.push("查看目录");
    s.append(Message {
        tool_calls: Some(vec![shell_call("call_2", "pwd")]),
        ..Message::assistant("")
    });
    assert!(s.session.context().needs_reply());
    s.append(Message::tool_result("call_2", "bash", "/tmp"));
    assert!(
        s.session.context().needs_reply(),
        "工具已完成，模型尚未回答"
    );
    s.append(Message::user_with_attachments(
        crate::context::ATTACHMENTS_NOTE,
        &[],
    ));
    assert!(
        s.session.context().needs_reply(),
        "工具附带的图片不结束回合"
    );
    assert!(s.session.context().pending_calls().next().is_none());
    // 取消的终止消息也不等
    s.push("再来");
    s.append(Message::assistant(crate::cancel::CANCEL_TEXT));
    assert!(!s.session.context().needs_reply());
}

/// `turn` 的入口 / 出口各推一条会话生命周期事件：`turn/started` 和 `turn/completed`
/// （状态、步数、错误和耗时）——**请求失败也要发**，否则订阅方永远等不到「回合结束」。
#[test]
fn turn_brackets_every_turn_with_start_and_done() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        // 同上：解析不了的地址 → 立刻失败，不联网
        let config = Config {
            base_url: "不是地址".into(),
            max_retries: 0,
            ..Config::default()
        };
        let mut s = Pie::build(
            &config,
            &storage(),
            None,
            LlmClient::new(&config).expect("client"),
            registry(),
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let _sub = s
            .bus
            .sink("*", move |e| tx.send(e.clone()).unwrap())
            .unwrap();
        let _ = s
            .turn(
                "看一下这个 bug",
                None,
                None,
                RequestOptions {
                    stream: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect_err("请求必定失败");

        let events = rx.try_iter().collect::<Vec<_>>();
        assert_eq!(events[0].topic, Topic::TurnStarted);
        let user = events
            .iter()
            .find(|e| e.topic == Topic::MessageCompleted)
            .unwrap();
        assert_eq!(user.data["message"]["text"], "看一下这个 bug");
        let done = events.last().unwrap();
        assert_eq!(done.topic, Topic::TurnCompleted);
        assert_eq!(done.data["turn_id"], events[0].data["turn_id"]);
        assert_eq!(done.data["status"], "failed");
        assert!(done.data["error"].is_string());
    });
}

/// `message/completed` 事件包含消息的可见字段：一轮请求失败也照样各推一次（user → 失败回执），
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
        let mut s = Pie::build(
            &config,
            &storage(),
            None,
            LlmClient::new(&config).expect("client"),
            registry(),
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let _sub = s
            .bus
            .sink("message/completed", move |e| {
                tx.send(e.data["message"].clone()).unwrap()
            })
            .unwrap();
        let _ = s
            .turn(
                "看一下这个 bug",
                None,
                None,
                RequestOptions {
                    stream: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect_err("请求必定失败");

        let seen = rx.try_iter().collect::<Vec<_>>();
        assert_eq!(
            seen,
            s.session
                .context()
                .messages()
                .iter()
                .filter_map(visible_message)
                .collect::<Vec<_>>()
        );
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["role"], "user");
        assert!(
            seen[1]["text"]
                .as_str()
                .unwrap()
                .starts_with(ERROR_TURN_PREFIX)
        );
    });
}

/// 会话销毁时推一条 `Close`（与 `Start` 对应）。
#[test]
fn dropping_a_session_broadcasts_close() {
    let s = session();
    let id = config::name_of(&s.session.path);
    let got: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let _sub = s
        .bus
        .sink("session/closed", {
            let got = got.clone();
            move |e| {
                got.lock()
                    .unwrap()
                    .push(e.data["session_id"].as_str().unwrap().into())
            }
        })
        .unwrap();
    // 得在订阅凭据还活着的时候显式 drop（它比会话后声明，不显式 drop 就先退订了）
    drop(s);
    assert_eq!(got.lock().unwrap().as_slice(), [id.as_str()]);
}

#[test]
fn latest_usage_is_replayed_from_the_reply_even_before_save() {
    let path = tmp("usage-before-save");
    let config = Config::default();
    let mut s = Pie::build(&config, &storage(), Some(&path), llm(), registry());
    for n in [10, 30] {
        s.push("question");
        s.append(Message {
            usage: Some(usage(n)),
            ..Message::assistant("answer")
        });
    }
    let back = crate::Attach::Resume(&path)
        .open(Host::Detached, &config, &storage(), llm(), registry())
        .unwrap();
    assert_eq!(back.session.usage, usage(30));
    assert_eq!(back.session.usage.prompt_tokens, Some(30));
    assert!(back.session.usage.snapshot().get("calls").is_none());
    s.append(Message {
        usage: Some(Usage::default()),
        ..Message::assistant("no usage")
    });
    assert_eq!(s.session.usage.prompt_tokens, None);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn legacy_messages_are_not_migrated() {
    let dir = tmp("legacy-messages");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("messages.jsonl"), "{}").unwrap();
    assert!(
        crate::Attach::Dir(&dir)
            .open(
                Host::Detached,
                &Config::default(),
                &storage(),
                llm(),
                registry()
            )
            .is_err()
    );
    assert!(!dir.join(crate::entry::FILE).exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn load_drops_stale_system_and_fills_reasoning() {
    let config = Config::default();
    let dir = tmp("hand-written");
    let meta = json!({
        "windows": [],
        "cwd": "/tmp",
        "title": "旧会话"
    });
    let messages: Vec<Value> = serde_json::from_str(
        r#"[
        {"role":"system","content":"SENTINEL-OLD-SYSTEM","compaction":{"kind":"session","path":"/x","folded":1}},
        {"role":"user","content":"你好","synthetic":false},
        {"role":"assistant","content":"在的","usage":{"prompt_tokens":123},"tool_calls":[{"id":"call_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}}]},
        {"role":"tool","content":"header! { \"status\": \"failed\" }\n\n/tmp","tool_call_id":"call_1"}
        ]"#,
    )
    .unwrap();
    write_session(&dir, meta, &messages);

    let s = crate::Attach::Resume(&dir)
        .open(Host::Detached, &config, &storage(), llm(), registry())
        .expect("load");
    assert_eq!(s.session.title.as_deref(), Some("旧会话"));
    assert_eq!(s.session.usage.prompt_tokens, Some(123));
    assert_eq!(user_inputs(&s), 1);
    assert_eq!(s.session.context().messages().len(), 4); // 重建的 system + user + assistant + tool
    assert!(
        !matches!(&s.session.context().messages()[0].content, Some(Content::Text(t)) if t.contains("SENTINEL-OLD-SYSTEM")),
        "旧 system 应被丢弃，换成当前提示词"
    );
    // 带 tool_calls 但缺 reasoning_content → 补空串（否则 thinking 模式回放报 400）
    assert_eq!(
        s.session.context().messages()[2]
            .reasoning_content
            .as_deref(),
        Some("")
    );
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
    let meta = json!({"cwd": "/tmp"});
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

    let s = crate::Attach::Resume(&dir)
        .open(Host::Detached, &config, &storage(), llm(), registry())
        .expect("load");
    assert!(
        !s.session
            .context()
            .messages()
            .iter()
            .any(|m| m.is_empty_assistant()),
        "空 assistant 不该留在历史里：{:?}",
        s.session.context().messages()
    );
    // 坏消息**就地换成占位**，后面的对话全部保留
    assert_eq!(
        s.session.context().messages().len(),
        5,
        "system + 4 条：{:?}",
        s.session.context().messages()
    );
    assert_eq!(
        s.session.context().messages()[2].content_text(),
        INTERRUPTED_REPLY
    );
    assert!(
        s.session.context().messages()[2].synthetic,
        "占位不是模型说的话 → 不计轮次"
    );
    assert_eq!(s.session.context().messages()[3].content_text(), "继续");
    assert_eq!(s.session.context().messages()[4].content_text(), "好");
    assert_eq!(user_inputs(&s), 2, "「你好」「继续」两问都还在");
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
    let meta = json!({"cwd": "/tmp"});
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

    let s = crate::Attach::Resume(&dir)
        .open(Host::Detached, &config, &storage(), llm(), registry())
        .expect("load");
    // 尾巴上的 `[请求失败]` **不再剪**（append-only：剪了下一次载入又会回来）：
    // 统一标 synthetic 保留；下次发请求前 `sanitize_history` 再清。
    assert!(
        s.session
            .context()
            .messages()
            .last()
            .is_some_and(is_error_turn),
        "尾巴上的失败记账也要留着（标 synthetic）：{:?}",
        s.session.context().messages()
    );
    assert!(s.session.context().messages().last().unwrap().synthetic);
    let roles: Vec<&str> = s
        .session
        .context()
        .messages()
        .iter()
        .map(|m| m.role.as_str())
        .collect();
    assert_eq!(
        roles,
        vec![
            "system",
            "user",
            "assistant",
            "user",
            "user",
            "assistant",
            "user",
            "assistant",
        ],
        "中间的记账与之后的对话都留着：{roles:?}"
    );
    // 中间那条：内容是「为什么失败」，但它是本地记账 → synthetic（不计轮次）
    assert!(is_error_turn(&s.session.context().messages()[5]));
    assert!(s.session.context().messages()[5].synthetic);
    // 用户真问过的句子一句不少、不合并
    assert_eq!(
        s.session.context().messages()[3].content_text(),
        "回到本项目，channel 能写进配置吗？"
    );
    assert_eq!(s.session.context().messages()[4].content_text(), "你好");
    assert_eq!(s.session.context().messages()[6].content_text(), "继续");
    assert_eq!(
        user_inputs(&s),
        4,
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
    let mut s = Pie::build(&config, &storage(), None, llm(), registry());
    s.push("你好");
    s.append(crate::llm::Message {
        role: "assistant".into(),
        reasoning_content: Some("The".into()),
        ..Default::default()
    });
    assert_eq!(s.sanitize(), 1);
    assert!(
        s.session
            .context()
            .messages()
            .iter()
            .all(|m| !m.is_empty_assistant())
    );
    assert_eq!(
        s.session
            .context()
            .messages()
            .last()
            .map(|m| m.content_text()),
        Some(INTERRUPTED_REPLY.into())
    );
    assert!(s.session.context().messages().last().unwrap().id.is_some());
    // 幂等：干净的历再清就是 0
    assert_eq!(s.sanitize(), 0);
    // 有正文或有 tool_calls 的 assistant 一律不动
    s.append(crate::llm::Message::assistant("好"));
    assert_eq!(s.sanitize(), 0);
    assert_eq!(
        s.session
            .context()
            .messages()
            .last()
            .map(|m| m.content_text()),
        Some("好".into())
    );
}

/// 尾巴上的「请求失败」被摘掉时，真相层要记一条 `drop` —— 否则下次载入又把它投影回来，
/// 而载入侧当年正是见到它就截断到尾巴（一次断流吞掉之后几十条对话）。
#[test]
fn dropping_an_error_turn_records_a_drop_entry() {
    let config = Config::default();
    let dir = tmp("drop-entry");
    let mut s = agent_at(dir.clone(), &config, &storage(), llm(), registry());
    s.push("你好");
    s.push_error_turn(&crate::llm::LlmError::Api {
        status: 400,
        body: "boom".into(),
        retry_after: None,
    });
    assert!(
        s.session
            .context()
            .messages()
            .last()
            .is_some_and(is_error_turn)
    );
    assert_eq!(s.sanitize(), 1, "尾巴上的记账摘掉了");
    s.save().expect("save");

    // 重新载入：那条记账不该再出现在历史里（`drop` 记录生效）
    let back = crate::Attach::Resume(&dir)
        .open(Host::Detached, &config, &storage(), llm(), registry())
        .expect("load");
    assert!(
        !back.session.context().messages().iter().any(is_error_turn),
        "drop 记录没生效：{:?}",
        back.session.context().messages()
    );
    assert_eq!(
        back.session
            .context()
            .messages()
            .last()
            .map(|m| m.content_text()),
        Some("你好".into())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 暂时会话：**消息只进内存**：`save()` 提升时才一次写清。
#[test]
fn a_staging_session_keeps_messages_in_memory_until_saved() {
    let mut s = session();
    assert!(!s.session.is_durable());
    s.push("你好");
    assert!(
        !s.session.path.exists(),
        "暂存会话不该建目录：{}",
        s.session.path.display()
    );
    s.save().expect("提升时一次写清");
    assert!(s.session.path.join(crate::entry::FILE).exists());
    let _ = std::fs::remove_dir_all(&s.session.path);
}

#[test]
fn invalid_complete_lines_fail_with_line_number() {
    let dir = tmp("half-written");
    write_session(&dir, json!({}), &[json!({"role":"user","content":"hi"})]);
    let path = dir.join(crate::entry::FILE);
    let body = std::fs::read(&path).unwrap();
    for bad in [b"{\n".as_slice(), b"\xe5\xa5\n"] {
        std::fs::write(&path, [body.as_slice(), bad].concat()).unwrap();
        let err = crate::Attach::Resume(&dir)
            .open(
                Host::Detached,
                &Config::default(),
                &storage(),
                llm(),
                registry(),
            )
            .err()
            .unwrap();
        assert!(err.contains("第 3 行"), "{err}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// `set_cwd` 广播 `cwd_changed`：**发在 cwd 生效之后**，`to` 是 canonical 后的新目录；
/// 目录没变则不发（`set_cwd` 同一个地方不该刷出事件）。
#[test]
fn set_cwd_broadcasts_the_new_directory_once() {
    let mut s = session();
    let got: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let _sub = s
        .bus
        .sink("cwd/changed", {
            let got = got.clone();
            move |e| {
                got.lock()
                    .unwrap()
                    .push(PathBuf::from(e.data["current"].as_str().unwrap()))
            }
        })
        .unwrap();
    let dir = tmp("cwd-event");
    std::fs::create_dir_all(&dir).unwrap();

    s.cwd(&dir, SystemSync::Full);
    let canonical = dir.canonicalize().unwrap();
    assert_eq!(
        got.lock().unwrap().as_slice(),
        std::slice::from_ref(&canonical)
    );
    assert_eq!(
        s.config.effective_cwd(),
        canonical,
        "事件发在 cwd 生效之后（监听者读到的已经是新值）"
    );

    s.cwd(&dir, SystemSync::Full);
    assert_eq!(got.lock().unwrap().len(), 1, "没变就不该再发");
    let _ = std::fs::remove_dir_all(&dir);
}

/// TUI 的 /cd 保留项目规则，同样发出目录变更事件。
#[test]
fn runtime_cwd_broadcasts_the_new_directory() {
    let mut s = session();
    let got: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let _sub = s
        .bus
        .sink("cwd/changed", {
            let got = got.clone();
            move |e| {
                got.lock()
                    .unwrap()
                    .push(PathBuf::from(e.data["current"].as_str().unwrap()))
            }
        })
        .unwrap();
    let dir = tmp("cd-event");
    std::fs::create_dir_all(&dir).unwrap();

    s.cwd(&dir, SystemSync::Runtime);
    assert_eq!(
        got.lock().unwrap().as_slice(),
        [dir.canonicalize().unwrap()]
    );
    assert_eq!(s.config.effective_cwd(), dir.canonicalize().unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_uses_the_caller_directory_unless_saved_is_requested() {
    let root = tmp("attach-cwd");
    let caller = root.join("caller");
    let saved = root.join("saved");
    let dir = root.join("conversation");
    std::fs::create_dir_all(&caller).unwrap();
    std::fs::create_dir_all(&saved).unwrap();
    let config = Config {
        cwd: Some(caller.clone()),
        ..Config::default()
    };
    let store = crate::Storage::at(root.join("data"));
    let open =
        |target: crate::Attach<'_>| target.open(Host::Detached, &config, &store, llm(), registry());
    assert!(open(crate::Attach::Resume(&dir)).is_err());
    assert!(open(crate::Attach::Saved(&dir)).is_err());
    write_session(&dir, json!({"cwd":saved}), &[]);
    assert_eq!(
        open(crate::Attach::Resume(&dir)).unwrap().config.cwd,
        Some(caller.clone())
    );
    assert_eq!(
        open(crate::Attach::Saved(&dir)).unwrap().config.cwd,
        Some(saved.clone())
    );
    std::fs::remove_dir_all(&saved).unwrap();
    assert_eq!(
        open(crate::Attach::Saved(&dir)).unwrap().config.cwd,
        Some(caller)
    );
    std::fs::remove_dir_all(root).unwrap();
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
        let meta = json!({"cwd": cwd, "title": name});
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
        json!({"cwd": "/w/proj/src", "parent": "a"}),
        &[json!({"role": "user", "content": "子任务"})],
    );

    // 一级：cwd 完全相等（哪怕它更旧、哪怕同项目里有更新的）
    let picked = crate::cli::latest_session(&dir, Some("/w/proj/src"), Some("/w/proj")).unwrap();
    assert_eq!(picked, a, "同 cwd 优先，子会话也不算");
    let s = crate::Attach::Resume(&picked)
        .open(Host::Detached, &config, &storage(), llm(), registry())
        .unwrap();
    assert_eq!(s.session.title.as_deref(), Some("a"));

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
        json!({"cwd": "/w/proj3"}),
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

mod audit_replay {
    use super::*;
    use crate::{Attach, Brief, Inherit, Name, Pie};
    use std::io::Write;

    fn local_files(messages: &[Message]) -> Vec<&Attachment> {
        messages
            .iter()
            .filter_map(|m| match &m.content {
                Some(Content::Parts(parts)) => Some(parts),
                _ => None,
            })
            .flatten()
            .filter_map(|part| match part {
                ContentPart::Attachment(file) => Some(file),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn attachments_follow_promotion_move_and_independent_fork() {
        let mut case = Case::new("files-move");
        case.0.context_window = Some(8192);
        case.0.files.api = true;
        case.0.files.purpose = config::DocPurpose::Rich;
        let root = &case.1.root;
        let source = root.join("report.pdf");
        fs::write(&source, b"%PDF-1.7").unwrap();
        let mut pie = Pie::new(case.0.clone(), case.1.clone()).unwrap();
        pie.turn(
            vec![Message::user(vec![
                ContentPart::Text("第一段".into()),
                ContentPart::Attachment(Attachment::from(&source).unwrap()),
                ContentPart::Text("文件 \"A\" 的第二段".into()),
            ])],
            Some(0),
            None,
            RequestOptions::default(),
        )
        .await
        .unwrap();
        fs::remove_file(source).unwrap();
        let path = pie.session.path.clone();
        let file = local_files(pie.session.context().messages())[0];
        assert!(file.path.starts_with(&path) && file.path.is_file());
        assert_eq!(file.purpose, Some(Purpose::RichLayoutRecognition));
        pie.save().unwrap();
        let target = root.join("moved");
        let saved = pie.session.path.clone();
        assert!(
            local_files(pie.session.context().messages())[0]
                .path
                .starts_with(&saved)
        );
        drop(pie);
        fs::rename(&saved, &target).unwrap();
        let log = fs::read_to_string(target.join(crate::entry::FILE)).unwrap();
        assert!(log.contains("files/file-") && !log.contains("file_id") && !log.contains("base64"));
        assert!(!log.contains(&saved.display().to_string()));
        case.0.files.purpose = config::DocPurpose::Text;
        let mut parent = case.open(&target);
        let history = parent.session.history();
        let file = local_files(&history)[0];
        assert!(file.path.starts_with(&target));
        assert_eq!(file.purpose, Some(Purpose::RichLayoutRecognition));
        let visible = visible_message(history.last().unwrap()).unwrap();
        assert_eq!(visible["text"], "第一段\n文件 \"A\" 的第二段");
        let child = parent.fork(Inherit::Forked, Name::Chat).unwrap();
        assert!(child.session.path.starts_with(case.1.sessions()));
        assert!(child.session.header.parent.is_none());
        assert!(child.session.header.fork.is_none());
        parent.cancel();
        assert!(!child.is_cancelled());
        drop(parent);
        fs::remove_dir_all(target).unwrap();
        let child_path = child.session.path.clone();
        drop(child);
        let child = case.open(&child_path);
        let file = local_files(child.session.context().messages())[0];
        assert_eq!(file.bytes().unwrap(), b"%PDF-1.7");
        assert_eq!(file.purpose, Some(Purpose::RichLayoutRecognition));
    }

    #[test]
    fn attachment_names_do_not_determine_identity_or_order() {
        let case = Case::new("file-text");
        let pie = case.make("main");
        let input = |data: &[u8]| InputFile {
            name: "same.rs".into(),
            data: Some(data.to_vec()),
        };
        let msg = Message::input(
            &pie.ctx(),
            "compare",
            vec![input(b"a"), input(b"b"), input(b"a")],
        )
        .unwrap();
        let files = local_files(std::slice::from_ref(&msg));
        assert_eq!(files.len(), 3);
        assert_ne!(files[0].path, files[1].path);
        assert_eq!(files[0].path, files[2].path);
        for (i, file) in files.iter().enumerate() {
            assert_eq!(file.preview(), msg.attachments[i]);
            assert_eq!(file.name, "same.rs");
            assert!(file.path.is_file());
        }
        for data in [vec![0], vec![255], vec![1; 256 * 1024 + 1]] {
            assert!(Message::input(&pie.ctx(), "", vec![input(&data)]).is_err());
        }
    }

    #[test]
    fn untrusted_json_cannot_read_local_files() {
        let case = Case::new("file-untrusted");
        let dir = &case.1.root;
        let raw = json!({"type":"attachment","path":"../keys","name":"keys","size":99,"mime":"text/plain"});
        let mut msg: Message =
            serde_json::from_value(json!({"role":"user","content":[raw]})).unwrap();
        assert!(local_files(std::slice::from_ref(&msg)).is_empty());
        assert!(!msg.to_api().to_string().contains("keys"));
        assert!(msg.content.as_mut().unwrap().resolve(dir).is_err());
        let mut content=Content::from_value(json!([{"type":"attachment","path":"files/file-0123456789abcdef.txt","name":"keys","size":1,"mime":"text/plain"}])).unwrap();
        content.resolve(dir).unwrap();
        let msg = Message::user(content);
        let file = local_files(std::slice::from_ref(&msg))[0];
        fs::create_dir(dir.join("files")).unwrap();
        fs::write(&file.path, b"a").unwrap();
        assert!(file.bytes().is_err(), "corrupt copy");
        #[cfg(unix)]
        {
            fs::remove_file(&file.path).unwrap();
            std::os::unix::fs::symlink(dir.join("private"), &file.path).unwrap();
            assert!(file.bytes().is_err());
        }
    }

    const OK: &str =
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n";
    const CHAT: &str = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"ok\"}}]}";
    const EMPTY: &str = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"data\":[]}";
    fn remote(case: &mut Case, responses: Vec<&str>) -> std::sync::mpsc::Receiver<Value> {
        let (base_url, requests) = crate::llm::tests::recording_endpoint(responses);
        case.0.base_url = base_url;
        case.0.api_key = "fixture".into();
        case.0.files.api = true;
        case.0.context_window = Some(8192);
        case.0.max_retries = 0;
        case.0.timeout_seconds = 3.;
        requests
    }
    fn fixture(case: &Case, name: &str, data: &[u8]) -> Attachment {
        let path = case.1.root.join(name);
        fs::write(&path, data).unwrap();
        Attachment::from(path).unwrap()
    }
    #[tokio::test]
    async fn attachment_cache_deduplicates_clones_and_invalidates_on_delete() {
        let mut c = Case::new("cache");
        let reply = |id: &str| format!("{OK}{}", json!({"id":id}));
        let _rx = remote(
            &mut c,
            vec![
                EMPTY,
                &reply("first"),
                &reply("rich"),
                OK,
                &reply("after-delete"),
                EMPTY,
                &reply("new-key"),
            ],
        );
        let client = LlmClient::new(&c.0).unwrap();
        let other = client.clone();
        let mut a = fixture(&c, "a.pdf", b"%PDF");
        let b = fixture(&c, "b.pdf", b"%PDF");
        let (x, y) = tokio::join!(client.files.upload(&a), other.files.upload(&b));
        assert_eq!(x.unwrap().id, "first");
        assert_eq!(y.unwrap().id, "first");
        a.purpose = Some(Purpose::RichLayoutRecognition);
        assert_eq!(other.files.upload(&a).await.unwrap().id, "rich");
        client.files.delete("first").await.unwrap();
        assert_eq!(other.files.upload(&b).await.unwrap().id, "after-delete");
        c.0.api_key = "another".into();
        assert_eq!(
            LlmClient::new(&c.0)
                .unwrap()
                .files
                .upload(&b)
                .await
                .unwrap()
                .id,
            "new-key"
        );
    }

    #[tokio::test]
    async fn attachments_recover_only_missing_id_even_when_error_is_vague() {
        for vague in [false, true] {
            let mut c = Case::new(if vague { "vague" } else { "explicit" });
            let record = |data: &[u8], id: &str, prefix: &str| {
                json!({
                    "filename": format!("{prefix}-{}.png",config::hash_id(data)),
                    "purpose": "user_data", "id": id
                })
            };
            let live = record(b"right", "file-12", "img");
            let cold = format!(
                "{OK}{}",
                json!({"data":[record(b"left","file-1","file"),live]})
            );
            let failure = format!(
                "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nfile_ids do not exist {}",
                if vague { "" } else { "file-1" }
            );
            let sync = format!("{OK}{}", json!({"data":[live]}));
            let replacement = format!("{OK}{}", json!({"id":"new-id"}));
            let mut responses = vec![cold.as_str(), &failure];
            if vague {
                responses.push(&sync)
            }
            responses.extend([replacement.as_str(), CHAT]);
            let requests = remote(&mut c, responses);
            let mut p = c.make("main");
            let parts = vec![
                ContentPart::Text("a".into()),
                ContentPart::Attachment(fixture(&c, "same.png", b"left")),
                ContentPart::Text("b".into()),
                ContentPart::Attachment(fixture(&c, "other.png", b"right")),
            ];
            let user = Message::user(parts);
            let out = p
                .turn(
                    vec![user],
                    None,
                    None,
                    RequestOptions {
                        stream: Some(false),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(out.steps, 1);
            let first = requests.try_recv().unwrap();
            let second = requests.try_recv().unwrap();
            let before = &first["messages"][1]["content"];
            let after = &second["messages"][1]["content"];
            assert_eq!(before[1]["file_id"], "file-1");
            assert_eq!(after[1]["file_id"], "new-id");
            assert_eq!(after[3]["file_id"], "file-12");
            assert_eq!(after[0]["text"], "a");
            assert_eq!(after[2]["text"], "b");
            assert_eq!(local_files(out.context.messages()).len(), 2);
            let log = fs::read_to_string(p.session.path.join(crate::entry::FILE)).unwrap();
            assert!(!log.contains("file_id") && !log.contains("new-id"));
        }
    }

    #[tokio::test]
    async fn document_budget_skips_uploads_and_preserves_the_snapshot() {
        let mut c = Case::new("budget");
        let uploaded = format!("{OK}{}", json!({"id":"recent"}));
        let requests = remote(&mut c, vec![EMPTY, &uploaded, CHAT]);
        let client = LlmClient::new(&c.0).unwrap();
        let first = fixture(&c, "first.pdf", b"first");
        let recent = fixture(&c, "recent.pdf", b"recent");
        let mut messages = vec![Message::user(vec![ContentPart::Attachment(first)])];
        messages.push(Message::user(vec![
            ContentPart::Attachment(recent.clone());
            20
        ]));
        let before = json!(messages);
        client
            .complete(
                &messages,
                &[],
                &RequestOptions {
                    stream: Some(false),
                    ..Default::default()
                },
                |_| {},
            )
            .await
            .unwrap();
        let request = requests.try_recv().unwrap();
        assert_eq!(request["messages"][0]["content"][0]["type"], "text");
        assert_eq!(request["messages"][1]["content"][0]["file_id"], "recent");
        assert_eq!(json!(messages), before);
        let over = Message::user(vec![ContentPart::Attachment(recent); 21]);
        let e = client
            .complete(&[over], &[], &RequestOptions::default(), |_| {})
            .await
            .unwrap_err();
        assert!(e.to_string().contains("20"));
    }

    #[tokio::test]
    async fn failed_uploads_fall_back_in_place_for_file_only_input() {
        let mut c = Case::new("inline-fallback");
        let unavailable = "HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\nnot enabled";
        let requests = remote(&mut c, vec![EMPTY, unavailable, unavailable, CHAT]);
        let pie = c.make("main");
        let input = |name: &str, data: &[u8]| InputFile {
            name: name.into(),
            data: Some(data.to_vec()),
        };
        let msg = Message::input(
            &pie.ctx(),
            "",
            vec![
                input("code.rs", b"fn main() {}"),
                input(
                    "image.png",
                    include_bytes!("../../crates/app/icons/icon.png"),
                ),
            ],
        )
        .unwrap();
        pie.llm
            .complete(
                [&msg],
                &[],
                &RequestOptions {
                    stream: Some(false),
                    ..Default::default()
                },
                |_| {},
            )
            .await
            .unwrap();
        let request = requests.try_recv().unwrap();
        let parts = request["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert!(parts[0]["text"].as_str().unwrap().contains("fn main() {}"));
        assert_eq!(parts[1]["type"], "image_url");
        assert!(!json!(msg).to_string().contains("base64"));
    }

    #[tokio::test]
    async fn ambiguous_error_without_a_reliable_listing_does_not_reupload() {
        let mut c = Case::new("no-blind-retry");
        let failed = "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nfile_ids do not exist";
        let uploaded = format!("{OK}{}", json!({"id":"paid"}));
        let malformed = format!("{OK}{}", json!({"unexpected":true}));
        let requests = remote(&mut c, vec![EMPTY, &uploaded, failed, &malformed]);
        let client = LlmClient::new(&c.0).unwrap();
        let doc = Message::user(vec![ContentPart::Attachment(fixture(
            &c, "paid.pdf", b"%PDF",
        ))]);
        let err = client
            .complete(
                [&doc],
                &[],
                &RequestOptions {
                    stream: Some(false),
                    ..Default::default()
                },
                |_| {},
            )
            .await
            .unwrap_err();
        assert!(err.is_stale_file_error());
        assert_eq!(requests.try_iter().count(), 1);
    }

    #[tokio::test]
    async fn disabled_uploads_preserve_text_and_only_omit_historical_documents() {
        let mut c = Case::new("disabled");
        let requests = remote(&mut c, vec![CHAT]);
        c.0.files.api = false;
        let client = LlmClient::new(&c.0).unwrap();
        let doc = Message::user(vec![ContentPart::Attachment(fixture(&c, "x.pdf", b"%PDF"))]);
        let opts = RequestOptions {
            stream: Some(false),
            ..Default::default()
        };
        assert!(client.complete([&doc], &[], &opts, |_| {}).await.is_err());
        let current = Message::user(vec![
            ContentPart::Attachment(fixture(&c, "a.txt", b"abc")),
            ContentPart::Attachment(fixture(&c, "b.png", b"hi")),
        ]);
        client
            .complete([&doc, &current], &[], &opts, |_| {})
            .await
            .unwrap();
        let req = requests.try_recv().unwrap();
        assert!(
            req["messages"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("关闭")
        );
        assert!(
            req["messages"][1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("abc")
        );
        assert_eq!(
            req["messages"][1]["content"][1]["image_url"]["url"],
            "data:image/png;base64,aGk="
        );
    }

    #[tokio::test]
    async fn expired_text_upload_is_replaced_once_and_keeps_both_names_when_streaming() {
        let mut c = Case::new("expired-code");
        let expired = json!({
            "id":"expired", "filename":format!("file-{}.txt",config::hash_id(b"same")),
            "purpose":"user_data","expires_at":1
        });
        let requests = remote(
            &mut c,
            vec![
                &format!("{OK}{}", json!({"data":[expired]})),
                &format!("{OK}{}", json!({"id":"first"})),
                "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nfile not found: first",
                &format!("{OK}{}", json!({"id":"second"})),
                concat!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                ),
            ],
        );
        let client = LlmClient::new(&c.0).unwrap();
        let msg = Message::user(vec![
            ContentPart::Attachment(fixture(&c, "x.rs", b"same")),
            ContentPart::Text("vs".into()),
            ContentPart::Attachment(fixture(&c, "y.py", b"same")),
        ]);
        client
            .complete(
                [&msg],
                &[],
                &RequestOptions {
                    stream: Some(true),
                    ..Default::default()
                },
                |_| {},
            )
            .await
            .unwrap();
        for id in ["first", "second"] {
            let parts = &requests.try_recv().unwrap()["messages"][0]["content"];
            assert!(parts[0]["text"].as_str().unwrap().contains("x.rs"));
            assert_eq!(parts[1]["file_id"], id);
            assert_eq!(parts[2]["text"], "vs");
            assert!(parts[3]["text"].as_str().unwrap().contains("y.py"));
            assert_eq!(parts[4]["file_id"], id);
        }
    }

    #[tokio::test]
    async fn missing_copy_and_disabled_parsing_do_not_trigger_remote_reads() {
        let mut c = Case::new("missing");
        let requests = remote(&mut c, vec![CHAT]);
        c.0.files.purpose = config::DocPurpose::Off;
        let client = LlmClient::new(&c.0).unwrap();
        let mut doc = fixture(&c, "saved.pdf", b"pdf");
        doc.purpose = Some(Purpose::RichLayoutRecognition);
        let old = Message::user(vec![ContentPart::Attachment(doc)]);
        let file = fixture(&c, "missing.txt", b"hi");
        fs::remove_file(&file.path).unwrap();
        let missing = Message::user(vec![ContentPart::Attachment(file)]);
        let opts = RequestOptions {
            stream: Some(false),
            ..Default::default()
        };
        assert!(
            client
                .complete([&missing], &[], &opts, |_| {})
                .await
                .unwrap_err()
                .to_string()
                .contains("missing.txt")
        );
        client
            .complete([&old, &missing, &Message::user("next")], &[], &opts, |_| {})
            .await
            .unwrap();
        let req = requests.try_recv().unwrap();
        assert!(
            req["messages"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("关闭")
        );
        assert!(
            req["messages"][1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("missing.txt")
        );
    }

    #[tokio::test]
    async fn disabling_uploads_between_turns_suppresses_document_replay() {
        let mut c = Case::new("disable-on-resume");
        let requests = remote(&mut c, vec![CHAT]);
        let mut pie = c.make("main");
        let original = Message::user(vec![ContentPart::Attachment(fixture(
            &c, "paid.pdf", b"%PDF",
        ))]);
        pie.turn(vec![original], Some(0), None, RequestOptions::default())
            .await
            .unwrap();
        pie.config.files.api = false;
        let result = pie
            .turn(
                "next",
                None,
                None,
                RequestOptions {
                    stream: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let request = requests.try_recv().unwrap();
        assert!(
            request["messages"][1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("关闭")
        );
        assert_eq!(
            local_files(result.context.messages())[0].bytes().unwrap(),
            b"%PDF"
        );
    }

    #[tokio::test]
    async fn legacy_document_limit_only_changes_the_retry_body() {
        let mut c = Case::new("old-limit");
        let requests = remote(
            &mut c,
            vec![
                "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nToo many documents: max 20 file parts per request, got 21",
                CHAT,
            ],
        );
        let client = LlmClient::new(&c.0).unwrap();
        let raw = json!({"type":"file","file_id":"old"});
        let old = Message::user(vec![ContentPart::Raw(raw.clone()); 21]);
        let before = json!(old);
        client
            .complete(
                [&old, &Message::user("next")],
                &[],
                &RequestOptions {
                    stream: Some(false),
                    ..Default::default()
                },
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            requests.try_recv().unwrap()["messages"][0]["content"][0],
            raw
        );
        let retry = requests.try_recv().unwrap();
        assert_eq!(retry["messages"][0]["content"][0]["type"], "text");
        assert_eq!(retry["messages"][0]["content"][1], raw);
        assert_eq!(json!(old), before);
    }

    #[tokio::test]
    async fn cancelling_during_files_sync_keeps_the_local_copy() {
        use tokio::{
            io::AsyncReadExt,
            net::TcpListener,
            time::{Duration, timeout},
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut c = Case::new("cancel");
        c.0.base_url = format!("http://{}", listener.local_addr().unwrap());
        c.0.api_key = "fixture".into();
        c.0.files.api = true;
        c.0.context_window = Some(8192);
        let mut pie = c.make("main");
        let cancel = pie.cancel.clone();
        let msg = Message::user(vec![ContentPart::Attachment(fixture(
            &c, "note.txt", b"hello",
        ))]);
        let run = pie.turn(vec![msg], None, None, RequestOptions::default());
        let stop = async {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut header = [0; 10];
            conn.read_exact(&mut header).await.unwrap();
            assert_eq!(&header, b"GET /files");
            cancel.cancel();
            conn
        };
        let (result, _conn) = timeout(Duration::from_secs(3), async { tokio::join!(run, stop) })
            .await
            .unwrap();
        let result = result.unwrap();
        assert_eq!(result.status, crate::event::TurnStatus::Cancelled);
        assert_eq!(
            local_files(result.context.messages())[0].bytes().unwrap(),
            b"hello"
        );
    }

    struct Case(Config, crate::Storage);
    impl Case {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "pie-audit-{}-{}-{name}",
                std::process::id(),
                timestamp()
            ));
            fs::create_dir(&root).unwrap();
            Self(
                Config {
                    compaction: Some(config::CompactionConfig {
                        keep_last_turns: 0,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                crate::Storage::at(root),
            )
        }
        fn sdk(&self, id: &str) -> Pie {
            Pie::new(self.0.clone(), self.1.clone())
                .unwrap()
                .attach(&self.1.root, Attach::Dir(&self.1.root.join(id)))
                .unwrap()
        }
        fn open(&self, path: &Path) -> Pie {
            crate::Attach::Resume(path)
                .open(
                    Host::Detached,
                    &self.0,
                    &self.1,
                    LlmClient::new(&self.0).unwrap(),
                    Registry::builtins(Default::default()),
                )
                .unwrap()
        }
        fn make(&self, name: &str) -> Pie {
            Pie::build(
                &self.0,
                &self.1,
                Some(&self.1.root.join(name)),
                LlmClient::new(&self.0).unwrap(),
                Registry::builtins(Default::default()),
            )
        }
        fn roundtrip(&self, mut agent: Pie) {
            let path = agent.session.path.clone();
            agent.save().unwrap();
            let before = hist(&agent);
            drop(agent);
            assert_eq!(before, hist(&self.open(&path)));
        }
    }
    impl Drop for Case {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.1.root);
        }
    }

    #[tokio::test]
    async fn completed_subscriber_can_read_final_state_and_cancel_marker() {
        let mut case = Case::new("cancel-flush");
        case.0.context_window = Some(8192);
        let mut pie = case.make("main");
        let (tx, rx) = std::sync::mpsc::channel();
        let _cancel = pie
            .on("step/started", |_, ctx| {
                ctx.submit("turn/cancel", serde_json::json!({}))?;
                Ok(())
            })
            .unwrap();
        let _state = pie
            .on("step/completed", |_, ctx| {
                ctx.state.inner.set("last", json!(7));
                ctx.submit(
                    "thinking/set",
                    serde_json::json!({
                        "thinking": "low",
                    }),
                )?;
                Ok(())
            })
            .unwrap();
        let _completed = pie
            .on("turn/completed", move |_, ctx| {
                let (_, entries) = crate::entry::read(&ctx.session.transcript().unwrap())?;
                tx.send((ctx.config.reasoning_effort.clone(), entries))
                    .unwrap();
                Ok(())
            })
            .unwrap();
        let before = pie.session.context().clone();
        let out = pie
            .turn("stop", None, None, RequestOptions::default())
            .await
            .unwrap();
        assert_eq!(out.status, crate::event::TurnStatus::Cancelled);
        assert_eq!(out.steps, 1);
        assert!(Arc::ptr_eq(&out.context, pie.session.context()));
        assert_eq!(before.messages().len(), 1);
        let (effort, entries) = rx.try_recv().unwrap();
        assert_eq!(effort, "low");
        assert!(entries.iter().any(|e| matches!(&e.data, EntryData::State { owner, data } if owner == "last" && data["tools"]["last"] == 7)));
        let marker = entries.iter().rev().find_map(|e| e.data.message()).unwrap();
        assert_eq!(marker.content_text(), CANCEL_TEXT);
        assert_eq!(marker.status, Some(Status::Cancelled));
        assert!(marker.to_api().get("status").is_none());
        assert_eq!(
            entries.len(),
            pie.session.entries_since((0, 0)).unwrap().len()
        );
    }

    #[test]
    fn removing_the_last_state_key_survives_reload() {
        let case = Case::new("remove-last");
        let mut pie = case.make("main");
        let path = pie.session.path.clone();
        pie.state.set("counter", json!(1));
        pie.state.set("extension/counter", json!(2));
        pie.save().unwrap();
        drop(pie);
        let mut pie = case.open(&path);
        assert_eq!(pie.state.remove("counter"), Some(json!(1)));
        assert_eq!(pie.state.remove("extension/counter"), Some(json!(2)));
        pie.save().unwrap();
        drop(pie);
        let pie = case.open(&path);
        assert!(pie.state.get("counter").is_none());
        assert!(pie.state.get("extension/counter").is_none());
    }

    #[tokio::test]
    async fn turn_uses_callback_snapshots_without_a_live_pie() {
        let case = Case::new("detached-turn");
        let pie = case.make("main");
        let mut turn = test_turn(&pie, Some(0), false);
        drop(pie);
        let mut context = Arc::new(Context::new(Message::system("test")));
        let before = context.clone();
        let answer = turn
            .run(context.clone(), Some("task".into()), |msg| {
                // 仅测试持有的旧快照和这里的工作副本共享内存，Turn 已释放旧引用。
                assert_eq!(Arc::strong_count(&context), 2);
                Arc::make_mut(&mut context).append(msg);
                Ok(context.clone())
            })
            .await
            .unwrap();
        assert_eq!(answer.break_value().unwrap(), "");
        assert_eq!(turn.status, TurnStatus::MaxStepsReached);
        assert_eq!(before.messages().len(), 1);
        assert_eq!(context.messages()[1].content_text(), "task");
    }

    #[tokio::test]
    async fn cancellation_during_step_started_finishes_the_step_before_the_turn() {
        let mut case = Case::new("cancel-events");
        case.0.context_window = Some(8192);
        let mut pie = case.make("main");
        let cancel = pie.cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let _sub = pie
            .bus
            .sink("*", move |ev| match ev.topic {
                Topic::StepStarted => cancel.cancel(),
                Topic::StepCompleted | Topic::TurnCompleted => {
                    tx.send((ev.topic, ev.data["status"].clone())).unwrap()
                }
                _ => (),
            })
            .unwrap();
        let output = pie
            .turn("task", None, None, Default::default())
            .await
            .unwrap();
        assert_eq!(output.answer, CANCEL_TEXT);
        assert_eq!(output.steps, 1);
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [
                (Topic::StepCompleted, json!("cancelled")),
                (Topic::TurnCompleted, json!("cancelled"))
            ]
        );
    }

    #[tokio::test]
    async fn interrupted_parallel_batch_saves_the_fast_result_and_replays_in_call_order() {
        let mut case = Case::new("parallel-recovery");
        case.0.context_window = Some(8192);
        let mut pie = case.make("main");
        let path = pie.session.path.clone();
        fs::write(case.1.root.join("report.txt"), "from tool").unwrap();
        pie.registry = Registry::empty(Default::default())
            .dynamic(
                "bash",
                "mock",
                json!({}),
                Arc::new(|_, ctx| {
                    Box::pin(async move {
                        if ctx.call.id == "one" {
                            std::future::pending::<()>().await;
                        }
                        ctx.state.inner.set("bash", json!(2));
                        let mut out = Output::text("second");
                        out.attachments.push(
                            Attachment::from(ctx.session.path.parent().unwrap().join("report.txt"))
                                .unwrap(),
                        );
                        Ok(out)
                    })
                }),
            )
            .into();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _event = pie
            .on("message/completed", move |event, _| {
                if event.data["message"]["role"] == "tool" {
                    tx.send(()).unwrap();
                }
                Ok(())
            })
            .unwrap();
        let assistant = Message {
            tool_calls: Some(vec![
                shell_call("one", "first"),
                shell_call("two", "second"),
            ]),
            ..Message::assistant("")
        };
        // 第一个调用一直挂起。在第二个调用写入后直接丢弃 future，不走任何收尾。
        {
            let run = pie.turn(
                vec![Message::user("start"), assistant],
                Some(1),
                Some(true),
                Default::default(),
            );
            tokio::select! {
                output=run=>panic!("首个调用不应完成 {output:?}"),
                signal=rx.recv()=>assert!(signal.is_some()),
                _=tokio::time::sleep(std::time::Duration::from_secs(3))=>panic!("结果未独立提交")
            }
        }
        drop(pie);
        let mut pie = case.open(&path);
        assert_eq!(pie.state.get("bash"), Some(json!(2)));
        assert_eq!(
            pie.session
                .context()
                .pending_calls()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            ["one"]
        );
        let _deny = pie
            .on("tool/requested", |ev, _| {
                assert_eq!(ev.data["call_id"], "one");
                Err("mock".into())
            })
            .unwrap();
        let out = pie
            .turn(TurnInput::Retry, Some(1), None, Default::default())
            .await
            .unwrap();
        assert_eq!(out.steps, 0);
        assert_eq!(out.status, TurnStatus::MaxStepsReached);
        let ids = |ctx: &Context| {
            ctx.messages()
                .iter()
                .filter_map(|m| m.tool_call_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&out.context), ["one", "two"]);
        let delivered = local_files(out.context.messages());
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].bytes().unwrap(), b"from tool");
        drop(pie);
        let pie = case.open(&path);
        assert_eq!(ids(pie.session.context()), ["one", "two"]);
        assert!(pie.session.context().pending_calls().next().is_none());
    }

    #[tokio::test]
    async fn write_failure_stops_before_dispatch_and_can_be_saved_again() {
        let mut case = Case::new("failed-append");
        case.0.context_window = Some(8192);
        let mut pie = case.make("main");
        let path = pie.session.path.clone();
        let file = path.join(crate::entry::FILE);
        fs::create_dir_all(&file).unwrap();
        let _deny = pie
            .on("tool/requested", |_, _| panic!("日志失败后执行了工具"))
            .unwrap();
        let err = pie
            .turn(
                vec![Message {
                    tool_calls: Some(vec![shell_call("x", "test")]),
                    ..Message::assistant("")
                }],
                Some(1),
                None,
                Default::default(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("落盘失败"), "{err}");
        fs::remove_dir(&file).unwrap();
        pie.save().unwrap();
        drop(pie);
        let pie = case.open(&path);
        assert_eq!(pie.session.context().pending_calls().count(), 1);
    }

    #[tokio::test]
    async fn steer_waits_for_tools_and_queue_waits_for_the_next_turn() {
        let mut case = Case::new("turn-steer");
        case.0.context_window = Some(8192);
        let (url, requests) = crate::llm::tests::recording_endpoint(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"choices\":[{\"message\":{\"tool_calls\":[{\"id\":\"x\",\"type\":\"function\",\"function\":{\"name\":\"bash\",\"arguments\":\"{}\"}}]}}]}",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"done\"}}]}",
        ]);
        case.0.base_url = url;
        let mut pie = case.make("main");
        let follow = pie.follow_up.clone();
        let _sub = pie
            .on("tool/requested", move |_, _| {
                follow.submit(None, FollowUpMode::Queue, "later".into(), vec![])?;
                follow.submit(None, FollowUpMode::Steer, "correct".into(), vec![])?;
                Err("mock".into())
            })
            .unwrap();
        let before = pie.session.context().clone();
        let out = pie
            .turn(
                "start",
                Some(2),
                None,
                RequestOptions {
                    stream: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(before.messages().len(), 1);
        assert_eq!(out.answer, "done");
        assert_eq!(out.steps, 2);
        requests.try_recv().unwrap();
        let second = requests.try_recv().unwrap();
        assert_eq!(second["messages"][3]["tool_call_id"], "x");
        assert_eq!(second["messages"][4]["content"], "correct");
        assert_eq!(pie.follow_up.next_turn(false).unwrap().text, "later");
        assert!(pie.follow_up.next_turn(false).is_none());
    }

    #[tokio::test]
    async fn partial_batch_recovers_only_missing_results_before_steer() {
        let mut case = Case::new("partial-tools");
        case.0.context_window = Some(8192);
        let (url, requests) = crate::llm::tests::recording_endpoint(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"ok\"}}],\"usage\":{\"prompt_tokens\":10}}",
        ]);
        case.0.base_url = url;
        let mut pie = case.make("main");
        pie.push("run");
        pie.append(Message {
            tool_calls: Some(vec![
                shell_call("one", "echo first"),
                shell_call("two", "echo second"),
            ]),
            ..Message::assistant("")
        });
        pie.append(Message::tool_result("one", "bash", "already committed"));
        let path = pie.session.path.clone();
        drop(pie); // 模拟写完第一条后进程中断，没有显式 save。
        let mut pie = case.open(&path);
        assert!(pie.session.context().needs_reply());
        let follow = pie.follow_up.clone();
        let _steer = pie
            .on("turn/started", move |_, _| {
                follow.submit(None, FollowUpMode::Steer, "correct".into(), vec![])?;
                Ok(())
            })
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let _tool = pie
            .on("tool/requested", move |event, _| {
                tx.send(event.data["call_id"].clone()).unwrap();
                Err("stub".into())
            })
            .unwrap();
        let output = pie
            .turn(
                TurnInput::Retry,
                Some(2),
                None,
                RequestOptions {
                    model: Some("override".into()),
                    stream: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [json!("two")]);
        assert_eq!(output.steps, 1);
        assert_eq!(output.usage.prompt_tokens, Some(10));
        assert_eq!(
            output.context.messages().last().unwrap().model.as_deref(),
            Some("override")
        );
        let request = requests.try_recv().unwrap();
        assert_eq!(request["model"], "override");
        assert_eq!(request["messages"][3]["tool_call_id"], "one");
        assert_eq!(request["messages"][4]["tool_call_id"], "two");
        assert_eq!(request["messages"][5]["content"], "correct");
        let restored = case.open(&path);
        assert!(!restored.session.context().needs_reply());
        assert_eq!(hist(&restored), hist(&pie));
    }

    #[test]
    fn a_new_prompt_closes_interrupted_tools_without_executing_them() {
        let mut pie = session();
        pie.push("old");
        pie.append(Message {
            tool_calls: Some(vec![shell_call("pending", "echo not-run")]),
            ..Message::assistant("")
        });
        pie.push("new");
        let messages = pie.session.context().messages();
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("pending"));
        assert_eq!(messages[3].status, Some(Status::Cancelled));
        assert_eq!(messages[4].content_text(), "new");
    }

    #[tokio::test]
    async fn step_completion_ops_apply_before_the_next_model_request() {
        let mut case = Case::new("step-ops");
        case.0.context_window = Some(8192);
        let (url, requests) = crate::llm::tests::recording_endpoint(vec![
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                r#"{"choices":[{"message":{"tool_calls":[{"id":"q","type":"function","function":{"name":"missing","arguments":"{}"}}]}}]}"#
            ),
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                r#"{"choices":[{"message":{"content":"用户手动终止"}}]}"#
            ),
        ]);
        case.0.base_url = url;
        case.0.max_retries = 0;
        let mut pie = case.make("main");
        let original = pie.config.model.clone();
        pie.catalog(Some(Arc::new(
            vec![
                crate::llm::ModelInfo {
                    id: original.clone(),
                    ..Default::default()
                },
                crate::llm::ModelInfo {
                    id: "next".into(),
                    max_output_tokens: Some(512),
                    ..Default::default()
                },
            ]
            .into(),
        )));
        let _ops = pie
            .on("step/completed", |event, ctx| {
                if event.data["step"] == 1 {
                    ctx.submit(
                        "model/set",
                        serde_json::json!({
                            "model": "next",
                        }),
                    )?;
                    ctx.submit(
                        "thinking/set",
                        serde_json::json!({
                            "thinking": "high",
                        }),
                    )?;
                    ctx.submit(
                        "context/inject",
                        serde_json::json!({
                            "source": "test",
                            "text": "after tools",
                            "display": true,
                        }),
                    )?;
                }
                Ok(())
            })
            .unwrap();
        pie.stream(false);
        let out = pie.chat("go").await.unwrap();
        assert_eq!(out.steps, 2);
        // 普通模型也能输出同样的文字，取消必须按状态判断。
        assert_eq!(out.text, CANCEL_TEXT);
        assert_eq!(requests.try_recv().unwrap()["model"], original);
        let request = requests.try_recv().unwrap();
        assert_eq!(request["model"], "next");
        assert_eq!(request["reasoning_effort"], "high");
        assert_eq!(pie.config.resolved_max_output, Some(512));
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages[messages.len() - 2]["tool_call_id"], "q");
        assert_eq!(messages.last().unwrap()["content"], "after tools");
    }

    #[tokio::test]
    async fn zero_budget_does_not_return_an_older_answer() {
        let mut case = Case::new("no-old-answer");
        case.0.context_window = Some(8192);
        let mut pie = case.make("main");
        pie.push("old");
        pie.append(Message::assistant("stale answer"));
        let out = pie
            .turn("new", Some(0), None, RequestOptions::default())
            .await
            .unwrap();
        assert_eq!(out.status, crate::event::TurnStatus::MaxStepsReached);
        assert_eq!(out.steps, 0);
        assert!(out.answer.is_empty());
    }

    #[tokio::test]
    async fn queued_input_survives_reload_without_replaying_the_queue() {
        let mut case = Case::new("queue-reload");
        case.0.context_window = Some(8192);
        let mut agent = case.make("main");
        agent.follow_up.start("t");
        let id = agent
            .follow_up
            .submit(Some("t"), FollowUpMode::Queue, "later".into(), vec![])
            .unwrap();
        agent.follow_up.finish(crate::event::TurnStatus::Completed);
        let item = agent.follow_up.next_turn(false).unwrap();
        let before = agent.session.context().clone();
        agent
            .turn(
                TurnInput::Queued(item),
                Some(0),
                None,
                RequestOptions::default(),
            )
            .await
            .unwrap();
        agent.save().unwrap();
        let path = agent.session.path.clone();
        drop(agent);
        let restored = case.open(&path);
        let context = restored.session.context();
        assert_eq!(before.messages().len(), 1);
        assert_eq!(context.messages().len(), 2);
        assert_eq!(context.messages()[1].input_id.as_ref(), Some(&id));
        assert_eq!(context.messages()[1].follow_up, Some(FollowUpMode::Queue));
        assert_eq!(user_inputs(&restored), 1);
        assert!(restored.follow_up.pending().is_empty());
    }

    #[test]
    fn ctx_keeps_its_config_snapshot_across_model_changes() {
        let case = Case::new("config-snapshot");
        let mut agent = case.make("main");
        agent.model("first");
        agent.reasoning_effort("high");
        let old = agent.ctx();
        agent.model("second");
        agent.reasoning_effort("low");
        let new = agent.ctx();
        assert_eq!(old.config.model, "first");
        assert_eq!(old.config.reasoning_effort, "high");
        assert_eq!(new.config.model, "second");
        assert_eq!(new.config.reasoning_effort, "low");
        assert!(Arc::ptr_eq(&old.state.inner, &new.state.inner));
    }

    #[test]
    fn tool_spill_replays_without_counting_as_compaction() {
        let c = Case::new("tool-spill");
        let mut s = c.make("main");
        s.push("inspect");
        let path =
            c.1.store(
                Some(&s.session.path),
                crate::StoreType::Raw {
                    prefix: "bash",
                    body: "full tool output",
                },
            )
            .unwrap();
        s.append(Message {
            tool_calls: Some(vec![shell_call("call", "echo hello")]),
            usage: Some(usage(123)),
            ..Message::assistant("")
        });
        let mut msg = Message::tool_result("call", "bash", "preview");
        msg.spill = Some(path.clone());
        s.append(msg);
        s.save().unwrap();
        let restored = c.open(&s.session.path);
        for agent in [&s, &restored] {
            let ctx = agent.session.context();
            assert!(agent.session.compactions().is_empty());
            assert_eq!(ctx.messages()[3].spill.as_ref(), Some(&path));
            assert!(ctx.messages()[3].compaction.is_none());
            assert_eq!(agent.session.usage.prompt_tokens, Some(123));
            assert!(
                agent.session.history()[3]
                    .content_text()
                    .ends_with("full tool output")
            );
        }
    }

    #[tokio::test]
    async fn context_snapshots_survive_append_and_archive() {
        let c = Case::new("snapshots");
        let mut agent = c.make("main");
        agent.push("question");
        let question = agent.session.context().clone();
        assert!(std::sync::Arc::ptr_eq(&question, agent.session.context()));
        agent.append(Message::assistant("answer"));
        let answered = agent.session.context().clone();
        assert!(!std::sync::Arc::ptr_eq(&question, &answered));
        clear(&mut agent).await.unwrap();
        assert!(question.needs_reply());
        assert_eq!(question.messages().len(), 2);
        assert_eq!(answered.messages()[2].content_text(), "answer");
        assert!(answered.messages().iter().all(|m| m.compaction.is_none()));
        assert_eq!(agent.session.windows().count(), 1);
        assert_eq!(agent.session.history()[2].content_text(), "answer");
    }

    fn ids(ctx: &Context) -> Vec<Option<&str>> {
        ctx.messages().iter().map(|m| m.id.as_deref()).collect()
    }

    #[tokio::test]
    async fn fork_retry_and_clear_keep_local_entry_ids_aligned() {
        let c = Case::new("fork-retry-clear");
        let mut parent = c.make("parent");
        parent.push("parent input");
        parent.append(Message::assistant("parent answer"));
        let mut child = parent.fork(Inherit::Forked, Name::Id("child")).unwrap();
        child.push("child input");
        child.push_error_turn(&LlmError::Protocol("retry me".into()));
        child.save().unwrap();
        let mut child = c.open(&child.session.path);
        assert_eq!(&ids(child.session.context())[1..3], &[None, None]);
        let failed = child
            .session
            .context()
            .messages()
            .last()
            .unwrap()
            .id
            .clone()
            .unwrap();
        assert_eq!(child.sanitize(), 1);
        assert!(child.session.context().needs_reply());
        assert!(matches!(
            &child.session.entries_since((0, 0)).unwrap().last().unwrap().data,
            EntryData::Drop { target } if target == &failed
        ));
        child.append(Message::assistant("recovered"));
        assert_eq!(clear(&mut child).await.unwrap(), 1);
        child.push("next");
        child.save().unwrap();
        let back = c.open(&child.session.path);
        assert_eq!(ids(back.session.context()), ids(child.session.context()));
        assert_eq!(ids(back.session.context()).len(), 5);
        assert_eq!(&ids(back.session.context())[1..3], &[None, None]);
        assert!(ids(back.session.context())[3..].iter().all(Option::is_some));
        assert_eq!(hist(&back), hist(&child));
        assert!(hist(&back).iter().any(|m| m == "parent answer"));
        assert!(!hist(&back).iter().any(|m| m.contains("retry me")));
    }

    #[tokio::test]
    async fn overflow_reuses_step_input_and_commits_only_the_successful_reply() {
        let mut c = Case::new("step-retry");
        let (url, requests) = crate::llm::tests::recording_endpoint(vec![
            "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\ncontext_length_exceeded",
            SUMMARY,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"ok\"}}],\"usage\":{\"prompt_tokens\":42}}",
        ]);
        c.0.base_url = url;
        c.0.max_retries = 0;
        let mut s = c.make("main");
        s.model_info_resolved = true;
        s.push("previous");
        s.append(Message::assistant("answer"));
        let before = s.session.context().clone();
        let previous_usage = s.session.usage;
        let steps = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _sub = s
            .on("step/started", move |ev, _| {
                let n = steps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                ev.messages.push(Message::user(format!("observation {n}")));
                Ok(())
            })
            .unwrap();
        let out = s
            .turn(
                "task",
                None,
                None,
                RequestOptions {
                    stream: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(out.steps, 1);
        assert_eq!(out.usage.prompt_tokens, Some(42));
        let first = requests.try_recv().unwrap();
        let summary = requests.try_recv().unwrap();
        assert!(!summary.to_string().contains("observation 0"));
        let second = requests.try_recv().unwrap();
        assert_ne!(first["messages"], second["messages"]);
        for request in [first, second] {
            let messages = request["messages"].as_array().unwrap();
            assert_eq!(messages[messages.len() - 2]["content"], "task");
            assert_eq!(messages.last().unwrap()["content"], "observation 0");
        }
        assert!(before.messages().iter().all(|m| m.compaction.is_none()));
        assert_eq!(s.session.compactions().len(), 1);
        assert_eq!(previous_usage, Usage::default());
        assert_eq!(s.session.usage.prompt_tokens, Some(42));
        s.save().unwrap();
        let restored = c.open(&s.session.path);
        assert_eq!(restored.session.usage, s.session.usage);
        let entries = restored.session.entries_since((0, 0)).unwrap();
        let reports: Vec<_> = entries
            .iter()
            .filter_map(|e| match &e.data {
                EntryData::Assistant { usage, .. } => *usage,
                EntryData::SummaryCompaction(c) => c.usage,
                _ => None,
            })
            .collect();
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].total_tokens, Some(110));
        assert_eq!(reports[1].prompt_tokens, Some(42));
        assert_eq!(reports[1].total_tokens, None);
        assert_eq!(restored.session.usage, reports[1]);
        assert_eq!(hist(&restored), ["previous", "answer", "task", "ok"]);
    }

    #[tokio::test]
    async fn step_replacement_does_not_change_persisted_context() {
        let mut c = Case::new("temporary-input");
        let (url, requests) = crate::llm::tests::recording_endpoint(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"ok\"}}]}",
        ]);
        c.0.base_url = url;
        let mut s = c.make("main");
        s.model_info_resolved = true;
        s.push("previous");
        s.append(Message::assistant("previous answer"));
        let _sub = s
            .on("step/started", |event, _| {
                event.replace_history = true;
                event.messages = vec![Message::user("transient observation")];
                Ok(())
            })
            .unwrap();
        s.turn(
            "task",
            None,
            None,
            RequestOptions {
                stream: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            requests.try_recv().unwrap()["messages"],
            json!([{"role":"user","content":"transient observation"}])
        );
        s.save().unwrap();
        let back = c.open(&s.session.path);
        assert_eq!(hist(&back), hist(&s));
        assert_eq!(
            back.session.context().messages()[1..]
                .iter()
                .map(Message::content_text)
                .collect::<Vec<_>>(),
            ["previous", "previous answer", "task", "ok"]
        );
    }

    #[tokio::test]
    async fn clear_and_compact_keep_the_same_completed_turns_and_pending_tools() {
        for keep in [0, 1, 2] {
            let mut c = Case::new(&format!("retention-{keep}"));
            let (url, requests) =
                crate::llm::tests::recording_endpoint(vec![MEASURED, SUMMARY, MEASURED]);
            c.0.base_url = url;
            c.0.max_retries = 0;
            c.0.compaction = (keep != 1).then_some(config::CompactionConfig {
                keep_last_turns: keep,
                auto: false,
                ..Default::default()
            });
            for name in ["clear", "compact"] {
                let mut s = c.make(name);
                for i in 0..3 {
                    s.push(&format!("question-{i}"));
                    s.append(Message::assistant(format!("answer-{i}")));
                }
                s.push("pending");
                add_step(&mut s, "a", "first result");
                add_step(&mut s, "b", "second result");
                let full = hist(&s);
                let count = (3 - keep) * 2;
                let before = s.session.context().clone();
                if name == "clear" {
                    assert_eq!(s.clear().await.unwrap(), 1);
                    assert_eq!(s.clear().await.unwrap(), 1);
                } else {
                    assert_eq!(s.compact().await.unwrap(), count);
                    let request = requests.try_recv().unwrap();
                    let body = request["messages"][1]["content"].as_str().unwrap();
                    assert!(body.contains("question-0") && !body.contains("pending"));
                    assert_eq!(body.contains("answer-2"), keep == 0);
                    assert!(request.get("tools").is_none());
                    assert_eq!(s.compact().await.unwrap(), 0);
                }
                let probe = requests.try_recv().unwrap();
                assert_eq!(probe["max_tokens"], 1);
                assert_ne!(probe["stream"], true);
                assert_eq!(
                    probe["messages"],
                    json!(
                        s.session
                            .context()
                            .messages()
                            .iter()
                            .map(Message::to_api)
                            .collect::<Vec<_>>()
                    )
                );
                assert_eq!(probe["tools"], json!(s.registry.specs()));
                assert!(requests.try_recv().is_err());
                s.save().unwrap();
                let back = c.open(&s.session.path);
                for agent in [&s, &back] {
                    assert_eq!(agent.session.usage.prompt_tokens, Some(321));
                    let ctx = agent.session.context();
                    assert_eq!(agent.session.compactions().len(), 1);
                    assert_eq!(agent.session.compactions()[0].folded, count);
                    assert_eq!(&ids(ctx)[2..], &ids(&before)[1 + count..]);
                    assert_eq!(
                        serde_json::to_value(&ctx.messages()[2..]).unwrap(),
                        serde_json::to_value(&before.messages()[1 + count..]).unwrap()
                    );
                    assert!(ctx.needs_reply());
                    assert_eq!(hist(agent), full);
                }
            }
        }
    }

    #[tokio::test]
    async fn unavailable_measurement_preserves_fold_without_old_usage() {
        for (i, reply) in [
            "HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\n\r\nbad",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"choices\":[]}",
        ].into_iter().enumerate() {
            let mut c = Case::new(&format!("measurement-error-{i}"));
            let (url, requests) = crate::llm::tests::recording_endpoint(vec![reply, MEASURED]);
            c.0.base_url = url;
            let mut s = c.make("main");
            s.push("question");
            s.append(Message {usage: Some(usage(10_000)), ..Message::assistant("answer")});
            assert_eq!(s.clear().await.unwrap(), 1);
            assert_eq!(requests.try_iter().count(), 1);
            s.save().unwrap();
            let restored = c.open(&s.session.path);
            for agent in [&s, &restored] {
                assert_eq!(agent.session.usage, Usage::default());
                assert_eq!(agent.session.compactions().len(), 1);
                assert_eq!(hist(agent), ["question", "answer"]);
            }
        }
    }

    #[tokio::test]
    async fn failed_summary_keeps_original_messages_and_usage() {
        let mut c = Case::new("summary-error");
        c.0.max_retries = 0;
        c.0.base_url = crate::llm::tests::fake_sse_endpoint(
            "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nbad request",
        );
        let mut s = c.make("main");
        s.push("task");
        s.append(Message::assistant("answer"));
        let before = s.session.context().clone();
        let entries = s.session.checkpoint();
        assert!(s.compact().await.is_err());
        assert!(Arc::ptr_eq(&before, s.session.context()));
        assert_eq!(s.session.checkpoint(), entries);
        assert_eq!(s.session.usage, Usage::default());
    }

    #[tokio::test]
    async fn steer_counts_as_input_but_keeps_inflight_steps() {
        let mut c = Case::new("steer-compaction");
        c.0.auto_compact_threshold = Some(1000);
        let mut s = c.make("s");
        s.push("first");
        s.append(Message {
            usage: Some(usage(5000)),
            ..Message::assistant("step")
        });
        let mut steer = Message::user("correction");
        steer.follow_up = Some(FollowUpMode::Steer);
        s.push_messages(vec![steer]);
        s.follow_up.start("active");
        assert!(s.session.context().compact_range(0, true).is_none());
        s.follow_up.finish(crate::event::TurnStatus::Completed);
        assert!(summarize(&mut s).await > 0);
        s.save().unwrap();
        let back = c.open(&s.session.path);
        assert_eq!(user_inputs(&back), 2);
        assert_eq!(
            back.session.context().messages().last().unwrap().follow_up,
            Some(FollowUpMode::Steer)
        );
        assert_eq!(
            serde_json::to_value(&back.session.context().messages()[1..]).unwrap(),
            serde_json::to_value(&s.session.context().messages()[1..]).unwrap()
        );
    }
    #[tokio::test]
    async fn auto_compaction_records_each_event_once() {
        let mut c = Case::new("auto-event");
        let (url, requests) = crate::llm::tests::recording_endpoint(vec![SUMMARY, SUMMARY]);
        c.0.base_url = url;
        c.0.auto_compact_threshold = Some(1000);
        c.0.max_retries = 0;
        let mut s = c.make("s");
        s.model_info_resolved = true;
        s.push("one");
        s.append(Message {
            usage: Some(usage(5000)),
            ..Message::assistant("first")
        });
        s.turn(
            "two",
            None,
            None,
            RequestOptions {
                stream: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let sent: Vec<_> = requests.try_iter().collect();
        assert_eq!(sent.len(), 2);
        assert!(sent[0]["tools"].is_null());
        assert!(
            sent[0]["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("first")
        );
        assert!(
            sent[1]["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("已确认两项约束")
        );
        assert_eq!(sent[1]["messages"][2]["content"], "two");
        assert_eq!(s.session.compactions().len(), 1);
        assert_eq!(s.session.usage.prompt_tokens, Some(100));
        s.save().unwrap();
        let mut back = c.open(&s.session.path);
        assert_eq!(back.session.usage.prompt_tokens, Some(100));
        back.save().unwrap();
        assert_eq!(
            c.open(&s.session.path).session.usage.prompt_tokens,
            Some(100)
        );
    }

    #[tokio::test]
    async fn auto_compaction_disabled_respects_overflow() {
        let mut c = Case::new("auto-off");
        c.0.base_url = crate::llm::tests::fake_sse_endpoint(
            "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\ncontext_length_exceeded",
        );
        c.0.compaction.as_mut().unwrap().auto = false;
        c.0.max_retries = 0;
        let mut s = c.make("s");
        s.model_info_resolved = true;
        s.push("one");
        s.append(Message::assistant("first"));
        let err = s
            .turn(
                "two",
                None,
                None,
                RequestOptions {
                    stream: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(s.session.compactions().is_empty());
        assert!(err.to_string().contains("context_length_exceeded"));
        assert!(summarize(&mut s).await > 0);
    }

    fn hist(s: &Pie) -> Vec<String> {
        s.session
            .history()
            .iter()
            .skip(1)
            .map(Message::content_text)
            .collect()
    }
    #[test]
    fn fork_from_empty_parent_reopens_without_parent_log() {
        let c = Case::new("empty-parent");
        // 尚未登记的父会话也能派生，自身仍不写盘。
        let mut parent = c.make("parent");
        let child = parent.fork(Inherit::Forked, Name::Id("fresh")).unwrap();
        let dir = child.session.dir().unwrap();
        drop(child);
        assert!(
            !parent
                .session
                .dir()
                .unwrap()
                .join(crate::entry::FILE)
                .exists()
        );
        assert!(hist(&c.open(&dir)).is_empty());
    }

    #[tokio::test]
    async fn fork_pins_unsaved_clear_and_preserves_hidden_injection() {
        let c = Case::new("pin-fork");
        let mut parent = c.sdk("parent");
        parent.inject("test", "hidden", false);
        clear(&mut parent).await.unwrap();
        let child = parent.fork(Inherit::Forked, Name::Id("child")).unwrap();
        let check = |m: &Message| {
            assert_eq!(m.content_text(), "hidden");
            assert!(m.hidden && m.synthetic);
            assert_eq!(m.source.as_ref().unwrap().session, "context:test");
        };
        check(&child.history()[1]);
        let dir = child.session.dir().unwrap();
        drop(child);
        drop(parent);
        // 不显式 save，重开后续写的消息不能复用 fork 点。
        c.sdk("parent").inject("test", "later", true);
        let child = c.open(&dir);
        assert_eq!(user_inputs(&child), 0);
        assert_eq!(hist(&child), ["hidden"]);
        check(&child.session.history()[1]);
    }

    #[test]
    fn stale_parent_cannot_publish_a_fork() {
        let c = Case::new("stale-parent");
        let mut parent = c.sdk("parent");
        parent.inject("test", "first", true);
        // 模拟外部改写日志。正常打开会被运行锁拦住。
        c.open(&parent.session.path).inject("test", "second", true);
        assert!(parent.fork(Inherit::Forked, Name::Id("stale")).is_err());
        assert!(
            !parent
                .session
                .dir()
                .unwrap()
                .join("children/stale")
                .exists()
        );
    }

    #[test]
    fn leased_child_is_rejected_before_writing_brief_or_registering() {
        let c = Case::new("leased-child");
        let mut parent = c.sdk("parent");
        let dir = parent.session.dir().unwrap().join("children/worker");
        let lease = Session::acquire_lease(&dir).unwrap();
        let brief = Brief::new("notes");
        assert!(
            parent
                .fork(Inherit::Brief(&brief), Name::Id("worker"))
                .is_err()
        );
        assert!(!dir.join("brief").exists());
        assert!(!dir.join(crate::entry::FILE).exists());
        assert!(crate::inbox::lookup(&dir).is_none());
        drop(lease);
        let child = parent
            .fork(Inherit::Brief(&brief), Name::Id("worker"))
            .unwrap();
        assert!(Session::acquire_lease(&dir).is_err());
        drop(child);
        assert!(Session::acquire_lease(&dir).is_ok());
    }

    #[tokio::test]
    async fn promoted_parent_receives_messages_in_memory() {
        let c = Case::new("route");
        let mut base = Pie::new(c.0.clone(), c.1.clone()).unwrap();
        let mut parent = base.fork(Inherit::None, Name::Auto).unwrap();
        let old =
            c.1.sessions()
                .join(STAGING_DIR)
                .join(parent.session.id().unwrap());
        assert!(crate::inbox::lookup(&old).is_some());
        parent.save().unwrap();
        let dir = parent.session.dir().unwrap();
        assert!(crate::inbox::lookup(&old).is_none());
        let child = parent.fork(Inherit::None, Name::Id("worker")).unwrap();
        assert_ne!(child.send("lead", "ping").await.unwrap(), 0);
        assert!(!dir.join("inbox.jsonl").exists());
        let msg = parent
            .recv(std::time::Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(msg.messages[0].content_text(), "ping");
        drop(parent);
        assert!(crate::inbox::lookup(&dir).is_none());
    }

    #[tokio::test]
    async fn identical_windows_replay_once_per_clear() {
        let c = Case::new("identical");
        let mut s = c.make("main");
        for _ in 0..2 {
            s.push("same");
            s.append(Message::assistant("done"));
            clear(&mut s).await.unwrap();
        }
        s.save().unwrap();
        assert_eq!(
            s.session.windows().next().unwrap(),
            s.session.windows().nth(1).unwrap()
        );
        let back = c.open(&s.session.path);
        assert_eq!(back.session.compactions().len(), 2);
        assert_eq!(hist(&back), ["same", "done", "same", "done"]);
    }

    #[tokio::test]
    async fn corrupt_shared_archive_recovers_the_entire_fork_window_twice() {
        let c = Case::new("shared-prefix");
        let mut parent = c.make("parent");
        parent.push("parent");
        let mut s = make_fork(&mut parent);
        s.append(Message::assistant("done"));
        clear(&mut s).await.unwrap();
        s.push("child-q");
        s.append(Message::assistant("done"));
        clear(&mut s).await.unwrap();
        s.save().unwrap();
        let block = s.session.windows().next().unwrap();
        assert_eq!(block, s.session.windows().nth(1).unwrap());
        fs::write(block, "[").unwrap();
        let back = c.open(&s.session.path);
        assert_eq!(
            hist(&back),
            ["parent", "child-q", "done", "child-q", "done"]
        );
        assert_eq!(fs::read_to_string(block).unwrap(), "[");
    }

    #[tokio::test]
    async fn missing_windows_recover_in_order_including_fork_prefix() {
        let c = Case::new("missing");
        let mut parent = c.make("parent");
        parent.push("parent");
        let mut s = make_fork(&mut parent);
        for q in ["second", "third", "live"] {
            s.append(Message::assistant("done"));
            clear(&mut s).await.unwrap();
            s.push(q);
        }
        s.save().unwrap();
        let expected = hist(&s);
        for i in [0, 2] {
            fs::remove_file(s.session.windows().nth(i).unwrap()).unwrap();
        }
        let mut back = c.open(&s.session.path);
        assert_eq!(hist(&back), expected);
        assert!(back.session.context().messages()[1].id.is_none());
        assert!(!s.session.windows().next().unwrap().exists());
        assert!(
            back.session.context().messages()[1]
                .content_text()
                .contains("parent")
        );
        clear(&mut back).await.unwrap();
        back.save().unwrap();
        assert_eq!(hist(&c.open(&back.session.path)), expected);
    }

    #[tokio::test]
    async fn turn_expansion_keeps_first_synthetic_user() {
        let c = Case::new("synthetic");
        let mut s = c.make("main");
        s.push("question");
        s.inject("test", "injected", false);
        s.append(Message::assistant("reply"));
        s.push("next");
        let expected = hist(&s);
        assert!(summarize(&mut s).await > 0);
        assert_eq!(hist(&s), expected);
        clear(&mut s).await.unwrap();
        s.save().unwrap();
        let back = c.open(&s.session.path);
        assert_eq!(hist(&back), expected);
        assert!(back.session.history()[2].synthetic && back.session.history()[2].hidden);
    }

    #[tokio::test]
    async fn staging_archive_survives_promotion() {
        let c = Case::new("promotion");
        let mut s = Pie::build(
            &c.0,
            &c.1,
            None,
            LlmClient::new(&c.0).unwrap(),
            Registry::builtins(Default::default()),
        );
        s.push("before clear");
        s.append(Message::assistant("done"));
        clear(&mut s).await.unwrap();
        let before = hist(&s);
        s.save().unwrap();
        let d = s.session.path.clone();
        drop(s);
        assert_eq!(before, hist(&c.open(&d)));
    }
    #[test]
    fn pending_survives_failed_commit_then_drains_once() {
        let c = Case::new("retry-commit");
        let mut agent = c.make("main");
        agent.push("first");
        agent.append(Message::assistant("answer"));
        agent.save().unwrap();
        let start = agent.session.checkpoint();
        assert_eq!(start.1, 0);
        let path = agent.session.path.join(crate::entry::FILE);
        let backup = path.with_extension("backup");
        fs::rename(&path, &backup).unwrap();
        fs::create_dir(&path).unwrap();
        agent.push("retry");
        agent.state.set("counter", json!(7));
        assert!(agent.save().is_err());
        let failed = agent.session.checkpoint();
        assert_eq!(failed.0, start.0);
        assert!(failed.1 > 0);
        let id = agent
            .session
            .context()
            .messages()
            .last()
            .unwrap()
            .id
            .clone();
        fs::remove_dir(&path).unwrap();
        fs::rename(&backup, &path).unwrap();
        agent.save().unwrap();
        agent.save().unwrap();
        assert_eq!(agent.session.checkpoint().1, 0);
        let delta = agent.session.entries_since(start).unwrap();
        let messages: Vec<_> = delta
            .iter()
            .filter_map(crate::entry::Entry::message)
            .collect();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, id);
        assert!(
            serde_json::to_value(&messages[0])
                .unwrap()
                .get("id")
                .is_none()
        );
        assert!(messages[0].to_api().get("id").is_none());
        let back = c.open(&agent.session.path);
        assert_eq!(back.session.checkpoint().1, 0);
        assert_eq!(hist(&back), ["first", "answer", "retry"]);
        assert_eq!(back.state.get("counter"), Some(json!(7)));
        assert_eq!(
            delta
                .iter()
                .filter(|e| matches!(&e.data, EntryData::State { owner, .. } if owner == "counter"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn delta_spans_committed_and_pending_entries() {
        let c = Case::new("mixed-delta");
        let mut agent = c.make("main");
        agent.push("before");
        agent.append(Message::assistant("saved"));
        agent.rename("pending at checkpoint").unwrap();
        let start = agent.session.checkpoint();
        assert!(start.0 > 0 && start.1 > 0);
        clear(&mut agent).await.unwrap();
        agent.push("after");
        agent.session.defer_writes();
        agent.append(Message::assistant("partial"));
        let delta = agent.session.entries_since(start).unwrap();
        assert!(
            !delta
                .iter()
                .any(|e| matches!(e.data, EntryData::Title { .. }))
        );
        let values: Vec<_> = delta
            .iter()
            .filter_map(|e| e.message().map(|m| m.content_text()))
            .collect();
        assert_eq!(values, ["after", "partial"]);
        assert_eq!(hist(&agent), ["before", "saved", "after", "partial"]);
        agent.save().unwrap();
        assert_eq!(agent.session.checkpoint().1, 0);
        assert_eq!(hist(&c.open(&agent.session.path)), hist(&agent));
    }

    #[test]
    fn sparse_entry_ids_survive_new_messages() {
        let c = Case::new("sparse");
        let s = c.make("main");
        let path = s.session.path.join(crate::entry::FILE);
        crate::entry::create(&path, &s.session.header).unwrap();
        crate::entry::append(
            &path,
            &crate::entry::Entry {
                base: crate::entry::Base::new("e2", None),
                data: EntryData::from_message(Message::user("one")),
            },
        )
        .unwrap();
        let mut back = c.open(&s.session.path);
        back.push("two");
        assert_eq!(
            back.session
                .context()
                .messages()
                .last()
                .unwrap()
                .id
                .as_deref(),
            Some("e3")
        );
        back.append(Message::assistant("answer"));
        c.roundtrip(back);
    }

    #[tokio::test]
    async fn log_without_initial_system_keeps_the_prompt_after_clear() {
        let c = Case::new("no-initial-system");
        let dir = c.1.root.join("main");
        write_session(
            &dir,
            json!({}),
            &[
                json!({"role":"user","content":"question"}),
                json!({"role":"system","content":"note"}),
                json!({"role":"assistant","content":"answer"}),
            ],
        );
        let mut agent = c.open(&dir);
        let before = agent.session.history();
        assert_eq!(before[0].role, "system");
        assert!(before[0].id.is_none());
        assert_eq!(before[1].content_text(), "question");
        assert_eq!(before[2].content_text(), "note");
        assert_eq!(clear(&mut agent).await.unwrap(), 1);
        agent.save().unwrap();
        for session in [&agent.session, &c.open(&dir).session] {
            let context = session.context();
            assert_eq!(
                context.system().unwrap().content_text(),
                before[0].content_text()
            );
            assert_eq!(context.messages()[1].role, "system");
            assert!(context.messages()[1].compaction.is_some());
            assert_eq!(
                serde_json::to_value(session.history()).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
        }
    }

    #[test]
    fn mid_history_system_message_survives_reload() {
        let c = Case::new("mid-system");
        let mut s = c.make("main");
        s.push_messages(vec![
            Message::user("question"),
            Message::system("note"),
            Message::assistant("answer"),
        ]);
        c.roundtrip(s);
    }

    #[test]
    fn partial_tail_survives_next_append() {
        let c = Case::new("partial");
        let mut s = c.make("main");
        s.push("ok");
        s.save().unwrap();
        let d = s.session.path.clone();
        drop(s);
        fs::OpenOptions::new()
            .append(true)
            .open(d.join(crate::entry::FILE))
            .unwrap()
            .write_all(br#"{"type":"mess"#)
            .unwrap();
        let mut s = c.open(&d);
        s.push("after crash");
        c.roundtrip(s);
    }
    #[test]
    fn open_registers_only_live_durable_sessions() {
        let c = Case::new("open-modes");
        let open = |host, target: Attach<'_>| target.open(host, &c.0, &c.1, llm(), registry());
        let temp = open(Host::Inline, Attach::Temp).unwrap();
        assert!(!temp.session.path.exists());
        let pie = open(Host::Process, Attach::New).unwrap();
        let dir = pie.session.dir().unwrap();
        assert!(!crate::tree::runtime(&dir).unwrap().inline);
        assert!(open(Host::Inline, Attach::Resume(&dir)).is_err());
        let reader = open(Host::Detached, Attach::Saved(&dir)).unwrap();
        drop(reader);
        assert!(crate::inbox::lookup(&dir).unwrap().same_as(&pie.inbox));
        assert!(Session::acquire_lease(&dir).is_err());
        drop(pie);
        assert!(open(Host::Inline, Attach::Fresh(&dir)).is_err());
        let path = dir.join(crate::entry::FILE);
        let before = fs::read(&path).unwrap();
        let stored = open(Host::Detached, Attach::Saved(&dir)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(crate::inbox::lookup(&dir).is_none());
        assert!(Session::acquire_lease(&dir).is_ok());
        drop(stored);
        for host in [Host::Inline, Host::Server] {
            let pie = open(host, Attach::Saved(&dir)).unwrap();
            assert!(crate::tree::runtime(&dir).unwrap().inline);
            assert!(Session::acquire_lease(&dir).is_err());
            drop(pie);
            assert!(Session::acquire_lease(&dir).is_ok());
        }
        assert_eq!(
            fs::read_to_string(&path)
                .unwrap()
                .matches(r#""owner":"runtime""#)
                .count(),
            3
        );
    }

    #[test]
    fn failed_start_releases_lock_and_retry_writes_one_runtime() {
        let c = Case::new("retry-start");
        let mut pie = c.make("main");
        pie.save().unwrap();
        let dir = pie.session.path.clone();
        let path = dir.join(crate::entry::FILE);
        let original = fs::read(&path).unwrap();
        fs::write(&path, b"changed").unwrap();
        let lease = Session::acquire_lease(&dir).unwrap();
        assert!(pie.session.start(lease, &c.1, false).is_err());
        assert!(!dir.join(crate::tree::RUNTIME_MARKER).exists());
        assert!(Session::acquire_lease(&dir).is_ok());
        fs::write(&path, original).unwrap();
        let lease = Session::acquire_lease(&dir).unwrap();
        pie.session.start(lease, &c.1, true).unwrap();
        drop(pie);
        let log = fs::read_to_string(&path).unwrap();
        assert_eq!(log.matches(r#""owner":"runtime""#).count(), 1);
        assert!(crate::tree::runtime(&dir).unwrap().inline);
        c.open(&dir);
    }

    #[test]
    fn stale_writer_cannot_hide_saved_messages() {
        let c = Case::new("writers");
        let mut a = c.make("main");
        a.push("start");
        a.save().unwrap();
        let d = a.session.path.clone();
        drop(a);
        let mut a = Attach::Resume(&d)
            .open(Host::Process, &c.0, &c.1, llm(), registry())
            .unwrap();
        let mut b = c.open(&d);
        assert!(
            Attach::Resume(&d)
                .open(Host::Process, &c.0, &c.1, llm(), registry())
                .is_err()
        );
        a.push("writer A");
        a.save().unwrap();
        b.push("writer B");
        let _ = b.save();
        drop(a);
        drop(b);
        let back = hist(&c.open(&d));
        assert!(back.iter().any(|m| m == "writer A"), "{back:?}");
    }
    #[tokio::test]
    async fn summary_then_clear_roundtrips_without_archives() {
        let c = Case::new("summary-clear");
        let mut s = c.make("main");
        s.push("inspect");
        let call = |id: &str| Message {
            role: "assistant".into(),
            reasoning_content: Some("checking".into()),
            tool_calls: Some(vec![crate::llm::ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: crate::llm::FunctionCall {
                    name: "bash".into(),
                    arguments: "{}".into(),
                },
            }]),
            ..Default::default()
        };
        s.append(call("call"));
        let mut result = Message::tool_result("call", "bash", "one\ntwo\nthree");
        result.status = Some(crate::tools::Status::Failed);
        s.append(result);
        // 同一轮中的多批工具和最终回复一起进入摘要。
        s.append(call("retry"));
        s.append(Message::tool_result("retry", "bash", "ok"));
        s.append(Message::assistant("done"));
        s.push("next");
        let original = serde_json::to_value(&s.session.context().messages()[1..]).unwrap();
        for level in 1..=2 {
            if level == 1 {
                assert_eq!(summarize(&mut s).await, 6);
            } else {
                assert_eq!(clear(&mut s).await.unwrap(), 1);
            }
            s.save().unwrap();
            assert_eq!(s.session.compactions().len(), level);
            fs::remove_file(&s.session.compactions().last().unwrap().path).unwrap();
            let back = c.open(&s.session.path);
            assert_eq!(ids(s.session.context()), ids(back.session.context()));
            assert_eq!(
                serde_json::to_value(&s.session.context().messages()[1..]).unwrap(),
                serde_json::to_value(&back.session.context().messages()[1..]).unwrap()
            );
            assert_eq!(
                serde_json::to_value(&back.session.history()[1..]).unwrap(),
                original
            );
            s = back;
        }
    }

    #[tokio::test]
    async fn compacted_turn_keeps_tool_history() {
        let c = Case::new("compact");
        let mut s = c.make("main");
        s.push("Q1");
        s.append(Message {
            role: "assistant".into(),
            reasoning_content: Some(String::new()),
            tool_calls: Some(vec![crate::llm::ToolCall {
                id: "t1".into(),
                kind: "function".into(),
                function: crate::llm::FunctionCall {
                    name: "read".into(),
                    arguments: r#"{"path":"x"}"#.into(),
                },
            }]),
            ..Default::default()
        });
        s.append(Message::tool_result("t1", "read", "result"));
        s.append(Message::assistant("answer"));
        s.push("Q2");
        assert!(summarize(&mut s).await > 0);
        c.roundtrip(s);
    }
    #[test]
    fn nested_fork_restores_grandparent() {
        let c = Case::new("nested");
        let mut p = c.make("parent");
        p.push("parent-q");
        p.append(Message::assistant("parent-a"));
        p.save().unwrap();
        let mut ch = p.fork(Inherit::Forked, Name::Id("a")).unwrap();
        ch.push("child-q");
        ch.save().unwrap();
        let mut gr = ch.fork(Inherit::Forked, Name::Id("b")).unwrap();
        gr.push("grandchild-q");
        c.roundtrip(gr);
    }
    #[test]
    fn recheck_two_open_before_first_write() {
        let c = Case::new("new");
        let path = c.1.root.join("shared");
        let open = || {
            crate::Attach::Dir(&path)
                .open(
                    Host::Detached,
                    &c.0,
                    &c.1,
                    LlmClient::new(&c.0).unwrap(),
                    Registry::builtins(Default::default()),
                )
                .unwrap()
        };
        let mut a = open();
        let mut b = open();
        a.push("A");
        a.save().unwrap();
        b.push("B");
        let result = b.save();
        assert!(result.is_err(), "第二个写入者必须重新加载");
        let after = hist(&c.open(&path));
        assert!(
            after.iter().any(|m| m == "A"),
            "after={after:?}, second save={result:?}"
        );
    }
    fn tail_check(tag: &str, tail: &[u8]) {
        let c = Case::new(tag);
        let mut s = c.make("main");
        s.push("ok");
        s.save().unwrap();
        let d = s.session.path.clone();
        drop(s);
        let path = d.join(crate::entry::FILE);
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        if tail.is_empty() {
            f.set_len(f.metadata().unwrap().len() - 1).unwrap();
        } else {
            f.write_all(tail).unwrap();
        }
        drop(f);
        let mut s = c.open(&d);
        s.push("new");
        c.roundtrip(s);
    }
    #[test]
    fn recheck_no_newline() {
        tail_check("no-eol", b"");
    }
    #[test]
    fn recheck_partial_utf8() {
        tail_check("utf8", b"{\"content\":\"\xe4\xb8");
    }
    #[test]
    fn recheck_nested_tail() {
        tail_check(
            "nested-eof",
            br#"{"type":"message","message":{"role":"user","content":"end"}"#,
        );
    }
    fn add_step(s: &mut Pie, id: &str, body: &str) {
        s.append(Message {
            role: "assistant".into(),
            reasoning_content: Some(String::new()),
            tool_calls: Some(vec![crate::llm::ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: crate::llm::FunctionCall {
                    name: "read".into(),
                    arguments: r#"{"path":"x"}"#.into(),
                },
            }]),
            ..Default::default()
        });
        s.append(Message::tool_result(id, "read", body));
    }
    #[tokio::test]
    async fn recheck_tool_only() {
        let c = Case::new("tool");
        let mut s = c.make("main");
        s.push("Q");
        add_step(&mut s, "t1", "abc\nsecret middle\nxyz");
        add_step(&mut s, "t2", "done");
        s.append(Message::assistant("A"));
        assert_eq!(summarize(&mut s).await, 6);
        c.roundtrip(s);
    }
    #[tokio::test]
    async fn recheck_staging_model_text() {
        let c = Case::new("promote");
        let mut s = Pie::build(
            &c.0,
            &c.1,
            None,
            LlmClient::new(&c.0).unwrap(),
            Registry::builtins(Default::default()),
        );
        s.push("Q");
        s.append(Message::assistant("reply"));
        s.push("Q2");
        assert!(summarize(&mut s).await > 0);
        s.save().unwrap();
        let back = c.open(&s.session.path);
        let msg = &back.session.context().messages()[1];
        let path = msg.compaction.as_ref().unwrap().path.to_str().unwrap();
        assert!(Path::new(path).exists());
        assert!(
            msg.content_text().contains(path),
            "text={:?}, expected path={path}",
            msg.content_text()
        );
    }
    fn make_fork(p: &mut Pie) -> Pie {
        let mut ch = p.fork(Inherit::Forked, Name::Id("a")).unwrap();
        ch.push("child-q");
        ch
    }
    #[test]
    fn recheck_fork_tool() {
        let c = Case::new("fork-tool");
        let mut p = c.make("parent");
        p.push("parent-q");
        add_step(&mut p, "t1", "parent-tool");
        p.append(Message::assistant("parent-a"));
        p.save().unwrap();
        c.roundtrip(make_fork(&mut p));
    }
    #[tokio::test]
    async fn recheck_fork_archived() {
        let c = Case::new("fork-archive");
        let mut p = c.make("parent");
        p.push("parent-q");
        p.append(Message::assistant("parent-a"));
        clear(&mut p).await.unwrap();
        p.save().unwrap();
        c.roundtrip(make_fork(&mut p));
    }
    #[test]
    fn recheck_reader_does_not_truncate_live_writer() {
        let c = Case::new("live-writer");
        let mut s = Attach::New
            .open(Host::Process, &c.0, &c.1, llm(), registry())
            .unwrap();
        s.push("ok");
        let path = s.session.path.join(crate::entry::FILE);
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"type":"mess"#).unwrap();
        let before = fs::read(&path).unwrap();
        let _ = crate::entry::read(&path);
        assert_eq!(fs::metadata(&path).unwrap().len(), before.len() as u64);
    }

    #[test]
    fn simultaneous_saves_have_exactly_one_winner() {
        let c = Case::new("race");
        let mut first = c.make("main");
        first.push("start");
        first.save().unwrap();
        let path = first.session.path.clone();
        let barrier = std::sync::Barrier::new(2);
        let (a, b) = (c.open(&path), c.open(&path));
        let write = |mut s: Pie, text: &str| {
            // 先在两个独立快照上生成同一编号，再同时提交。
            s.session.defer_writes();
            s.push(text);
            barrier.wait();
            s.save().is_ok()
        };
        let (a, b) = std::thread::scope(|scope| {
            let left = scope.spawn(|| write(a, "A"));
            let right = scope.spawn(|| write(b, "B"));
            (left.join().unwrap(), right.join().unwrap())
        });
        assert_ne!(a, b);
        assert_eq!(hist(&c.open(&path)), ["start", if a { "A" } else { "B" }]);
    }

    #[tokio::test]
    async fn promoted_nested_history_remains_expandable() {
        let c = Case::new("nested-archive");
        let mut s = Pie::build(
            &c.0,
            &c.1,
            None,
            LlmClient::new(&c.0).unwrap(),
            Registry::builtins(Default::default()),
        );
        s.push("Q1");
        add_step(&mut s, "t1", "first\noriginal\nlast");
        add_step(&mut s, "t2", "second");
        s.append(Message::assistant("A1"));
        s.push("Q2");
        assert_eq!(summarize(&mut s).await, 6);
        clear(&mut s).await.unwrap();
        s.save().unwrap();
        let back = c.open(&s.session.path);
        let history = hist(&back).join("\n");
        assert!(history.contains("original"), "{history}");
        assert!(!history.contains(".staging"), "{history}");
        assert!(
            !back.session.context().messages()[1]
                .content_text()
                .contains(".staging")
        );
    }

    #[tokio::test]
    async fn fork_point_is_stable_across_parent_and_child_clear() {
        let c = Case::new("fork-clear");
        let mut parent = c.make("parent");
        parent.push("before");
        parent.save().unwrap();
        let mut child = make_fork(&mut parent);
        child.save().unwrap();
        parent.push("after");
        clear(&mut parent).await.unwrap();
        parent.save().unwrap();
        let mut child = c.open(&child.session.path);
        assert_eq!(hist(&child), ["before", "child-q"]);
        clear(&mut child).await.unwrap();
        c.roundtrip(child);
    }
}

#[tokio::test]
async fn operation_exports_are_atomic_and_independent() {
    use crate::Export::{Alias, Default as Auto};
    let mut reg = registry();
    let mut memory = Registry::new("memory");
    let call: crate::tools::CallFn = Arc::new(|args, ctx| {
        Box::pin(async move { Ok(json!({"name":ctx.call.name,"args":args}).into()) })
    });
    memory.define("search","find",json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer"}},"required":["query"]}),call.clone(),[("tool".into(),Auto),("command".into(),Auto),("mcp".into(),Auto)].into()).unwrap();
    memory
        .define(
            "stats",
            "count",
            json!({}),
            call.clone(),
            [("command".into(), Alias("/stats".into()))].into(),
        )
        .unwrap();
    reg.merge(memory).unwrap();
    let mut extra = Registry::default();
    extra
        .define("new", "", json!({}), call.clone(), Default::default())
        .unwrap();
    extra
        .define(
            "memory_search",
            "",
            json!({}),
            call,
            [("tool".into(), Auto)].into(),
        )
        .unwrap();
    let err = reg.merge(extra).unwrap_err();
    assert!(err.contains("memory/search") && err.contains("memory_search"));
    assert!(reg.operation("new").is_none());
    let mut reg = crate::tools::tools_from_spec(Some("memory/search as find"), reg).unwrap();
    assert_eq!(reg.names(), ["find"]);
    assert_eq!(
        reg.resolve("mcp", "memory__search").unwrap().name(),
        "memory/search"
    );
    let op = reg
        .command("/memory search \"架构 设计\" --limit 10")
        .unwrap()
        .unwrap();
    assert_eq!(op.method, "memory/search");
    assert_eq!(op.params, json!({"query":"架构 设计","limit":10}));
    assert!(reg.command("/memory search xx --limit bad").is_err());
    assert_eq!(
        reg.command("/stats").unwrap().unwrap().method,
        "memory/stats"
    );
    let mut config = Config::default();
    config.expose.commands = Some(vec!["memory/search as a".into()]);
    reg.configure(&config).unwrap();
    assert!(reg.command("/stats").unwrap().is_none());
    assert!(reg.command("/compact").unwrap().is_none());
    assert_eq!(reg.command("/a search").unwrap().unwrap().method, op.method);
    let mut p = session();
    p.tools(reg).unwrap();
    assert_eq!(p.apply(op).await.unwrap().content["args"]["limit"], 10);
    assert_eq!(
        p.ctx()
            .submit("memory/stats", json!({}))
            .unwrap()
            .await
            .unwrap()
            .content["name"],
        "memory/stats"
    );
    assert!(p.ctx().submit("find", json!({})).is_err());
}

#[tokio::test]
async fn operation_receipts_drive_idle_sessions_and_stop_on_close() {
    let mut p = session();
    let mut reg = Registry::new("memory");
    reg.define(
        "hang",
        "",
        json!({}),
        Arc::new(|_, _| Box::pin(std::future::pending())),
        Default::default(),
    )
    .unwrap();
    p.tools(reg).unwrap();
    let pie = Arc::new(tokio::sync::Mutex::new(p));
    let ctx = Ctx::client(&pie).await;
    let receipt = ctx.submit("model/set", json!({"model":"next"})).unwrap();
    assert_eq!(receipt.state(), "pending");
    receipt.await.unwrap();
    assert_eq!(pie.lock().await.config.model, "next");
    let hang = ctx.submit("memory/hang", json!({})).unwrap();
    drop(pie);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), hang)
            .await
            .unwrap()
            .is_err()
    );
    assert!(ctx.submit("context/clear", json!({})).is_err());
}

#[tokio::test]
async fn operation_listeners_edit_in_order_and_notifications_cannot_spoof_core() {
    let mut p = session();
    let mut r = Registry::new("memory");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    r.on("memory/updated", move |ev, _| {
        let tx = tx.clone();
        Box::pin(async move {
            tx.send(ev.data.clone()).unwrap();
            Ok(())
        })
    })
    .unwrap();
    r.on("input/submitted", |ev, ctx| {
        Box::pin(async move {
            assert!(ctx.emit("turn/completed", json!({})).is_err());
            assert!(ctx.emit("other/updated", json!({})).is_err());
            ctx.emit("memory/updated", json!({"i":1}))?;
            ctx.emit("memory/updated", json!({"i":2}))?;
            tokio::task::yield_now().await;
            ev.data["input"] = "one".into();
            Ok(())
        })
    })
    .unwrap();
    r.on("input/submitted", |ev, _| {
        Box::pin(async move {
            assert_eq!(ev.data["input"], "one");
            ev.data["input"] = "two".into();
            Ok(())
        })
    })
    .unwrap();
    p.tools(r).unwrap();
    let mut input = "start".to_owned();
    p.bus.input(&mut input, None).await.unwrap();
    assert_eq!(input, "two");
    for i in [1, 2] {
        assert_eq!(rx.recv().await.unwrap()["i"], i);
    }
    let bus = p.bus.clone();
    drop(p);
    assert_eq!(bus.listener_count(), 0);
}

#[cfg(feature = "wasm")]
#[tokio::test]
async fn wasm_operations_share_one_instance_per_session() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/wasm-memory/target/wasm32-wasip3/debug/wasm_memory.wasm");
    if !path.exists() {
        eprintln!("build examples/wasm-memory for wasm32-wasip3 first");
        return;
    }
    let mut r = registry().dynamic(
        "echo",
        "",
        json!({}),
        Arc::new(|_, _| Box::pin(async { Ok("echo".into()) })),
    );
    r = r
        .dynamic(
            "fail",
            "",
            json!({}),
            Arc::new(|_, _| Box::pin(async { Ok(crate::Output::failure("partial")) })),
        )
        .dynamic(
            "slow",
            "",
            json!({}),
            Arc::new(|_, _| {
                Box::pin(async {
                    Ok(crate::Output::text("partial")
                        .with_status(crate::tools::Status::Timeout { secs: 7 }))
                })
            }),
        );
    r.merge(crate::wasm::load(&path).unwrap()).unwrap();
    let mut first = session();
    let mut second = session();
    first.tools(r.clone()).unwrap();
    second.tools(r).unwrap();
    let stats = first.registry.command("/stats").unwrap().unwrap();
    let mut text = "example".to_owned();
    first.bus.input(&mut text, None).await.unwrap();
    assert_eq!(
        first.apply(stats.clone()).await.unwrap().content,
        json!({"inputs":1})
    );
    assert_eq!(
        second.apply(stats).await.unwrap().content,
        json!({"inputs":0})
    );
    for method in ["memory/stats", "context/clear", "echo", "fail", "slow"] {
        let result = first
            .apply(crate::Op::parse("memory/probe", json!({"method":method})).unwrap())
            .await;
        let (status, content, timeout) = match method {
            "echo" => ("success", "echo", None),
            "fail" => ("failed", "partial", None),
            "slow" => ("timeout", "partial", Some(7)),
            _ => {
                assert!(result.unwrap_err().0.contains("denied"));
                continue;
            }
        };
        assert_eq!(
            result.unwrap().content,
            json!({
                "status":status, "content":content, "timeout_secs":timeout,
                "headers":[], "spill":null, "attachments":[], "previews":[],
            })
        );
    }
    let signal = first.cancel.clone();
    let wait = first.apply(crate::Op::parse("memory/wait", json!({})).unwrap());
    tokio::pin!(wait);
    tokio::select! {
        biased;
        result = &mut wait => panic!("guest should suspend until cancelled: {result:?}"),
        _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => signal.cancel(),
    }
    let answer = tokio::time::timeout(std::time::Duration::from_secs(2), wait)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        answer.content,
        json!({"cancelled":true,"owner":"memory","name":"memory/wait"})
    );
}

#[tokio::test]
async fn notification_backpressure_and_shutdown() {
    let mut p = session();
    let mut r = Registry::new("slow");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    r.on("slow/data", move |_, _| Box::pin(std::future::pending()))
        .unwrap();
    r.on("session/closed", move |_, _| {
        let tx = tx.clone();
        Box::pin(async move {
            tx.send(()).unwrap();
            Ok(())
        })
    })
    .unwrap();
    p.tools(r).unwrap();
    let mut ctx = p.ctx();
    ctx.state.owner = "slow".into();
    // Current-thread executor: the reader cannot start until the first await.
    for i in 0..256 {
        ctx.emit("slow/data", json!({"i":i})).unwrap();
    }
    assert!(
        ctx.emit("slow/data", json!({}))
            .unwrap_err()
            .contains("已满")
    );
    tokio::task::yield_now().await;
    let bus = p.bus.clone();
    drop(p);
    assert_eq!(bus.listener_count(), 0);
    assert!(ctx.emit("slow/data", json!({})).is_err());
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap(),
        Some(())
    );
}

#[tokio::test]
async fn command_drains_deferred_writes_and_policy_is_atomic() {
    let mut r = Registry::new("memory");
    r.define(
        "update",
        "",
        json!({}),
        Arc::new(|_, ctx| {
            Box::pin(async move {
                let receipt = ctx.submit("model/set", json!({"model":"changed"}))?;
                assert_eq!(receipt.state(), "queued");
                Ok("done".into())
            })
        }),
        [
            ("tool".into(), crate::Export::Default),
            ("command".into(), crate::Export::Default),
        ]
        .into(),
    )
    .unwrap();
    let mut config = Config::default();
    config.expose.tools = Some(vec!["memory/update as change".into()]);
    config.expose.commands = Some(vec!["memory/update as help".into()]);
    assert!(r.configure(&config).is_err());
    assert_eq!(r.names(), ["memory_update"]);
    config.expose.commands = None;
    r.configure(&config).unwrap();
    assert_eq!(r.names(), ["change"]);
    let mut p = session();
    p.tools(r).unwrap();
    let op = p.registry.command("/memory update").unwrap().unwrap();
    assert_eq!(p.apply(op).await.unwrap().content, "done");
    assert_eq!(p.config.model, "changed");
}

#[tokio::test]
async fn invalid_step_edit_is_rolled_back_before_next_listener() {
    let mut p = session();
    let mut r = Registry::new("memory");
    r.on("step/started", |event, _| {
        Box::pin(async move {
            event.replace_history = true;
            Ok(())
        })
    })
    .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    r.on("step/started", move |event, _| {
        let tx = tx.clone();
        Box::pin(async move {
            tx.send(event.replace_history).unwrap();
            Ok(())
        })
    })
    .unwrap();
    p.tools(r).unwrap();
    assert!(p.bus.step("turn", 1).await.is_err());
    assert_eq!(rx.try_recv().unwrap(), false);
}

#[test]
fn bad_command_policy_does_not_replace_live_registry() {
    let mut p = session();
    let names = p.registry.names();
    p.config.expose.commands = Some(vec!["context/clear as help".into()]);
    assert!(p.tools("read").is_err());
    assert_eq!(p.registry.names(), names);
    assert!(p.registry.command("/clear").unwrap().is_some());
    assert!(Pie::new(p.config.clone(), p.storage.clone()).is_err());
}
