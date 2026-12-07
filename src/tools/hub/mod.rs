//! `hub`：**多 agent 协作**的一组工具——共享状态、通信、以及派生 subagent。
//!
//! | 工具 | 语义 | 方向 | 谁消费 |
//! | --- | --- | --- | --- |
//! | [`board`] | 共享事实（约定 / 已知坑 / 结论），同 key 覆盖，每条带单调 `seq` | **pull** | agent 主动 `get` / `list` / `list since=` |
//! | [`mail`] | 点对点指令，追加到目标会话的 `inbox.jsonl` | **push** | pie 的 `drain_inbox`（回合边界） |
//! | [`task`] | 派生一个 subagent（独立 `pie` 子进程）并管理它 | — | 父 agent 用 `list` / `status` / `wait` |
//!
//! 一条纪律：**推的要点对点且小（mail 单条 ≤ 2 KiB），拉的可以大（board）**。广播式聊天室是
//! 反模式 —— 它会把每个 agent 的上下文灌满，还让产出互相趋同。
//!
//! “**变了什么**”用 `board list since=<上次的 seq>`，不需要单独的事件流（原来的 `announce`
//! 就是那张表，它没有任何消费者；而“某个 agent 发生过什么”本来就在它自己的
//! `session.jsonl` 里）。
//!
//! 存储（前两件）见 [`db`]：redb（纯 Rust，零 C 依赖；**单进程持有**，靠“开-用-关 + 重试”共享），
//! 库文件默认 `<cwd>/.pie/hub.db`。
//! `task` 不用那个库：它管的是**进程**（子会话自己落盘）。
//!
//! **整组装卸**：`--tools "hub"` 一次三个（组名，与 `core` 同形）；也可以逐个点名。

pub mod agent_def;
pub mod board;
pub mod db;
pub mod mail;
pub mod task;

pub use board::Board;
pub use mail::Mail;
pub use task::Task;

// 注册入口在 `crate::tools::core::tools_from_spec`：**默认不装**；`--tools "hub"` 一次四个，
// 也可以逐个点名（`"core,board,task"`）。

#[cfg(test)]
mod tests {
    use super::db;
    use super::*;
    use std::path::{Path, PathBuf};

    use redb::{ReadableDatabase, ReadableTable};

    use crate::tools::core::{Ctx, Tool};

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pie-hub-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// 一个“agent”的 Ctx：cwd 决定 hub.db 位置，session.id 决定署名与 cursor。
    fn ctx(dir: &Path, who: &str) -> Ctx {
        let mut c = Ctx::default();
        // storage 也要指到临时目录：`to = "<会话 id>"` 走 `storage.session_dir`，
        // 否则会去找用户真实的 `~/.pie/sessions/`。
        c.storage = crate::config::Storage::at(dir.to_path_buf());
        c.session.cwd = dir.to_path_buf();
        c.session.id = who.to_string();
        c.session_dir = Some(dir.join("sessions").join(who));
        c
    }

    fn board(action: &str) -> Board {
        Board {
            action: action.into(),
            key: None,
            value: None,
            tags: None,
            prefix: None,
            since: None,
            _db: None,
        }
    }

    #[tokio::test]
    async fn board_put_get_list_and_upsert() {
        let dir = tmp("board");
        let a = ctx(&dir, "a");

        let mut put = board("put");
        put.key = Some("env.python".into());
        put.value = Some("3.12 + uv".into());
        put.tags = Some(vec!["env".into()]);
        let out = put.call(a.clone()).await.unwrap();
        assert!(out.body.content.contains("ok"), "{}", out.body.content);

        // upsert：同 key 覆盖，不报错也不留两条
        let mut put2 = board("put");
        put2.key = Some("env.python".into());
        put2.value = Some("3.13 + uv".into());
        put2.tags = Some(vec!["env".into()]);
        put2.call(a.clone()).await.unwrap();

        let mut get = board("get");
        get.key = Some("env.python".into());
        let out = get.call(a.clone()).await.unwrap();
        assert!(out.body.content.contains("3.13"), "{}", out.body.content);

        let mut list = board("list");
        list.tags = Some(vec!["env".into()]);
        let out = list.call(a.clone()).await.unwrap();
        assert!(
            out.body.content.contains("env.python"),
            "{}",
            out.body.content
        );
        assert_eq!(
            out.body.content.lines().count(),
            1,
            "upsert 之后只该有一条：{}",
            out.body.content
        );
    }

