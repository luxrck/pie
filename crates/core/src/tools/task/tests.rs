use super::*;

use std::path::{Path, PathBuf};

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("pie-task-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// 用 shell 脚本冒充 `pie`（`--mode json` 只输出一行）。
fn fake_pie(dir: &Path, body: &str) -> String {
    fake_exe(dir, "pie", body)
}

/// 同一个目录里多个假 `pie`（池子测试要“快的”和“慢的”各一个）。
fn fake_exe(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.display().to_string()
}

/// 假 `pie` 把 argv 写进 `argv.txt`，**先写临时文件再 rename**：
/// 否则测试一看到 `argv.txt` 存在就去读，而那时 shell 可能才写了一半个 —— 内容是飘的。
fn fake_pie_argv(dir: &Path) -> (String, PathBuf) {
    let argv = dir.join("argv.txt");
    let pie = fake_pie(
        dir,
        &format!(
            "printf '%s\\n' \"$@\" > {}.tmp && mv {}.tmp {}",
            argv.display(),
            argv.display(),
            argv.display()
        ),
    );
    (pie, argv)
}

fn ctx(dir: &Path) -> Ctx {
    let mut c = Ctx::default().in_session(dir);
    c.session.cwd = dir.to_path_buf();
    c.storage = crate::Storage::at(dir);
    c
}

fn spawn_task(pie: &str, name: &str) -> Task {
    Task {
        action: Action::Spawn,
        text: Some("干活".into()),
        name: Some(name.into()),
        tools: None,
        workspace: None,
        agent: None,
        id: None,
        ids: Vec::new(),
        all: false,
        timeout_seconds: None,
        mode: None,
        _pie: Some(pie.to_string()),
        _max_workers: None,
    }
}

/// 一个 task 的默认参数（测试里只改需要的那几个字段）。
fn base_task(action: Action) -> Task {
    Task {
        action,
        name: None,
        tools: None,
        workspace: None,
        agent: None,
        id: None,
        ids: Vec::new(),
        all: false,
        timeout_seconds: None,
        text: None,
        mode: None,
        _pie: None,
        _max_workers: None,
    }
}

#[test]
fn dbg_schema() {
    let schema = serde_json::to_value(schemars::schema_for!(Task)).unwrap();
    println!("task 的入参（切出 wait 用的那几个）");
    for k in ["id", "ids", "all", "timeout_seconds"] {
        println!(
            "{k}: {}",
            serde_json::to_string_pretty(&schema["properties"][k]).unwrap()
        );
    }
}

/// `wait` 的三个入参必须在 schema 里（且 `ids` 是**字符串数组**）：这是模型看到的唯一契约，
/// 改名/改类型而不改这里就是静默改变行为。
#[test]
fn wait_fields_are_in_the_schema() {
    let schema = serde_json::to_value(schemars::schema_for!(Task)).unwrap();
    let props = &schema["properties"];
    assert_eq!(props["ids"]["type"], "array", "{props}");
    assert_eq!(props["ids"]["items"]["type"], "string", "{props}");
    assert_eq!(props["all"]["type"], "boolean", "{props}");
    // 可空字段：`type` 是 `["integer", "null"]` 这种形状
    let ty = &props["timeout_seconds"]["type"];
    assert!(
        ty.as_array()
            .is_some_and(|t| t.iter().any(|v| v == "integer")),
        "{props}"
    );
    // `id` 还在（`status` 用），但 `wait` 的说明里不该再出现它
    let ty = &props["id"]["type"];
    assert!(
        ty.as_array()
            .is_some_and(|t| t.iter().any(|v| v == "string")),
        "{props}"
    );
}

/// schema 里 `action` 必须是**六个值的枚举**（不是任意字符串）—— 这是模型侧唯一能
/// 提前拒绝拼错的地方；同时也是 `Action` 与文档同步的守门人。
#[test]
fn schema_lists_the_seven_actions() {
    let schema = serde_json::to_value(schemars::schema_for!(Task)).unwrap();
    let action = &schema["properties"]["action"];
    // 生产用的生成器会把 `$ref` 内联（`inline_subschemas`），这里直接跑 `schema_for!`
    // 拿到的是 `{"$ref": "#/$defs/Action"}` —— 两种形状都认。
    let node = action
        .get("enum")
        .map(|_| action)
        .or_else(|| {
            action["$ref"]
                .as_str()
                .and_then(|r| r.rsplit('/').next())
                .and_then(|name| schema.get("$defs").and_then(|d| d.get(name)))
        })
        .unwrap_or_else(|| panic!("action 该是枚举：{action}"));
    let values: Vec<&str> = node["enum"]
        .as_array()
        .unwrap_or_else(|| panic!("action 该是枚举：{node}"))
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        values,
        ["spawn", "list", "info", "send", "wait", "cancel", "exit"]
    );
    assert!(
        schema["required"]
            .as_array()
            .is_some_and(|r| r.iter().any(|v| v == "action")),
        "action 该是必填：{schema}"
    );
}

/// 每个动作只认自己的必填参数：缺了就在**进实现之前**报清楚。
#[test]
fn each_action_checks_its_own_required_params() {
    let cases: Vec<(Action, Task)> = vec![
        (Action::Spawn, base_task(Action::Spawn)), // 没 text
        (Action::Info, base_task(Action::Info)),
        (Action::Send, base_task(Action::Send)),
        (Action::Cancel, base_task(Action::Cancel)),
        (Action::Exit, base_task(Action::Exit)),
    ];
    for (action, task) in cases {
        let err = TaskOp::try_from(task).err().unwrap_or_else(|| {
            panic!("{action:?} 缺参数该报错");
        });
        assert!(err.contains("需要"), "{action:?} → {err}");
    }
    // `wait` 是唯一允许不给目标的（= 等任意一条）
    assert!(matches!(
        TaskOp::try_from(base_task(Action::Wait)),
        Ok(TaskOp::Wait { ids, .. }) if ids.is_empty()
    ));
    // `mode` 现在是枚举：拼错在**反序列化**就报（不是运行时）
    assert!(
        serde_json::from_value::<Task>(serde_json::json!({"action": "spawn", "mode": "resident "}))
            .is_err(),
        "mode 拼错该在解析阶段被拒"
    );
}

/// 默认名 = `<agent 或 task>-<prompt 的 hash 前 8 位>`（不再用 `task-1` 这种序号）。
#[test]
fn default_names_carry_the_agent_and_a_prompt_hash() {
    let a = default_name("修 cases/by-ext-01", None);
    let b = default_name("修 cases/by-ext-01", Some("case-fixer"));
    assert!(
        a.starts_with("task-") && a.len() == "task-".len() + 8,
        "{a}"
    );
    assert!(
        b.starts_with("case-fixer-") && b.len() == "case-fixer-".len() + 8,
        "{b}"
    );
    // 同一个 prompt → 同一个名字（重跑 = 同名重建，旧会话会被归档）
    assert_eq!(default_name("修 cases/by-ext-01", None), a);
    // 不同 prompt → 不同名字
    assert_ne!(default_name("修 cases/by-ext-02", None), a);
}

/// 同名重建：上一条（已结束）的会话目录该被**挪走**，新那条从干净历史开始
/// —— `-s <目录>` 是“已存在就载入”，不挪就等于让新 agent 接着旧 agent 说下去。
#[tokio::test]
async fn reusing_a_name_continues_the_same_agent() {
    let dir = tmp("reuse-name");
    let (pie, _argv_file) = fake_pie_argv(&dir);
    let c = ctx(&dir);
    let children = children_for(&c);

    // 上一条：跑完了（有痕迹、没有锁）
    fake_child(&children, "w1", 4242, "上一轮的答复");
    let old = children.join("w1");
    let before = std::fs::read_to_string(old.join(crate::entry::FILE)).unwrap();
    assert!(!before.is_empty());

    let out = spawn_task(&pie, "w1").call(c.clone()).await.unwrap();
    let text = &out.body.content;
    assert!(text.contains("w1 started"), "{text}");
    assert!(
        text.contains("同一个 agent"),
        "同名该被当成同一个 agent（接着历史跑）：{text}"
    );

    // **不归档**：历史原封不动留在原地（新进程 `-s <dir>` 会载入它），也没有 `.prev/`
    assert_eq!(
        std::fs::read_to_string(old.join(crate::entry::FILE)).unwrap(),
        before,
        "旧历史该原样留着（同一个 agent）"
    );
    assert!(
        !children.join(".prev").exists(),
        "不再归档：`.prev/` 不该出现"
    );
}

/// 模拟“子进程还活着”：独占锁住 `.running`，`File` 丢掉的时侯自动释放。
///
/// ⚠ 用 `try_lock` + 有界重试，**不用阻塞的 `lock()`**：同一进程里别的测试正在 `fork`
/// （起假 `pie`）时，子进程在 `exec` 之前会短暂共享那个 open file description —— 那几毫秒
/// 里锁真的拿不到，而阻塞的 `lock()` 会一直等下去（整个测试二进制就挂在那里，连名字都不打）。
/// `try_lock` 至少能在超时后告诉你“锁没拿到”。
fn hold_lease(dir: &Path) -> std::fs::File {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join(".running"))
        .expect("该有 .running");
    for _ in 0..500 {
        match file.try_lock() {
            Ok(()) => return file,
            Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
            Err(std::fs::TryLockError::Error(e)) => panic!("持不了 .running 的锁：{e}"),
        }
    }
    panic!(
        "5s 内没拿到 {} 的独占锁（另一个句柄 / 子进程还持着？）",
        dir.join(".running").display()
    );
}

/// 手写一个"子会话目录"：`session/state (runtime)`（pid）+ 一条 assistant + 空的 `.running`。
fn fake_child(children: &Path, name: &str, pid: u32, answer: &str) {
    fake_child_mode(children, name, pid, answer, "once");
}

/// 同上，`mode` 可指定（`resident` 用来测 `wait` 的拒绝）。
fn fake_child_mode(children: &Path, name: &str, pid: u32, answer: &str, mode: &str) {
    fake_child_full(children, name, pid, answer, mode, "干活");
}

