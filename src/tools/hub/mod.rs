//! `hub`：**多 agent 协作**的一组工具——共享状态、通信、以及派生 subagent。
//!
//! | 工具 | 语义 | 方向 | 谁消费 |
//! | --- | --- | --- | --- |
//! | [`board`] | 共享事实（约定 / 已知坑 / 结论），同 key 覆盖 | **pull** | agent 主动 `get` / `list` |
//! | [`announce`] | 公告（append，topic 过滤，cursor 推进） | push（合并成一句） | agent 主动 `read` |
//! | [`mail`] | 点对点指令，追加到目标会话的 `inbox.jsonl` | push | pie 的 `drain_inbox`（回合边界） |
//! | [`task`] | 派生一个 subagent（独立 `pie` 子进程）并管理它 | — | 父 agent 用 `list` / `status` / `wait` |
//!
//! 一条纪律：**推的要少而准（announce/mail 有上限），拉的可以大（board）**。广播式聊天室是
//! 反模式 —— 它会把每个 agent 的上下文灌满，还让产出互相趋同。
//!
//! 存储（前三件）见 [`db`]：redb（纯 Rust，零 C 依赖，多进程访问），库文件默认 `<cwd>/.pie/hub.db`。
//! `task` 不用那个库：它管的是**进程**（子会话自己落盘）。
//!
//! **整组装卸**：`--tools "hub"` 一次四个（组名，与 `core` 同形）；也可以逐个点名。

pub mod announce;
pub mod board;
pub mod db;
pub mod mail;
pub mod task;

pub use announce::Announce;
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

    /// 两个 `Database` **同时打开**同一个库文件（redb 的多进程模型），交替提交各自的事务：
    /// 谁都不该丢、也不该有 `DatabaseAlreadyOpen` 之类的错。这是选 redb 的前提，钉住它。
    #[tokio::test]
    async fn two_db_handles_open_at_once_both_commit() {
        let dir = tmp("two-handles");
        let path = dir.join(".pie").join("hub.db");
        let db1 = db::open(&path).unwrap();
        let db2 = db::open(&path).unwrap();

        for (db, key) in [(&db1, "k.1"), (&db2, "k.2"), (&db1, "k.3")] {
            let txn = db.begin_write().unwrap();
            {
                let mut t = txn.open_table(db::BOARD).unwrap();
                t.insert(key, "v").unwrap();
            }
            txn.commit().unwrap();
        }

        let txn = db1.begin_read().unwrap();
        let t = txn.open_table(db::BOARD).unwrap();
        for key in ["k.1", "k.2", "k.3"] {
            assert!(t.get(key).unwrap().is_some(), "{key} 丢了");
        }
    }

    #[tokio::test]
    async fn announce_reads_only_new_and_advances_cursor() {
        let dir = tmp("announce");
        let poster = ctx(&dir, "poster");
        let reader = ctx(&dir, "reader");

        let post = |topic: &str, text: &str| Announce {
            action: "post".into(),
            topic: Some(topic.into()),
            text: Some(text.into()),
            topics: None,
            _db: None,
        };
        post("env", "pytest-asyncio 要加 marker")
            .call(poster.clone())
            .await
            .unwrap();
        post("fixtures", "所有 HTTP 必须 mock")
            .call(poster.clone())
            .await
            .unwrap();

        let read = || Announce {
            action: "read".into(),
            topic: None,
            text: None,
            topics: Some(vec!["env".into()]),
            _db: None,
        };
        let out = read().call(reader.clone()).await.unwrap();
        assert!(
            out.body.content.contains("pytest-asyncio"),
            "{}",
            out.body.content
        );
        assert!(
            !out.body.content.contains("HTTP"),
            "topic 过滤没生效：{}",
            out.body.content
        );

        // cursor 已推进 → 第二次没有新公告
        let out = read().call(reader.clone()).await.unwrap();
        assert!(
            out.body.content.contains("没有新公告"),
            "{}",
            out.body.content
        );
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