    /// 白板就是 `status.*` 前缀：`list prefix="status."` 只回状态，不掺事实。
    #[tokio::test]
    async fn board_list_filters_by_prefix() {
        let dir = tmp("board-prefix");
        let a = ctx(&dir, "a");
        for (k, v) in [
            ("env.python", "3.12"),
            ("status.t-1", "running"),
            ("status.t-2", "done"),
        ] {
            let mut put = board("put");
            put.key = Some(k.into());
            put.value = Some(v.into());
            put.call(a.clone()).await.unwrap();
        }

        let mut list = board("list");
        list.prefix = Some("status.".into());
        let out = list.call(a.clone()).await.unwrap();
        assert!(
            out.body.content.contains("status.t-1"),
            "{}",
            out.body.content
        );
        assert!(
            out.body.content.contains("status.t-2"),
            "{}",
            out.body.content
        );
        assert!(
            !out.body.content.contains("env.python"),
            "前缀外的键不该出现：{}",
            out.body.content
        );
    }

    /// `list since=` = “**变了什么**”：只回比那个号更新的条目，并带上新水位。
    ///
    /// 这就是原来 `announce`（append-only 事件流）想干的事，只是不必存第二张表：
    /// 黑板每条写入都有单调 `seq`，**upsert 也算一次变化**（同一个键改值也要能被看见）。
    #[tokio::test]
    async fn board_list_since_reports_what_changed() {
        let dir = tmp("board-since");
        let a = ctx(&dir, "a");

        let mut put = board("put");
        put.key = Some("env.python".into());
        put.value = Some("3.12".into());
        let out = put.call(a.clone()).await.unwrap();
        assert!(
            out.body.content.contains("#1"),
            "写回序号：{}",
            out.body.content
        );

        let mut put2 = board("put");
        put2.key = Some("status.t-1".into());
        put2.value = Some("running".into());
        put2.call(a.clone()).await.unwrap();

        // 只看 #1 之后：只该回 status.t-1，首行是水位
        let mut list = board("list");
        list.since = Some(1);
        let out = list.call(a.clone()).await.unwrap();
        assert!(
            out.body.content.contains("status.t-1"),
            "{}",
            out.body.content
        );
        assert!(
            !out.body.content.contains("env.python"),
            "没变的不该出现：{}",
            out.body.content
        );
        assert!(
            out.body.content.contains("现在到 #2"),
            "{}",
            out.body.content
        );

        // 追上之后：明确说“没有更新的”，而不是回一句“黑板是空的”
        let mut list = board("list");
        list.since = Some(2);
        let out = list.call(a.clone()).await.unwrap();
        assert!(
            out.body.content.contains("没有比 #2 更新的"),
            "{}",
            out.body.content
        );

        // upsert 同一个键 = 一次新变化（#3）
        let mut put3 = board("put");
        put3.key = Some("env.python".into());
        put3.value = Some("3.13".into());
        put3.call(a.clone()).await.unwrap();
        let mut list = board("list");
        list.since = Some(2);
        let out = list.call(a.clone()).await.unwrap();
        assert!(
            out.body.content.contains("env.python"),
            "{}",
            out.body.content
        );
        assert!(
            out.body.content.contains("现在到 #3"),
            "{}",
            out.body.content
        );
    }

    /// 两个署名不同的 agent 各写一条：谁都不该丢（redb 的写事务串行化 + upsert 一条事务）。
    #[tokio::test]
    async fn two_writers_do_not_lose_updates() {
        let dir = tmp("two-writers");
        let a = ctx(&dir, "a");
        let b = ctx(&dir, "b");

        let mut pa = board("put");
        pa.key = Some("k.a".into());
        pa.value = Some("from-a".into());
        pa.call(a.clone()).await.unwrap();

        let mut pb = board("put");
        pb.key = Some("k.b".into());
        pb.value = Some("from-b".into());
        pb.call(b.clone()).await.unwrap();

        let out = board("list").call(a.clone()).await.unwrap();
        assert!(
            out.body.content.contains("k.a") && out.body.content.contains("k.b"),
            "两个写者各写一条，都该在：{}",
            out.body.content
        );
    }