/// 同上，连 `prompt`（列表里那列 `what` 的来源）也指定。
fn fake_child_full(children: &Path, name: &str, pid: u32, answer: &str, mode: &str, prompt: &str) {
    let d = children.join(name);
    std::fs::create_dir_all(&d).unwrap();
    let rt = serde_json::json!({
        "type": "session/state", "id": "e2", "timestamp": "2026-12-05T10:00:00",
        "owner": "runtime",
        "data": {"pid": pid, "started": 1_700_000_000_000u64, "mode": mode, "prompt": prompt}
    });
    let msg = serde_json::json!({
        "type": "message/assistant", "id": "e3",
         "content": answer, "usage": {"total_tokens": 2}
    });
    std::fs::write(d.join(crate::entry::FILE), format!("{rt}\n{msg}\n")).unwrap();
    std::fs::write(d.join(".running"), "").unwrap();
}

/// 在跑的行多一列 `最近`：最后调了哪个工具 + 距最后一次活动多久。
///
/// 这列是**从轨迹尾巴读的**（与 `task info` 同一份数据），不靠任何一个 agent 上报（
/// 以前的 `status.<id>` 是靠子 agent 自己去写黑板——没人写，所以那一列从来没亮过）。
#[tokio::test]
async fn snapshot_shows_the_recent_tool_of_running_tasks() {
    let dir = tmp("recent-col");
    let children = dir.join("children");
    // 一条已结束的（没人持租约）
    fake_child(&children, "t-ended", 999_999, "…");
    // 一条在跑的：持着 `.running` 的锁，且轨迹尾巴里有一次工具调用
    let d = children.join("t-live");
    std::fs::create_dir_all(&d).unwrap();
    let rt = serde_json::json!({
        "type": "session/state", "id": "e2", "timestamp": "2026-12-05T10:00:00",
        "owner": "runtime",
        "data": {"pid": 999_998, "started": 1_700_000_000_000u64, "mode": "once", "prompt": "干活"}
    });
    let call = serde_json::json!({
        "type": "message/assistant", "id": "e4",
         "content": "",
            "tool_calls": [{"id": "c1", "type": "function",
                "function": {"name": "bash", "arguments": "{}"}}]
    });
    std::fs::write(d.join(crate::entry::FILE), format!("{rt}\n{call}\n")).unwrap();
    let lease = std::fs::File::create(d.join(".running")).unwrap();
    lease.lock().unwrap();

    let rows: Vec<String> = snapshot_rows(&Tasks::default(), &children, false, WHAT_MAX)
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    let body = rows.join("\n");
    assert!(body.contains("最近"), "表头该有最近列：{body}");
    assert!(
        body.contains("bash"),
        "在跑的那行该写明最后调的工具：{body}"
    );

    // 全结束的表不加那一列（没人在跑，“最近”没意义，白占宽度）
    let ended_only = tmp("recent-none");
    let ended_children = ended_only.join("children");
    fake_child(&ended_children, "t-1", 999_999, "…");
    let rows = snapshot_rows(&Tasks::default(), &ended_children, false, WHAT_MAX);
    assert!(
        !rows.iter().any(|(t, _)| t.contains("最近")),
        "全结束时不加那一列：{rows:?}"
    );

    drop(lease);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&ended_only);
}

/// `time` 列是「**一共花了多久**」，不是「从开始到现在过了多久」。
///
/// 已结束的 task 要定住（`ended - started`），否则一小时前跑完的会显示 `1.0h`。
/// 磁盘恢复路径的“结束时刻”取 `session.jsonl` 的 mtime（子进程最后一次写轨迹≈退出）。
#[tokio::test]
async fn duration_freezes_for_finished_tasks() {
    let dir = tmp("dur");
    let children = dir.join("children");
    let d = children.join("t-1");
    std::fs::create_dir_all(&d).unwrap();
    let now = crate::config::now().as_millis() as u64;
    let started = now.saturating_sub(300_000); // 5 分钟前开始
    let rt = serde_json::json!({
        "type": "session/state", "id": "e1", "timestamp": "2026-12-05T10:00:00",
        "owner": "runtime",
        "data": {"pid": 999_999, "started": started, "mode": "once"}
    });
    let trace = d.join(crate::entry::FILE);
    std::fs::write(&trace, format!("{rt}\n")).unwrap();
    std::fs::write(d.join(".running"), "").unwrap(); // 有文件但没人持锁 = 已结束

    // 结束时刻 = 4 分钟前 → 一共跑了 1 分钟
    let ended = std::time::UNIX_EPOCH + Duration::from_millis(now.saturating_sub(240_000));
    std::fs::File::options()
        .write(true)
        .open(&trace)
        .unwrap()
        .set_modified(ended)
        .unwrap();

    let t = base_task(Action::List);
    let out = t.call(ctx(&dir)).await.unwrap();
    let body = &out.body.content;
    assert!(body.contains("1m"), "该显示一共跑了 1 分钟：{body}");
    assert!(!body.contains("5m"), "不该是“从开始到现在”：{body}");
}

/// 列表最后一列是**任务摘要**：派了七个 subagent 时，"谁在干什么"比"从哪个目录恢复的"
/// 有用得多。多行 prompt 压成一行（否则表格就被撑断了）。
#[tokio::test]
async fn list_shows_the_prompt_summary() {
    let dir = tmp("what");
    let children = dir.join("children");
    fake_child_full(
        &children,
        "t-1",
        999_999,
        "…",
        "once",
        "把 t-0013 的测试补边界\n第二行不该换行",
    );
    let t = base_task(Action::List);
    let out = t.call(ctx(&dir)).await.unwrap();
    let body = &out.body.content;
    assert!(
        body.contains("把 t-0013 的测试补边界 第二行不该换行"),
        "{body}"
    );
    assert!(body.contains("what"), "表头该有 what 列：{body}");
}

/// 超长 prompt 在列表里被截到一列宽（末尾 `…`）——不能把整行撑爆。
#[test]
fn one_liner_truncates_on_char_boundaries() {
    assert_eq!(one_liner("a\n b\t c", 40), "a b c");
    let long = "整理".repeat(30);
    let got = one_liner(&long, 8);
    assert_eq!(got.chars().count(), 8);
    assert!(got.ends_with('…'), "{got}");
}

/// **父进程重启过**：内存槽是空的，四个 action 都得能从 `children/*/` 恢复。
#[tokio::test]
async fn recovers_tasks_from_disk_after_a_parent_restart() {
    let dir = tmp("recover");
    let children = dir.join("children");
    fake_child(&children, "t-1", 999_999, "做完了");
    let c = ctx(&dir);

    // list：看到它（ended + 从磁盘恢复）
    let t = base_task(Action::List);
    let out = t.call(c.clone()).await.unwrap();
    assert!(out.body.content.contains("t-1"), "{}", out.body.content);
    assert!(out.body.content.contains("ended"), "{}", out.body.content);
    assert!(out.body.content.contains("disk"), "{}", out.body.content);

    // info：轨迹尾巴
    let mut t = base_task(Action::Info);
    t.id = Some("t-1".into());
    let out = t.call(c.clone()).await.unwrap();
    assert!(out.body.content.contains("做完了"), "{}", out.body.content);

    // wait：租约没人持 → 立刻 done，答案来自轨迹（不依赖父的管道）
    let mut t = base_task(Action::Wait);
    t.ids = vec!["t-1".into()];
    // 测试**永不**用“不限时”：万一租约被判成“还活着”，无上限的 wait 就是挂死
    t.timeout_seconds = Some(5);
    let out = t.call(c.clone()).await.unwrap();
    assert!(out.body.content.contains("done"), "{}", out.body.content);
    assert!(out.body.content.contains("做完了"), "{}", out.body.content);
    assert!(
        out.body.content.contains("2 tokens"),
        "{}",
        out.body.content
    );

    // cancel：已结束 → 不杀任何东西
    let mut t = base_task(Action::Cancel);
    t.ids = vec!["t-1".into()];
    let out = t.call(c).await.unwrap();
    assert!(
        out.body.content.contains("已经结束"),
        "{}",
        out.body.content
    );
}

/// **账本根从会话目录路径里推**：主 agent → `<会话目录>/children`；
/// 已经是子 agent（目录里带 `children` 组件）→ 回到那个 `children`（孙子也回同一个）。
#[test]
fn ledger_root_is_derived_from_the_session_path() {
    // **真嵌套**：每个会话的账本就是它自己的 `children/`
    let s = Path::new("/w/sessions/chat-1");
    assert_eq!(ledger_root(s), Path::new("/w/sessions/chat-1/children"));

    // 子 agent 的工人落在**它自己**的 children 下（不再回到根那一份）
    let child = Path::new("/w/sessions/chat-1/children/m01");
    assert_eq!(
        ledger_root(child),
        Path::new("/w/sessions/chat-1/children/m01/children")
    );

    // 相对路径也不炸
    assert_eq!(ledger_root(Path::new("s")), Path::new("s/children"));
}

/// **最短唯一后缀**：同名不同分支时自动退到更长的后缀。
#[test]
fn shortest_names_are_minimal_but_unambiguous() {
    let fulls: Vec<String> = [
        "chat-1/t1",
        "chat-1/t1/a",
        "chat-1/t1/a/b",
        "chat-2/t2",
        "chat-2/t2/a",
        "chat-2/t2/a/c",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(
        render::shortest(&fulls),
        vec!["t1", "t1/a", "b", "t2", "t2/a", "c"],
        "`t1`/`t2`/`b`/`c` 本来就唯一；两个 `a` 撞了才退到 `t1/a`、`t2/a`"
    );

    // 全同名的极端：只能写到底
    let same: Vec<String> = ["c1/a/b", "c2/a/b"].iter().map(|s| s.to_string()).collect();
    assert_eq!(render::shortest(&same), vec!["c1/a/b", "c2/a/b"]);

    // 空列表也不炸
    assert!(render::shortest(&[]).is_empty());
}

/// **真嵌套**：子 agent 派活落在它自己的 `children/`，而根递归看得到孙子辈。
#[tokio::test]
async fn a_subagent_spawns_into_its_own_children_and_the_root_still_sees_it() {
    let base = tmp("nested-dir");
    let root = base.join("sessions").join("chat-1");
    let a1 = root.join("children").join("a1");
    fake_child_full(&root.join("children"), "a1", 1, "干活", "once", "派活");
    let pie = fake_pie(&base, "sleep 1");

    // 我是 a1（会话目录 = <root>/children/a1）
    let mut c = Ctx::default();
    c.session.cwd = base.clone();
    c.session.path = a1.clone();
    c.storage = crate::Storage::at(&base);

    spawn_task(&pie, "c3").call(c).await.unwrap();
    let nested = a1.join("children").join("c3");
    for _ in 0..100 {
        if nested.is_dir() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(nested.is_dir(), "a1 的工人在 a1/children/c3 下");
    assert!(
        !root.join("children").join("c3").exists(),
        "不该再落到根那一层（不搞兼容）"
    );

    // 假 pie 不会自己写 `session/state (runtime)`，补一条记录（真子进程由 `Session::start` 写）
    fake_child_full(&a1.join("children"), "c3", 1, "干活", "once", "修一条");
    // 从根扫：a1 与其下的 c3 都在（递归可见），层级靠 `parent` 拼
    let seen: Vec<String> = walk(&root.join("children"))
        .iter()
        .map(|f| f.full())
        .collect();
    assert_eq!(
        seen,
        vec!["a1".to_string(), "c3".to_string()],
        "根递归看得到两层"
    );
}

/// 同短名分叉后 `dir_of` 要**报歧义**（要求写全名），不能猜。
#[tokio::test]
async fn a_duplicate_short_name_needs_the_full_id() {
    let base = tmp("dup-short");
    let root = base.join("sessions").join("chat-1");
    let children = root.join("children");
    // 两个分支各有一个 `b`：a1/children/b 与 a2/children/b
    for a in ["a1", "a2"] {
        let d = children.join(a).join("children").join("b");
        std::fs::create_dir_all(&d).unwrap();
        let rt = serde_json::json!({
            "type": "session/state", "id": "e2", "timestamp": "2026-12-10T10:00:00",
            "owner": "runtime",
            "data": {"pid": 1, "started": 1_700_000_000_000u64, "mode": "once",
                     "prompt": "干活", "parent": format!("chat-1/{a}")}
        });
        std::fs::write(d.join(crate::entry::FILE), format!("{rt}\n")).unwrap();
    }
    let tasks = Tasks::default();
    let err = dir_of(&tasks, &children, "b").unwrap_err();
    assert!(err.contains("有 2 个 task 叫 b"), "{err}");
    assert!(
        err.contains("/chat-1/a1/b") && err.contains("/chat-1/a2/b"),
        "{err}"
    );

    // 写全名就精确命中
    assert_eq!(
        dir_of(&tasks, &children, "chat-1/a2/b").unwrap(),
        children.join("a2").join("children").join("b")
    );
    assert_eq!(
        dir_of(&tasks, &children, "/chat-1/a1/b").unwrap(),
        children.join("a1").join("children").join("b")
    );
}

/// 自动名撞到**活着的**同名时才加 `-2`；已结束的同名走归档、不换名。
#[tokio::test]
async fn auto_names_only_step_aside_for_a_live_clash() {
    let dir = tmp("argv-clash");
    let (pie, _argv_file) = fake_pie_argv(&dir);
    let c = ctx(&dir);
    let children = children_for(&c);
    let base = default_name("干活", None);

    // ① 已结束的同名目录在，但没人持锁 → 复用这个名字（旧会话会被归档）
    std::fs::create_dir_all(children.join(&base)).unwrap();
    let out = spawn_task(&pie, &base).call(c.clone()).await.unwrap();
    assert!(
        out.body.content.contains(&format!("{base} started")),
        "{}",
        out.body.content
    );

    // ② 活着的同名 → 加 `-2`（`fake_child` 造出 `.running`，再独占锁住 = 活着）
    fake_child(&children, &base, 0, "…");
    let lease = hold_lease(&children.join(&base));
    let mut t = spawn_task(&pie, "ignored");
    t.name = None; // 要自动名
    t.mode = Some(Mode::Resident); // resident 不会自己结束，名字一直被占着
    let out = t.call(c.clone()).await.unwrap();
    assert!(
        out.body.content.contains(&format!("{base}-2 started")),
        "{}",
        out.body.content
    );
    drop(lease);
}

/// spawn 传给子进程的 argv 形状：任务描述是**位置参数**（`pie [TASK]...`），**没有** `-p`。
///
/// （这个 bug 溜过一次：假 pie 不校验参数，所以整条链路"看起来能跑"。）
#[tokio::test]
async fn spawn_passes_the_prompt_as_a_positional_arg() {
    let dir = tmp("argv");
    // 假 pie：把 argv 写成文件（stdout 是 `--mode json` 的通道，不能混）。
    let (pie, argv_file) = fake_pie_argv(&dir);
    let c = ctx(&dir);
    let mut task = spawn_task(&pie, "argv");
    task.text = Some("--help".into());
    task.call(c.clone()).await.unwrap();

    for _ in 0..200 {
        if argv_file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let argv = std::fs::read_to_string(&argv_file).unwrap_or_default();
    assert!(!argv.lines().any(|l| l == "-p"), "不该有 `-p`：{argv}");
    assert!(
        argv.ends_with("--\n--help\n"),
        "prompt 该是位置参数：{argv}"
    );
    assert!(argv.lines().any(|l| l == "-s"), "该有 `-s <目录>`：{argv}");
    assert!(
        argv.lines().any(|l| l == "--mode"),
        "该有 `--mode json`：{argv}"
    );
}

/// `agent=<名字>`：正文落成文件 → `--append-system-prompt`；frontmatter 是**配置覆盖**，
/// 基础值是**父会话的生效配置**（继承），子进程用 `-c <它自己的 config.toml>` 读。
#[tokio::test]
async fn agent_definition_inherits_parent_config_and_overrides_it() {
    let dir = tmp("agent-role");
    let (pie, argv_file) = fake_pie_argv(&dir);
    let mut c = ctx(&dir);
    // agent 定义在作用域根（`<storage.root>/agents/`）里
    let root = dir.join("scope");
    std::fs::create_dir_all(root.join("agents")).unwrap();
    std::fs::write(
        root.join("agents/fixer.md"),
        r#"---
description = "修一条 case"
tools = ["read", "bash"]
model = "fast-1"
memory = false
compaction = false
timeout_seconds = 600
---
你是修复者。
只读证据，别改阈值。
"#,
    )
    .unwrap();
    c.storage.root = root.clone();
    c.storage.global = dir.join("global");
    // 父会话的生效配置（子 agent 要继承它）
    let parent = std::sync::Arc::make_mut(&mut c.config);
    parent.max_retries = 7;
    parent.model = "parent-model".to_string();

    let mut t = spawn_task(&pie, "fixer-run");
    t.agent = Some("fixer".into());
    let out = t.call(c.clone()).await.unwrap();
    assert!(!out.body.content.contains("失败"), "{}", out.body.content);

    for _ in 0..200 {
        if argv_file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let argv: Vec<String> = std::fs::read_to_string(&argv_file)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();

    // ① 角色正文 → --append-system-prompt <子会话>/agent-system.md
    let idx = argv
        .iter()
        .position(|l| l == "--append-system-prompt")
        .unwrap_or_else(|| panic!("该有 --append-system-prompt：{argv:?}"));
    let prompt_file = std::path::PathBuf::from(&argv[idx + 1]);
    let text = std::fs::read_to_string(&prompt_file).expect("system prompt 文件要能读");
    assert!(text.contains("你是修复者"), "{text}");
    assert!(text.contains("只读证据"), "{text}");
    assert!(
        prompt_file.ends_with("fixer-run/agent-system.md"),
        "{}",
        prompt_file.display()
    );

    // ② 配置：继承父 + frontmatter 覆盖 → `-c <子会话>/config.toml`
    let idx = argv
        .iter()
        .position(|l| l == "-c")
        .unwrap_or_else(|| panic!("该有 `-c <配置>`：{argv:?}"));
    let cfg_path = std::path::PathBuf::from(&argv[idx + 1]);
    assert!(
        cfg_path.ends_with("fixer-run/config.toml"),
        "{}",
        cfg_path.display()
    );
    let cfg: crate::config::Config =
        toml::from_str(&std::fs::read_to_string(&cfg_path).expect("配置要能读"))
            .expect("写出去的配置该是合法的");
    assert_eq!(cfg.max_retries, 7, "父的配置该被继承");
    assert_eq!(cfg.model, "fast-1", "frontmatter 该覆盖父的 model");
    assert!(!cfg.memory);
    assert!(cfg.compaction.is_none(), "compaction: false 该整块关掉");
    assert_eq!(cfg.timeout_seconds, 600.0);

    // ③ 工具集来自 frontmatter（调用方没显式给 tools）
    assert_eq!(
        argv.iter()
            .position(|l| l == "--tools")
            .map(|i| argv[i + 1].as_str()),
        Some("read,bash"),
        "{argv:?}"
    );
    // 父的 model 不能被当成 CLI 覆盖再传一遍（一切走配置文件）
    assert!(!argv.iter().any(|l| l == "--model"), "{argv:?}");
}

/// 配置覆盖里写错的键：类型不对 → 直接失败；不存在的键 → 只告警不拦。
#[tokio::test]
async fn bad_agent_config_fails_loudly() {
    let dir = tmp("agent-badcfg");
    let mut c = ctx(&dir);
    let root = dir.join("scope-bad");
    std::fs::create_dir_all(root.join("agents")).unwrap();
    std::fs::write(
        root.join("agents/bad.md"),
        "---\ntimeout_seconds = \"不是数字\"\n---\n正文\n",
    )
    .unwrap();
    c.storage.root = root;
    c.storage.global = dir.join("global");

    let mut t = spawn_task("true", "x");
    t.agent = Some("bad".into());
    let out = t.call(c).await.unwrap();
    assert!(
        out.body.content.contains("配置覆盖不合法"),
        "{}",
        out.body.content
    );
}

/// 名字不存在时**报错并列出可选项**（不能静默跑成一个没角色的 agent）。
#[tokio::test]
async fn unknown_agent_name_fails_with_the_list() {
    let dir = tmp("agent-missing");
    let mut c = ctx(&dir);
    let root = dir.join("scope2");
    std::fs::create_dir_all(root.join("agents")).unwrap();
    std::fs::write(
        root.join("agents/fixer.md"),
        "---\ntools = \"read\"\n---\n正文\n",
    )
    .unwrap();
    c.storage.root = root;
    c.storage.global = dir.join("global");

    let mut t = spawn_task("true", "x");
    t.agent = Some("nope".into());
    let out = t.call(c).await.unwrap();
    assert!(out.body.content.contains("没有叫"), "{}", out.body.content);
    assert!(
        out.body.content.contains("fixer"),
        "该列可选项：{}",
        out.body.content
    );
}

/// 给**已经结束**的 task 递话要被拒：`once` 跑完就退出，没人会再读 inbox ——
/// 收下等于石沉大海，而回执还说“下一个回合边界生效”。
#[tokio::test]
async fn send_to_a_finished_task_is_rejected() {
    let dir = tmp("send-finished");
    let c = ctx(&dir);
    fake_child(&children_for(&c), "done-1", 0, "做完了");

    let mut t = base_task(Action::Send);
    t.ids = vec!["done-1".into()];
    t.text = Some("再补一句".into());
    let out = t.call(c.clone()).await.unwrap();
    assert!(
        out.body.content.contains("已经结束"),
        "{}",
        out.body.content
    );
    assert!(
        !children_for(&c).join("done-1/inbox.jsonl").exists(),
        "被拒的话不该落进 inbox"
    );
}

/// `mode=resident` 时命令里多一个 `--resident`。
#[tokio::test]
async fn resident_mode_adds_the_flag() {
    let dir = tmp("argv-resident");
    let (pie, argv_file) = fake_pie_argv(&dir);
    let c = ctx(&dir);
    let mut t = spawn_task(&pie, "res");
    t.mode = Some(Mode::Resident);
    t.call(c).await.unwrap();
    for _ in 0..200 {
        if argv_file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let argv = std::fs::read_to_string(&argv_file).unwrap_or_default();
    assert!(argv.lines().any(|l| l == "--resident"), "{argv}");
}

/// 租约被持有 = 还在跑（判活只看 `.running` 的锁，不看 pid）。
#[tokio::test]
async fn a_held_lease_means_the_task_is_still_running() {
    let dir = tmp("recover-alive");
    let children = dir.join("children");
    fake_child(&children, "t-2", 999_999, "…");
    // 模拟“子进程还活着”：另一个句柄持独占锁
    let lease = hold_lease(&children.join("t-2"));

    let t = base_task(Action::List);
    let out = t.call(ctx(&dir)).await.unwrap();
    assert!(out.body.content.contains("running"), "{}", out.body.content);
    drop(lease);

    // 锁释放之后 → ended。
    //
    // ⚠ **轮询而不是立刻断言**：`drop` 释放 flock 是即时的，但同一进程里别的测试正在
    // `fork`（起 subagent / 假 pie）—— 子进程在 `exec` 之前短暂共享那个 open file
    // description，于是锁在这几毫秒里真的还没释放。这不是被测代码的问题，断言不该比
    // 内核快（HEAD 上本来就偶发失败，本机并行时约 1/3）。
    let mut ended = false;
    for _ in 0..100 {
        let t = base_task(Action::List);
        let out = t.call(ctx(&dir)).await.unwrap();
        if out.body.content.contains("ended") {
            ended = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ended, "租约释放后该判成 ended");
}

/// **常驻 agent 的 `wait` = 等“下一轮回答”**（不是等进程死）：`task send` 之后调它，
/// 拿到的是它对这一句的回复。基线是调用那一刻轨迹里最后一条 assistant。
#[tokio::test]
async fn wait_on_a_resident_returns_the_next_reply() {
    let dir = tmp("resident-next");
    let children = dir.join("children");
    fake_child_mode(&children, "r-1", 999_999, "旧回答", "resident");
    let child_dir = children.join("r-1");
    // 持住租约 = 进程还活着（判活只看锁）
    let _lease = hold_lease(&child_dir);

    // 100ms 后它“答了一轮”
    let trace = child_dir.join(crate::entry::FILE);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let line = serde_json::json!({
                "type": "message/assistant", "id": "e4",
                 "content": "新回答", "usage": {"total_tokens": 3}
        });
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&trace)
            .unwrap();
        writeln!(f, "{line}").unwrap();
    });

    let mut t = base_task(Action::Wait);
    t.ids = vec!["r-1".into()];
    t.timeout_seconds = Some(5);
    let out = t.call(ctx(&dir)).await.unwrap();
    assert_eq!(out.status, Status::Success, "{}", out.body.content);
    assert!(out.body.content.contains("新回答"), "{}", out.body.content);
    assert!(!out.body.content.contains("旧回答"), "{}", out.body.content);
    assert!(
        out.body.content.contains("3 tokens"),
        "{}",
        out.body.content
    );
}

#[tokio::test]
async fn cancelling_wait_leaves_resident_running() {
    let dir = tmp("cancel-wait");
    let children = dir.join("children");
    fake_child_mode(&children, "r-1", 999_999, "old", "resident");
    let _lease = hold_lease(&children.join("r-1"));
    let mut c = ctx(&dir);
    let cancel = crate::cancel::Cancel::new();
    c.cancel = Some(cancel.clone());
    let mut t = base_task(Action::Wait);
    t.ids = vec!["r-1".into()];
    let mut waiting = std::pin::pin!(t.call(c));
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut waiting)
            .await
            .is_err()
    );
    cancel.cancel();
    let out = tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.status, Status::Cancelled);
    assert!(alive(&children.join("r-1")));
}