    /// **同一个库文件同时只能有一个 `Database` 打开**（redb 5 打开期间独占文件锁）——
    /// 所以 `db::open` 不缓存句柄，而是**开-用-关** + 短重试。这条钉住那个重试。
    ///
    /// （以前这里是相反的断言：以为 redb 支持多进程共享句柄，于是缓存了 `Arc<Database>`。
    /// 结果是十个 subagent 里只有先开的那个能用黑板。见 `db::open` 的注释。）
    #[tokio::test]
    async fn opening_waits_for_a_concurrent_holder_to_finish() {
        let dir = tmp("db-lock");
        let path = dir.join(".pie").join("hub.db");

        // 另一个“进程”先占住（100ms）
        let holder = path.clone();
        let t = std::thread::spawn(move || {
            let db = db::open(&holder).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(db);
        });

        // 等它先拿到锁
        std::thread::sleep(std::time::Duration::from_millis(30));

        // 这边该**重试直到它放手**，而不是立刻报错
        let db = db::open(&path).expect("重试后该拿到锁");
        let txn = db.begin_write().unwrap();
        {
            let mut table = txn.open_table(db::BOARD).unwrap();
            table.insert("k.1", "v").unwrap();
        }
        txn.commit().unwrap();
        drop(db);
        t.join().unwrap();

        // 再开一次能读到刚才那条（说明写进去了、锁也放干净了）
        let db = db::open(&path).unwrap();
        let txn = db.begin_read().unwrap();
        let table = txn.open_table(db::BOARD).unwrap();
        assert_eq!(table.get("k.1").unwrap().unwrap().value(), "v");
    }

    #[tokio::test]
    async fn mail_appends_one_json_line_to_the_target_inbox() {
        let dir = tmp("mail");
        let sender = ctx(&dir, "sender");
        let target = dir.join("sessions").join("target");
        std::fs::create_dir_all(&target).unwrap();

        let send = Mail {
            action: "send".into(),
            to: Some("target".into()),
            text: Some("别改 tests，只补边界".into()),
        };
        let out = send.call(sender.clone()).await.unwrap();
        assert!(out.body.content.contains("queued"), "{}", out.body.content);

        let raw = std::fs::read_to_string(target.join("inbox.jsonl")).unwrap();
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 1, "一条消息一行：{raw}");
        let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(v["from"], "sender");
        assert_eq!(v["text"], "别改 tests，只补边界");
    }

    /// hub 三件是**按需开启**的：默认集不含它们，`--tools "core,board"` 才装上（只装点名的）。
    #[test]
    fn hub_tools_are_opt_in_via_spec() {
        let base = crate::tools::core::Registry::new(Default::default());
        assert!(
            !base.names().contains(&"board"),
            "默认集不该含 hub：{:?}",
            base.names()
        );

        let reg = crate::tools::core::tools_from_spec(Some("core,board"), base);
        let names = reg.names();
        assert!(names.contains(&"board"), "点名的该装上：{names:?}");
        assert!(!names.contains(&"mail"), "没点名的不该出现：{names:?}");
        assert!(names.contains(&"bash"), "core 里的 bash 仍要在：{names:?}");
    }

    #[tokio::test]
    async fn mail_rejects_unknown_target() {
        let dir = tmp("mail-bad");
        let send = Mail {
            action: "send".into(),
            to: Some("no-such-session".into()),
            text: Some("hi".into()),
        };
        let out = send.call(ctx(&dir, "a")).await.unwrap();
        assert_eq!(out.status, crate::tools::core::Status::Failed);
    }

    #[tokio::test]
    async fn board_rejects_oversized_value() {
        let dir = tmp("board-big");
        let mut put = board("put");
        put.key = Some("k".into());
        put.value = Some("x".repeat(5 * 1024));
        let out = put.call(ctx(&dir, "a")).await.unwrap();
        assert_eq!(out.status, crate::tools::core::Status::Failed);
    }
}