#[cfg(unix)]
#[tokio::test]
async fn finished_worker_does_not_wait_for_inherited_pipes() {
    let dir = tmp("inherited");
    let pie = fake_pie(
        &dir,
        r#"sleep 3 &
echo '{"answer":"complete"}'"#,
    );
    let c = ctx(&dir);
    spawn_task(&pie, "one").call(c.clone()).await.unwrap();
    let mut t = base_task(Action::Wait);
    t.ids = vec!["one".into()];
    let out = tokio::time::timeout(Duration::from_secs(2), t.call(c))
        .await
        .unwrap()
        .unwrap();
    assert!(out.body.content.contains("complete"), "{out:?}");
}

/// 常驻 agent 没新回答 → 超时回“现在 idle”（带进度），**不能**挂死也不能报错。
#[tokio::test]
async fn wait_on_an_idle_resident_times_out_with_progress() {
    let dir = tmp("resident-idle");
    let children = dir.join("children");
    fake_child_mode(&children, "r-1", 999_999, "旧回答", "resident");
    let _lease = hold_lease(&children.join("r-1"));

    let mut t = base_task(Action::Wait);
    t.ids = vec!["r-1".into()];
    t.timeout_seconds = Some(1);
    let out = t.call(ctx(&dir)).await.unwrap();
    assert_eq!(out.status, Status::Success, "{}", out.body.content);
    assert!(out.body.content.contains("idle"), "{}", out.body.content);
    assert!(
        out.body.content.contains("task send"),
        "{}",
        out.body.content
    );
}

/// `info` 对**已结束**的 task 要给出最终答复 + usage——不只是轨迹尾巴。
/// （`wait` 能给的东西，`info` 也应该能给：同一个快照，不同的保证。）
#[tokio::test]
async fn info_of_a_finished_task_includes_the_answer() {
    let dir = tmp("status-answer");
    let children = dir.join("children");
    fake_child(&children, "t-1", 999_999, "最终答复");
    let mut t = base_task(Action::Info);
    t.id = Some("t-1".into());
    let out = t.call(ctx(&dir)).await.unwrap();
    assert!(out.body.content.contains("结果"), "{}", out.body.content);
    assert!(
        out.body.content.contains("最终答复"),
        "{}",
        out.body.content
    );
    assert!(
        out.body.content.contains("2 tokens"),
        "{}",
        out.body.content
    );
}

/// 超长答复要剪：不把上下文（或 TUI 面板）撑爆，并告诉人原文在哪。
#[test]
fn clip_block_cuts_long_answers_and_points_at_the_file() {
    let dir = Path::new("/tmp/child");
    let short = "两行\n正文";
    assert_eq!(clip_block(short, dir), short);

    let long = "行\n".repeat(100);
    let got = clip_block(&long, dir);
    assert!(got.contains("已截断"), "{got}");
    assert!(got.contains("100 行"), "{got}");
    assert!(got.ends_with("session.jsonl）"), "{got}");
}

/// 常驻 agent 的进程已经不在了（租约没人持）→ 明确说清，而不是傻等。
#[tokio::test]
async fn wait_on_a_dead_resident_says_so() {
    let dir = tmp("resident-dead");
    let children = dir.join("children");
    fake_child_mode(&children, "r-1", 999_999, "旧回答", "resident");
    let mut t = base_task(Action::Wait);
    t.ids = vec!["r-1".into()];
    t.timeout_seconds = Some(5);
    let out = t.call(ctx(&dir)).await.unwrap();
    assert_eq!(out.status, Status::Failed);
    assert!(
        out.body.content.contains("进程已经不在"),
        "{}",
        out.body.content
    );
}

/// `send`：投到目标会话的 `inbox.jsonl`（读端是那个进程的 `drain_inbox_file`）。
#[tokio::test]
async fn send_appends_to_the_target_inbox() {
    let dir = tmp("send");
    let children = dir.join("children");
    fake_child(&children, "t-1", 999_999, "…");
    // 递话要求对方**还活着**（`once` 结束后没人再读 inbox）：这里模拟“子进程持着租约”
    let _lease = hold_lease(&children.join("t-1"));
    let tasks: Arc<Tasks> = Arc::new(Tasks::default());

    // `me` = 父会话目录（`children/` 的父），发送方名就是它
    let me = dir.join("lead");
    std::fs::create_dir_all(&me).unwrap();
    let storage = crate::Storage::at(&dir);
    let host = Host {
        storage: &storage,
        config: None,
    };
    let msg = send_to(
        "t-1",
        "别改 tests",
        &me,
        host,
        &tasks,
        &children,
        false,
        None,
    )
    .unwrap();
    assert!(msg.message.contains("queued"), "{}", msg.message);
    let raw = std::fs::read_to_string(children.join("t-1").join("inbox.jsonl")).unwrap();
    assert!(raw.contains("别改 tests"), "{raw}");
    assert!(raw.contains("\"lead\""), "{raw}");

    // 找不到 id / 空正文：明确报错，不 panic
    assert!(send_to("nope", "x", &me, host, &tasks, &children, false, None).is_err());
    assert!(send_to("t-1", "  ", &me, host, &tasks, &children, false, None).is_err());
}

/// **嵌套派活**：子 agent 再 spawn，账本里的 `parent` 是**它自己**（不是根）。
///
/// 磁盘是扁平的（`ledger_root` 让整棵树共用一个 `children/`），所以父链只能靠
/// `PIE_TASK_PARENT` 记 —— 记错成根的话 `/info` 的层级、`/cancel ../*` 全都会错。
#[tokio::test]
async fn a_nested_spawn_records_its_real_parent() {
    let base = tmp("nested-parent");
    let sessions = base.join("sessions");
    let root = sessions.join("chat-1");
    let children = root.join("children");
    let me = children.join("a1");
    std::fs::create_dir_all(&me).unwrap();

    // 假 pie 把 `PIE_TASK_PARENT` 写出来
    let parent_file = base.join("parent.txt");
    let pie = fake_pie(
        &base,
        &format!(
            "printf '%s' \"$PIE_TASK_PARENT\" > {t}.tmp && mv {t}.tmp {t}",
            t = parent_file.display()
        ),
    );

    // 我是 a1：会话目录 = `<root>/children/a1`；`children_for` 仍指向根那一份（扁平）
    let mut c = Ctx::default();
    c.session.cwd = base.clone();
    c.session.path = me.clone();
    c.session.id = "a1".into();
    c.storage = crate::Storage::at(&base);
    assert_eq!(
        children_for(&c),
        me.join("children"),
        "真嵌套：a1 的工人在 a1/children/ 下"
    );

    spawn_task(&pie, "c3").call(c).await.unwrap();
    for _ in 0..100 {
        if parent_file.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        std::fs::read_to_string(&parent_file).unwrap_or_default(),
        "chat-1/a1",
        "parent 该是派它的那个 agent（不是根）"
    );
}

/// 造一个“跑完了”的 agent，账本里带角色 / 工具 / `mode`（重启要还原同一个人）。
fn finished_agent(children: &Path, name: &str, agent: &str) {
    finished_agent_mode(children, name, Some(agent), "once")
}

/// 同上；`agent: None` = 没有角色类型（旧记录 / 不指定 agent 的），`mode` 可指定。
fn finished_agent_mode(children: &Path, name: &str, agent: Option<&str>, mode: &str) {
    let d = children.join(name);
    std::fs::create_dir_all(&d).unwrap();
    let mut data = serde_json::json!({
        "pid": 1, "started": 1_700_000_000_000u64, "mode": mode,
        "prompt": "修 case", "tools": "read,bash", "parent": "chat-1"
    });
    if let Some(a) = agent {
        data["agent"] = serde_json::json!(a);
    }
    let rt = serde_json::json!({
        "type": "session/state", "id": "e1", "timestamp": "2026-12-10T10:00:00",
        "owner": "runtime",
        "data": data
    });
    let old = serde_json::json!({
        "type": "message/assistant", "id": "e2",
         "content": "上一轮的结论", "usage": {"total_tokens": 2}
    });
    std::fs::write(d.join(crate::entry::FILE), format!("{rt}\n{old}\n")).unwrap();
}

/// 给**已经结束**的 agent 递话：模型那条路拒；人那条路重启它，**历史不丢**，
/// 而且重启走的是**正常的 `task::spawn`**：角色定义（正文 + frontmatter）重新解析。
#[tokio::test]
async fn resuming_a_finished_agent_keeps_its_history() {
    let dir = tmp("resume");
    let (pie, argv_file) = fake_pie_argv(&dir);
    let c = ctx(&dir);
    let children = children_for(&c);
    finished_agent(&children, "c03", "case-fixer");
    // 角色定义（重启要能还原它：正文进 system prompt；frontmatter 是配置覆盖）
    std::fs::create_dir_all(c.storage.root.join("agents")).unwrap();
    std::fs::write(
        c.storage.root.join("agents/case-fixer.md"),
        "---\ndescription = \"修一条 case\"\nmodel = \"fast-1\"\n---\n你是 case 修复者。\n",
    )
    .unwrap();
    let tasks: std::sync::Arc<Tasks> = Default::default();
    let me = dir.join("me");
    std::fs::create_dir_all(&me).unwrap();
    let host = Host {
        storage: &c.storage,
        config: None,
    };

    // ① 模型（`task send`）：拒绝，并指出人可以怎么用
    let err = send_to(
        "c03",
        "接着看 c04",
        &me,
        host,
        &tasks,
        &children,
        false,
        None,
    )
    .unwrap_err();
    assert!(err.contains("已经结束"), "{err}");
    assert!(err.contains("/send"), "要告诉模型人是怎么做的：{err}");

    // ② 人（TUI `/send`、tab 里回车）：重启它，这一句就是新一轮的第一句
    let ok = send_to(
        "c03",
        "接着看 c04",
        &me,
        host,
        &tasks,
        &children,
        true,
        Some(&pie),
    )
    .unwrap();
    assert!(ok.resumed, "要标出这是重启");
    assert!(ok.message.contains("重新启动"), "措辞：{}", ok.message);
    for _ in 0..100 {
        if argv_file.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let argv = std::fs::read_to_string(&argv_file).unwrap_or_default();
    assert!(
        argv.contains("接着看 c04"),
        "新的一句要变成它的输入：{argv}"
    );
    assert!(argv.contains("--tools"), "工具集沿用账本：{argv}");
    // **重启走 spawn**：角色正文重新落成文件并传给子进程（绕过 spawn 的旧写法丢这个）
    assert!(
        argv.contains("--append-system-prompt"),
        "角色定义要重新解析：{argv}"
    );
    // 配置继承（父配置 + frontmatter 覆盖）也回来了 → `-c <dir>/config.toml`
    let cfg_path = children.join("c03").join("config.toml");
    assert!(argv.contains(&cfg_path.display().to_string()), "{argv}");

    // 历史还在（同名 = 同一个 agent，`-s <dir>` 会载入它）
    let log = std::fs::read_to_string(children.join("c03").join(crate::entry::FILE)).unwrap();
    assert!(log.contains("上一轮的结论"), "重启不能清历史：{log}");
    assert_eq!(argv.matches("--mode").count(), 1, "只该被拉起一次：{argv}");
}

/// 重启不把 `resident` 退化成 `once`（账本里记的是哪种，就还按哪种起）。
#[tokio::test]
async fn resuming_a_resident_agent_keeps_its_mode() {
    let dir = tmp("resume-resident");
    let (pie, argv_file) = fake_pie_argv(&dir);
    let c = ctx(&dir);
    let children = children_for(&c);
    finished_agent_mode(&children, "c04", None, "resident");
    let tasks: std::sync::Arc<Tasks> = Default::default();
    let me = dir.join("me");
    std::fs::create_dir_all(&me).unwrap();
    let host = Host {
        storage: &c.storage,
        config: None,
    };
    send_to(
        "c04",
        "再来一轮",
        &me,
        host,
        &tasks,
        &children,
        true,
        Some(&pie),
    )
    .unwrap();
    for _ in 0..100 {
        if argv_file.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let argv = std::fs::read_to_string(&argv_file).unwrap_or_default();
    assert!(argv.contains("--resident"), "常驻的要还是常驻：{argv}");
}

/// `send` 的 `id` 不再只认“我手下的 task”：`lead`（父会话）、兄弟名、路径都认。
/// 这三档**不判活**（那个会话可能只是暂时没在跑，inbox 下次启动照样会被读到）。
#[tokio::test]
async fn send_reaches_lead_and_siblings_through_the_session_tree() {
    let base = tmp("send-aliases");
    let lead = base.join("chat-1");
    let kids = lead.join("children");
    let me = kids.join("c03");
    let sibling = kids.join("c04");
    for p in [&me, &sibling] {
        std::fs::create_dir_all(p).unwrap();
    }
    let c = ctx(&me); // 我是 c03

    // ① `lead` → 父会话
    let mut t = base_task(Action::Send);
    t.ids = vec!["lead".into()];
    t.text = Some("修好了 3 条".into());
    let out = t.call(c.clone()).await.unwrap();
    assert!(!out.body.content.contains("找不到"), "{}", out.body.content);
    let raw = std::fs::read_to_string(lead.join("inbox.jsonl")).unwrap();
    assert!(raw.contains("修好了 3 条"), "父会话的 inbox：{raw}");
    assert!(raw.contains("\"c03\""), "发送方该是 c03：{raw}");

    // ② 兄弟名 → `<树根>/children/<名>`
    let mut t = base_task(Action::Send);
    t.ids = vec!["c04".into()];
    t.text = Some("c05 我占了，你别动".into());
    let out = t.call(c.clone()).await.unwrap();
    assert!(!out.body.content.contains("找不到"), "{}", out.body.content);
    let raw = std::fs::read_to_string(sibling.join("inbox.jsonl")).unwrap();
    assert!(raw.contains("c05 我占了"), "兄弟的 inbox：{raw}");

    // ③ 哪儿都没有：明确报错（不静默、不误投）
    let mut t = base_task(Action::Send);
    t.ids = vec!["no-such-agent".into()];
    t.text = Some("hi".into());
    let out = t.call(c).await.unwrap();
    assert!(
        out.body.content.contains("找不到"),
        "该报找不到：{}",
        out.body.content
    );
}

/// 同名 spawn 直接报错（覆盖句柄 = 前一个进程变孤儿，`wait` 还会打到错的那个上）。
#[tokio::test]
async fn spawn_refuses_a_duplicate_name() {
    let dir = tmp("dup-name");
    let pie = fake_pie(&dir, "sleep 5");
    let c = ctx(&dir);
    let mut first = spawn_task(&pie, "same");
    first.tools = None;
    first.call(c.clone()).await.unwrap();

    let second = spawn_task(&pie, "same");
    let out = second.call(c.clone()).await.unwrap();
    assert_eq!(out.status, Status::Failed);
    assert!(
        out.body.content.contains("已经有个叫 same"),
        "{}",
        out.body.content
    );

    // 收尾
    let mut k = base_task(Action::Cancel);
    k.ids = vec!["same".into()];
    let _ = k.call(c).await;
}

/// `detail` 的两处“不丢信息”：任务描述**多行照原样缩进**（压成一行就看不出它是列表）；
/// `show_usage = false` 时结尾没有 `usage:` —— TUI 的 `/info` 上面已经有一行用量了。
#[tokio::test]
async fn detail_keeps_the_task_text_multiline_and_can_hide_usage() {
    let dir = tmp("detail-text");
    let pie = fake_pie(
        &dir,
        r#"echo '{"answer":"做完了","usage":{"total_tokens":1}}'"#,
    );
    let c = ctx(&dir);
    let mut t = spawn_task(&pie, "multi");
    t.text = Some("第一步：先读文件\n第二步：再改".to_string());
    t.call(c.clone()).await.unwrap();

    let tasks: std::sync::Arc<Tasks> = c.state.get_or_init(Tasks::default);
    let children = children_for(&c);
    for _ in 0..200 {
        if let Some(text) = detail(&tasks, &children, "multi", false)
            && text.contains("结果")
        {
            assert!(
                text.contains("任务：\n  第一步：先读文件\n  第二步：再改"),
                "任务描述该按原样多行：{text}"
            );
            assert!(!text.contains("usage:"), "/info 不要 usage：{text}");
            let with = detail(&tasks, &children, "multi", true).unwrap();
            assert!(with.contains("usage: 1 tokens"), "工具那一侧要保留：{with}");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!(
        "没等到结果：{:?}",
        detail(&tasks, &children, "multi", false)
    );
}

#[tokio::test]
async fn spawn_wait_and_list_round_trip() {
    let dir = tmp("spawn");
    let pie = fake_pie(
        &dir,
        r#"echo '{"answer":"做完了","session":"x","usage":{"total_tokens":1}}'"#,
    );
    let c = ctx(&dir);

    let out = spawn_task(&pie, "t-1").call(c.clone()).await.unwrap();
    assert_eq!(out.status, Status::Success);
    assert!(
        out.body.content.contains("t-1 started"),
        "{}",
        out.body.content
    );

    let wait = Task {
        action: Action::Wait,
        name: None,
        tools: None,
        workspace: None,
        agent: None,
        id: None,
        ids: vec!["t-1".into()],
        all: false,
        timeout_seconds: Some(10),
        text: None,
        mode: None,
        _pie: None,
        _max_workers: None,
    }
    .call(c.clone())
    .await
    .unwrap();
    assert!(
        wait.body.content.contains("做完了"),
        "{}",
        wait.body.content
    );
    assert!(
        wait.body.content.contains("1 tokens"),
        "{}",
        wait.body.content
    );

    let list = Task {
        action: Action::List,
        name: None,
        tools: None,
        workspace: None,
        agent: None,
        id: None,
        ids: Vec::new(),
        all: false,
        timeout_seconds: None,
        text: None,
        mode: None,
        _pie: None,
        _max_workers: None,
    }
    .call(c)
    .await
    .unwrap();
    assert!(list.body.content.contains("t-1"), "{}", list.body.content);
    assert!(list.body.content.contains("done"), "{}", list.body.content);
}

/// `status` 的实质是读它的轨迹尾巴：最后一条 assistant 的工具调用 + 它说的话。
#[test]
fn progress_reads_the_last_tool_call_and_text() {
    let dir = tmp("progress");
    let line = serde_json::json!({
        "type": "message/assistant",

            "content": "先跑测试",
            "tool_calls": [{
                "function": {"name": "bash", "arguments": "{\"command\":\"pytest -q\"}"}
            }]

    });
    std::fs::write(dir.join(crate::entry::FILE), format!("{line}\n")).unwrap();
    let out = progress_of(&dir);
    // 累计计数（运行中就有，不必等 done）+ 最近一次调用的**完整参数**
    assert!(out.contains("已调 1 次工具"), "{out}");
    assert!(out.contains("最近活动"), "{out}");
    assert!(out.contains("调了 bash"), "{out}");
    assert!(out.contains("pytest -q"), "{out}");
    // 中间产出单独成段，不是塞在“调了什么”后面
    assert!(out.contains("说：\n  先跑测试"), "{out}");

    // 多行任务描述照原样缩进（不压成一行）
    let multi = tmp("progress-multi");
    let first = serde_json::json!({
        "type": "message/assistant",

            "content": "第一步完了\n接着做第二步",
            "tool_calls": []

    });
    std::fs::write(multi.join(crate::entry::FILE), format!("{first}\n")).unwrap();
    let out = progress_of(&multi);
    assert!(out.contains("  第一步完了\n  接着做第二步"), "{out}");
    assert!(out.contains("已调 0 次工具"), "{out}");

    // 没有轨迹 → 一句话说明，不报错
    let empty = tmp("progress-empty");
    assert!(progress_of(&empty).contains("还没有轨迹"));
}

/// `wait` 给了上限就按时返回“还在跑”（不是失败），之后 `cancel` 收尾。
#[tokio::test]
async fn wait_with_a_limit_reports_still_running() {
    let dir = tmp("wait-limit");
    let pie = fake_pie(&dir, "sleep 3");
    let c = ctx(&dir);
    spawn_task(&pie, "long").call(c.clone()).await.unwrap();

    let out = Task {
        action: Action::Wait,
        name: None,
        tools: None,
        workspace: None,
        agent: None,
        id: None,
        ids: vec!["long".into()],
        all: false,
        timeout_seconds: Some(1),
        text: None,
        mode: None,
        _pie: None,
        _max_workers: None,
    }
    .call(c.clone())
    .await
    .unwrap();
    assert_eq!(out.status, Status::Success, "超时只是“还在跑”，不是失败");
    assert!(out.body.content.contains("还在跑"), "{}", out.body.content);
    // 带上进度就省一次 info 往返（这里还没写出轨迹，所以提示里会提 info）
    assert!(
        out.body.content.contains("task info"),
        "{}",
        out.body.content
    );

    // 收尾：别把这条长活留着
    let _ = Task {
        action: Action::Cancel,
        name: None,
        tools: None,
        workspace: None,
        agent: None,
        id: None,
        ids: vec!["long".into()],
        all: false,
        timeout_seconds: None,
        text: None,
        mode: None,
        _pie: None,
        _max_workers: None,
    }
    .call(c)
    .await;
}

#[tokio::test]
async fn failed_child_reports_stderr_tail() {
    let dir = tmp("fail");
    let pie = fake_pie(&dir, "echo '崩了' >&2; exit 3");
    let c = ctx(&dir);
    spawn_task(&pie, "bad").call(c.clone()).await.unwrap();
    let wait = Task {
        action: Action::Wait,
        name: None,
        tools: None,
        workspace: None,
        agent: None,
        id: None,
        ids: vec!["bad".into()],
        all: false,
        timeout_seconds: Some(10),
        text: None,
        mode: None,
        _pie: None,
        _max_workers: None,
    }
    .call(c)
    .await
    .unwrap();
    assert_eq!(wait.status, Status::Failed);
    assert!(wait.body.content.contains("崩了"), "{}", wait.body.content);
}

/// 池子满了**排队**（不失败）：列表看得到、**不建目录**、取消只是出队。
#[tokio::test]
async fn max_workers_queues_instead_of_failing() {
    let dir = tmp("pool");
    let pie = fake_pie(&dir, "sleep 3");
    let c = ctx(&dir);

    let mut a = spawn_task(&pie, "w1");
    a._max_workers = Some(1);
    let out = a.call(c.clone()).await.unwrap();
    assert!(
        out.body.content.contains("w1 started"),
        "{}",
        out.body.content
    );

    let mut b = spawn_task(&pie, "w2");
    b._max_workers = Some(1);
    let out = b.call(c.clone()).await.unwrap();
    // **排队是 Ok**：调用方该看文字，不该把“满了”当成错误去重试
    assert_eq!(out.status, Status::Success);
    assert!(
        out.body.content.contains("w2 queued"),
        "{}",
        out.body.content
    );
    assert!(out.body.content.contains("第 1 位"), "{}", out.body.content);
    // 排队项**只在内存里**：没目录（写进账本会留下半个 runtime 记录，列表就开始骗人）
    assert!(!dir.join("children").join("w2").exists());

    let out = base_task(Action::List).call(c.clone()).await.unwrap();
    assert!(out.body.content.contains("queued"), "{}", out.body.content);
    assert!(
        out.body.content.contains("池子：1/1"),
        "{}",
        out.body.content
    );

    // 取消排队项 = 出队（**绝不能 killpg(0)**：pid 0 是“我自己所在的进程组”）
    let mut k = base_task(Action::Cancel);
    k.ids = vec!["w2".into()];
    let out = k.call(c.clone()).await.unwrap();
    assert!(out.body.content.contains("已出队"), "{}", out.body.content);

    let mut k = base_task(Action::Cancel);
    k.ids = vec!["w1".into()];
    let _ = k.call(c).await;
}

/// 一个槽位空出来（cancel / 跑完）→ 队列里那一条**自己**起来。
#[tokio::test]
async fn a_freed_slot_starts_the_next_queued_worker() {
    let dir = tmp("pool-pump");
    let pie = fake_pie(&dir, "sleep 3");
    let c = ctx(&dir);

    let mut a = spawn_task(&pie, "w1");
    a._max_workers = Some(1);
    a.call(c.clone()).await.unwrap();
    let mut b = spawn_task(&pie, "w2");
    b._max_workers = Some(1);
    b.call(c.clone()).await.unwrap();

    let mut k = base_task(Action::Cancel);
    k.ids = vec!["w1".into()];
    k.call(c.clone()).await.unwrap();

    // pump 在 cancel 里同步跑（起进程也是同步的）—— 给几轮呼吸时间，别假设 0ms
    let mut started = false;
    for _ in 0..100 {
        let mut s = base_task(Action::Info);
        s.id = Some("w2".into());
        let out = s.call(c.clone()).await.unwrap();
        if out.body.content.contains("running") {
            started = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(started, "w1 让出槽位后 w2 该自己起");

    let mut k = base_task(Action::Cancel);
    k.ids = vec!["w2".into()];
    let _ = k.call(c).await;
}

/// `wait` **不给 ids** = 等任意一条先到下一步（快的先回，慢的拖着）。
#[tokio::test]
async fn wait_without_id_returns_the_first_to_finish() {
    let dir = tmp("wait-any");
    let fast = fake_exe(
        &dir,
        "pie-fast",
        r#"sleep 0.1; echo '{"answer":"快的","usage":{"total_tokens":1}}'"#,
    );
    let slow = fake_exe(&dir, "pie-slow", "sleep 3");
    let c = ctx(&dir);

    let mut s = spawn_task(&slow, "slow");
    s._max_workers = Some(4);
    s.call(c.clone()).await.unwrap();
    let mut f = spawn_task(&fast, "fast");
    f._max_workers = Some(4);
    f.call(c.clone()).await.unwrap();

    let mut w = base_task(Action::Wait);
    w.timeout_seconds = Some(10);
    let out = w.call(c.clone()).await.unwrap();
    assert_eq!(out.status, Status::Success, "{}", out.body.content);
    assert!(out.body.content.contains("fast"), "{}", out.body.content);
    assert!(out.body.content.contains("快的"), "{}", out.body.content);
    // 顺手告诉调用方还有谁在跑（不然它得再发一次 list）
    assert!(out.body.content.contains("池子"), "{}", out.body.content);

    let mut k = base_task(Action::Cancel);
    k.ids = vec!["slow".into()];
    let _ = k.call(c).await;
}

/// 没 task 的时候 `wait`（任意一条）要说清楚，不能挂死也不能 panic。
#[tokio::test]
async fn wait_without_id_on_an_empty_pool_says_so() {
    let dir = tmp("wait-any-empty");
    let out = base_task(Action::Wait).call(ctx(&dir)).await.unwrap();
    assert_eq!(out.status, Status::Failed);
    assert!(
        out.body.content.contains("没有 task"),
        "{}",
        out.body.content
    );
}

/// `wait` 点**两个 id** = 只看这两个：谁先到先说谁（其它 task 与池子状态不干扰）。
#[tokio::test]
async fn wait_on_several_ids_returns_the_first_to_finish() {
    let dir = tmp("wait-ids-any");
    let fast = fake_exe(
        &dir,
        "pie-fast",
        r#"sleep 0.1; echo '{"answer":"快的","usage":{"total_tokens":1}}'"#,
    );
    let slow = fake_exe(&dir, "pie-slow", "sleep 3");
    let c = ctx(&dir);
    spawn_task(&fast, "fast").call(c.clone()).await.unwrap();
    spawn_task(&slow, "slow").call(c.clone()).await.unwrap();

    let mut w = base_task(Action::Wait);
    w.ids = vec!["fast".into(), "slow".into()];
    w.timeout_seconds = Some(10);
    let out = w.call(c.clone()).await.unwrap();
    assert_eq!(out.status, Status::Success, "{}", out.body.content);
    assert!(out.body.content.contains("fast"), "{}", out.body.content);
    assert!(out.body.content.contains("快的"), "{}", out.body.content);

    let mut k = base_task(Action::Cancel);
    k.ids = vec!["slow".into()];
    let _ = k.call(c).await;
}

/// `all = true`：全到齐才返回，而且每一条的答复都在。
#[tokio::test]
async fn wait_all_returns_every_answer() {
    let dir = tmp("wait-all");
    let one = fake_exe(
        &dir,
        "pie-one",
        r#"sleep 0.1; echo '{"answer":"一","usage":{"total_tokens":1}}'"#,
    );
    let two = fake_exe(
        &dir,
        "pie-two",
        r#"sleep 0.2; echo '{"answer":"二","usage":{"total_tokens":1}}'"#,
    );
    let c = ctx(&dir);
    spawn_task(&one, "one").call(c.clone()).await.unwrap();
    spawn_task(&two, "two").call(c.clone()).await.unwrap();

    let mut w = base_task(Action::Wait);
    w.ids = vec!["one".into(), "two".into()];
    w.all = true;
    w.timeout_seconds = Some(10);
    let out = w.call(c.clone()).await.unwrap();
    assert_eq!(out.status, Status::Success, "{}", out.body.content);
    assert!(
        out.body.content.contains("2 条都到下一步"),
        "{}",
        out.body.content
    );
    assert!(out.body.content.contains("一"), "{}", out.body.content);
    assert!(out.body.content.contains("二"), "{}", out.body.content);
}

/// `all = true` 超时：**不是失败**，返回“已完成 + 还没到”两段 —— 卡住的子 agent
/// 不该把整批结果吞掉，调用方还能接着 `wait` 剩下那几条。
#[tokio::test]
async fn wait_all_times_out_with_a_report_not_a_failure() {
    let dir = tmp("wait-all-timeout");
    let fast = fake_exe(
        &dir,
        "pie-fast",
        r#"sleep 0.1; echo '{"answer":"快的","usage":{"total_tokens":1}}'"#,
    );
    let slow = fake_exe(&dir, "pie-slow", "sleep 3");
    let c = ctx(&dir);
    spawn_task(&fast, "fast").call(c.clone()).await.unwrap();
    spawn_task(&slow, "slow").call(c.clone()).await.unwrap();

    let mut w = base_task(Action::Wait);
    w.ids = vec!["fast".into(), "slow".into()];
    w.all = true;
    w.timeout_seconds = Some(1);
    let out = w.call(c.clone()).await.unwrap();
    assert_eq!(out.status, Status::Success, "超时只是“报告”，不是失败");
    assert!(
        out.body.content.contains("1/2 条到齐"),
        "{}",
        out.body.content
    );
    assert!(out.body.content.contains("快的"), "{}", out.body.content);
    assert!(
        out.body.content.contains("还没到：slow"),
        "{}",
        out.body.content
    );

    let mut k = base_task(Action::Cancel);
    k.ids = vec!["slow".into()];
    let _ = k.call(c).await;
}

/// 点的 id 一个都不存在：该报错，而不是当成“还在跑”挂到超时。
#[tokio::test]
async fn wait_on_ids_that_do_not_exist_says_so() {
    let dir = tmp("wait-ids-missing");
    let mut w = base_task(Action::Wait);
    w.ids = vec!["nope".into(), "nada".into()];
    w.timeout_seconds = Some(1);
    let out = w.call(ctx(&dir)).await.unwrap();
    assert_eq!(out.status, Status::Failed);
    assert!(
        out.body.content.contains("没有这些 task"),
        "{}",
        out.body.content
    );
}

/// `id` 与 `ids` 是**并集**且去重（老的调用只给 `id`，新的可以只给 `ids`，两个都给不重复等）。
#[test]
fn wait_dedupes_ids() {
    let mut t = base_task(Action::Wait);
    t.ids = vec!["a".into(), "a".into(), " b ".into(), "  ".into()];
    t.all = true;
    match TaskOp::try_from(t) {
        Ok(TaskOp::Wait { ids, all, .. }) => {
            assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
            assert!(all);
        }
        _ => panic!("该是 TaskOp::Wait"),
    }
}

/// `wait` **不认 `id`**：给了就报错并点名用 `ids`：默默回退成“等任意一条”比报错坑得多。
#[test]
fn wait_rejects_id_and_points_at_ids() {
    let mut t = base_task(Action::Wait);
    t.id = Some(" c03 ".into());
    match TaskOp::try_from(t) {
        Err(e) => {
            assert!(e.contains("ids"), "{e}");
            assert!(e.contains("c03"), "错误里带上给的那个值：{e}");
        }
        _ => panic!("wait + id 该报错"),
    }
    // 其它动作照旧用 `id`
    let mut s = base_task(Action::Info);
    s.id = Some("c03".into());
    assert!(matches!(TaskOp::try_from(s), Ok(TaskOp::Info { .. })));
}

/// 排队中的 task 也能 `wait <id>`：它会一直等到“起来 → 跑完”（同一个句柄，不会换对象）。
#[tokio::test]
async fn wait_on_a_queued_task_follows_it_through_the_queue() {
    let dir = tmp("pool-wait");
    let exe = fake_exe(
        &dir,
        "pie-slow",
        r#"printf '%s|%s\n' "$PIE_TASK_ROOT" "$PIE_TASK_GLOBAL" >> "$(dirname "$0")/roots"
        sleep 0.3; echo '{"answer":"慢的","usage":{"total_tokens":1}}'"#,
    );
    let storage = crate::Storage::at_split(dir.join("data"), dir.join("global"));
    let mut c = ctx(&dir);
    c.storage = storage.clone();

    let mut a = spawn_task(&exe, "w1");
    a._max_workers = Some(1);
    a.call(c.clone()).await.unwrap();
    let mut b = spawn_task(&exe, "w2");
    b._max_workers = Some(1);
    let out = b.call(c.clone()).await.unwrap();
    assert!(out.body.content.contains("queued"), "{}", out.body.content);

    let mut w = base_task(Action::Wait);
    w.ids = vec!["w2".into()];
    w.timeout_seconds = Some(15);
    let out = w.call(c).await.unwrap();
    assert_eq!(out.status, Status::Success, "{}", out.body.content);
    assert!(out.body.content.contains("慢的"), "{}", out.body.content);
    let roots = std::fs::read_to_string(dir.join("roots")).unwrap();
    let pair = format!("{}|{}\n", storage.root.display(), storage.global.display());
    assert_eq!(roots, pair.repeat(2));
}

#[tokio::test]
async fn wait_on_unknown_id_is_a_failure_not_a_panic() {
    let dir = tmp("unknown");
    let out = Task {
        action: Action::Wait,
        name: None,
        tools: None,
        workspace: None,
        agent: None,
        id: None,
        ids: vec!["nope".into()],
        all: false,
        timeout_seconds: Some(1),
        text: None,
        mode: None,
        _pie: None,
        _max_workers: None,
    }
    .call(ctx(&dir))
    .await
    .unwrap();
    assert_eq!(out.status, Status::Failed);
    assert!(
        out.body.content.contains("没有这个 task"),
        "{}",
        out.body.content
    );
}

// 常驻 agent 收到 SIGINT 后仍需接受下一次 cancel 或 exit。普通 sleep 会在
// 第一次信号后退出，所以等假进程装好信号处理再开始测试。
async fn spawn_resident_fixture(dir: &Path, c: &Ctx, name: &str) {
    let exe = fake_exe(
        dir,
        name,
        r#"trap '' INT
: > "$0.ready"
exec sleep 5"#,
    );
    let out = spawn_task(&exe, name).call(c.clone()).await.unwrap();
    assert_eq!(out.status, Status::Success, "{}", out.body.content);
    let ready = dir.join(format!("{name}.ready"));
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !ready.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("假进程未就绪");
}

#[tokio::test]
async fn cancel_kills_the_child_process_group() {
    let dir = tmp("cancel");
    let c = ctx(&dir);
    spawn_resident_fixture(&dir, &c, "slow").await;

    let out = Task {
        action: Action::Cancel,
        name: None,
        tools: None,
        workspace: None,
        agent: None,
        id: None,
        ids: vec!["slow".into()],
        all: false,
        timeout_seconds: None,
        text: None,
        mode: None,
        _pie: None,
        _max_workers: None,
    }
    .call(c.clone())
    .await
    .unwrap();
    assert!(
        out.body.content.contains("已打断当前回合"),
        "cancel 现在是温和的（SIGINT，进程不退）：{}",
        out.body.content
    );

    // 真收摊得 `exit`（SIGKILL）
    let out = Task {
        action: Action::Exit,
        name: None,
        tools: None,
        workspace: None,
        agent: None,
        id: None,
        ids: vec!["slow".into()],
        all: false,
        timeout_seconds: None,
        text: None,
        mode: None,
        _pie: None,
        _max_workers: None,
    }
    .call(c.clone())
    .await
    .unwrap();
    assert!(out.body.content.contains("已结束"), "{}", out.body.content);

    let wait = Task {
        action: Action::Wait,
        name: None,
        tools: None,
        workspace: None,
        agent: None,
        id: None,
        ids: vec!["slow".into()],
        all: false,
        timeout_seconds: Some(10),
        text: None,
        mode: None,
        _pie: None,
        _max_workers: None,
    }
    .call(c)
    .await
    .unwrap();
    assert_eq!(wait.status, Status::Cancelled);
}

/// `cancel` / `send` / `exit` **至少要一个目标**：空列表在进实现之前就报清楚
/// （`wait` 是例外：空 = 等任意一条）。顺便钉住“去重/去空白”这套口径。
#[test]
fn cancel_send_and_exit_need_at_least_one_id() {
    for (action, want) in [
        (Action::Cancel, "cancel 需要 ids"),
        (Action::Exit, "exit 需要 ids"),
    ] {
        let mut t = base_task(action);
        t.ids = vec!["  ".into()]; // 只有空白 = 没给目标
        let err = TaskOp::try_from(t)
            .err()
            .unwrap_or_else(|| panic!("{action:?} 空 ids 该报错"));
        assert!(err.contains(want), "{action:?} → {err}");
    }
    let mut t = base_task(Action::Send);
    t.text = Some("一句话".into());
    let err = TaskOp::try_from(t).err().expect("send 空 ids 该报错");
    assert!(err.contains("send 需要 ids(和 text)"), "{err}");

    // 重复/带空白的去重（与 `wait` 同一套口径）
    let mut t = base_task(Action::Exit);
    t.ids = vec!["a".into(), "a".into(), " b ".into()];
    match TaskOp::try_from(t) {
        Ok(TaskOp::Exit { ids }) => {
            assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
        }
        _ => panic!("该是 TaskOp::Exit"),
    }
}

/// `cancel` 点**多个目标**：逐条打断、每条一行回执；都在 → 整体 `Success`。
/// 其中一个不存在 → 其它照做（点名了就都试一遍），整体 `Failed`（不是 `Cancelled`）。
#[tokio::test]
async fn cancel_handles_several_ids_and_reports_each() {
    let dir = tmp("cancel-many");
    let c = ctx(&dir);
    spawn_resident_fixture(&dir, &c, "one").await;
    spawn_resident_fixture(&dir, &c, "two").await;

    let mut k = base_task(Action::Cancel);
    k.ids = vec!["one".into(), "two".into()];
    let out = k.call(c.clone()).await.unwrap();
    assert_eq!(out.status, Status::Success, "{}", out.body.content);
    let lines: Vec<&str> = out.body.content.lines().collect();
    assert_eq!(lines.len(), 2, "每条一行：{}", out.body.content);
    assert!(lines[0].starts_with("one 已打断当前回合"), "{}", lines[0]);
    assert!(lines[1].starts_with("two 已打断当前回合"), "{}", lines[1]);

    let mut k = base_task(Action::Cancel);
    k.ids = vec!["one".into(), "nope".into()];
    let out = k.call(c.clone()).await.unwrap();
    assert_eq!(out.status, Status::Failed, "{}", out.body.content);
    assert!(
        out.body.content.contains("one 已打断当前回合"),
        "{}",
        out.body.content
    );
    assert!(
        out.body.content.contains("没有这个 task: nope"),
        "{}",
        out.body.content
    );

    // 收尾：别把这两条长活留着
    let mut x = base_task(Action::Exit);
    x.ids = vec!["one".into(), "two".into()];
    let _ = x.call(c).await;
}

/// `exit` 点**多个目标**：逐条收摊、每条一行；都在 → `Success`；有一个不存在 → `Failed`。
#[tokio::test]
async fn exit_handles_several_ids_and_reports_each() {
    let dir = tmp("exit-many");
    let pie = fake_pie(&dir, "sleep 3");
    let c = ctx(&dir);
    spawn_task(&pie, "one").call(c.clone()).await.unwrap();
    spawn_task(&pie, "two").call(c.clone()).await.unwrap();

    let mut x = base_task(Action::Exit);
    x.ids = vec!["one".into(), "two".into()];
    let out = x.call(c.clone()).await.unwrap();
    assert_eq!(out.status, Status::Success, "{}", out.body.content);
    let lines: Vec<&str> = out.body.content.lines().collect();
    assert_eq!(lines.len(), 2, "每条一行：{}", out.body.content);
    assert!(lines[0].starts_with("one 已结束（SIGKILL"), "{}", lines[0]);
    assert!(lines[1].starts_with("two 已结束（SIGKILL"), "{}", lines[1]);

    // 一条不存在不该让另一条停手（已经停了），只是整体算失败
    let mut x = base_task(Action::Exit);
    x.ids = vec!["one".into(), "nope".into()];
    let out = x.call(c).await.unwrap();
    assert_eq!(out.status, Status::Failed, "{}", out.body.content);
    assert!(
        out.body.content.contains("没有这个 task: nope"),
        "{}",
        out.body.content
    );
}

/// `send` 点**多个目标**：同一句话**每个都递一份**（各写自己的 `inbox.jsonl`）。
#[tokio::test]
async fn send_reaches_every_target() {
    let dir = tmp("send-many");
    let c = ctx(&dir);
    let children = children_for(&c);
    // 递话要求对方还活着（`once` 结束后没人再读 inbox）：持住租约冒充“在跑”
    fake_child(&children, "a", 999_999, "…");
    fake_child(&children, "b", 999_998, "…");
    let _la = hold_lease(&children.join("a"));
    let _lb = hold_lease(&children.join("b"));

    let mut t = base_task(Action::Send);
    t.ids = vec!["a".into(), "b".into()];
    t.text = Some("都看一眼 cases/07".into());
    let out = t.call(c.clone()).await.unwrap();
    assert_eq!(out.status, Status::Success, "{}", out.body.content);
    assert_eq!(out.body.content.lines().count(), 2, "{}", out.body.content);
    for name in ["a", "b"] {
        let raw = std::fs::read_to_string(children.join(name).join("inbox.jsonl")).unwrap();
        assert!(raw.contains("都看一眼 cases/07"), "{name} 该收到：{raw}");
    }

    // 一个找不到：另一个照收（已经写进去了），整体 `Failed`
    let mut t = base_task(Action::Send);
    t.ids = vec!["a".into(), "nope".into()];
    t.text = Some("第二句".into());
    let out = t.call(c).await.unwrap();
    assert_eq!(out.status, Status::Failed, "{}", out.body.content);
    assert!(out.body.content.contains("找不到"), "{}", out.body.content);
    let raw = std::fs::read_to_string(children.join("a").join("inbox.jsonl")).unwrap();
    assert!(raw.contains("第二句"), "{raw}");
}

#[tokio::test]
async fn task_drains_large_stderr_while_stdout_is_still_open() {
    let dir = tmp("drain-both");
    let pie = fake_pie(
        &dir,
        r#"dd if=/dev/zero bs=65536 count=32 >&2 || exit 1
echo '{"answer":"drained"}'"#,
    );
    let c = ctx(&dir);
    spawn_task(&pie, "noisy").call(c.clone()).await.unwrap();
    let mut wait = base_task(Action::Wait);
    wait.ids = vec!["noisy".into()];
    wait.timeout_seconds = Some(5);
    let out = wait.call(c).await.unwrap();
    assert!(out.body.content.contains("drained"), "{}", out.body.content);
}

#[test]
fn task_names_are_single_directory_components() {
    for name in ["", ".", "..", "a/b", "a\\b", " name"] {
        assert!(reserve_name(Some(name), "x", None, &Tasks::default()).is_err());
    }
}

#[tokio::test]
async fn task_stop_rejects_inline_workers() {
    let dir = tmp("stop-inline");
    let child = dir.join("children/sdk");
    std::fs::create_dir_all(&child).unwrap();
    let lease = std::fs::File::create(child.join(".running")).unwrap();
    lease.lock().unwrap();
    let runtime = serde_json::json!({"type":"session/state","owner":"runtime","data":{"pid":0,"inline":true}});
    std::fs::write(child.join(crate::entry::FILE), runtime.to_string()).unwrap();
    for action in [Action::Cancel, Action::Exit] {
        let mut task = base_task(action);
        task.ids = vec!["sdk".into()];
        let out = task.call(ctx(&dir)).await.unwrap();
        assert_eq!(out.status, Status::Failed, "{}", out.body.content);
        assert!(out.body.content.contains("进程内"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_spawn_cannot_overbook_one_slot() {
    let dir = tmp("parallel-schedule");
    let exe = fake_pie(&dir, "sleep 3");
    let c = ctx(&dir);
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(8));
    let mut jobs = Vec::new();
    for n in 0..8 {
        let mut task = spawn_task(&exe, &format!("w{n}"));
        task._max_workers = Some(1);
        let c = c.clone();
        let start = start.clone();
        jobs.push(tokio::spawn(async move {
            start.wait().await;
            task.call(c).await.unwrap()
        }));
    }
    let mut running = 0;
    for job in jobs {
        let out = job.await.unwrap();
        assert_eq!(out.status, Status::Success);
        running += usize::from(out.body.content.contains(" started"));
    }
    assert_eq!(running, 1);
    let tasks = c.state.get_or_init(Tasks::default);
    assert_eq!(tasks.queued_count(), 7);
    let mut stop = base_task(Action::Exit);
    stop.ids = (0..8).map(|i| format!("w{i}")).collect();
    stop.call(c).await.unwrap();
}
