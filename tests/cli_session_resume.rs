//! 组 2：`PIE_HOME` 隔离 → `pie setup` 落盘 → 手造会话 → `pie sessions` / `pie -r` 认出它。
//!
//! 这条链是「数据根隔离 + 会话发现」的全部真相：会话是 `<PIE_HOME>/sessions/<名字>/` 下一个
//! `session.jsonl`（第 1 行 header，之后每行一条 entry，见 `src/entry.rs`），`pie sessions`
//! 扫它、`pie -r` 按 **header 里的 cwd** 挑「上次那条」。**全程不调模型**
//! （`-r` 不给任务 = 只加载 + 打印状态 + 落盘，见 `src/main.rs` 会话模式那段的空任务分支）。

mod common;

use common::{Sandbox, read};

#[test]
fn setup_bootstraps_the_isolated_data_root() {
    let sandbox = Sandbox::new("setup");

    let out = sandbox.run(&["setup"]);
    // `pie setup` 的契约：成功时**一个字节都不打**（要的就是安静），只有真出错才走 stderr。
    out.assert_quiet_ok("`pie setup`");
    assert!(
        out.stderr.trim().is_empty(),
        "`pie setup` 成功时不该有 stderr：{}",
        out.detail()
    );

    // 落点必须是我们给的 `PIE_HOME`（不是 `~/.pie`、也不是 `<cwd>/.pie`）。
    let config = sandbox.home.join("config.toml");
    let memory = sandbox.home.join("memory.md");
    assert!(
        config.is_file(),
        "`pie setup` 该写出 {}：{}",
        config.display(),
        out.detail()
    );
    assert!(
        memory.is_file(),
        "`pie setup` 该写出全局记忆 {}",
        memory.display()
    );
    let text = read(&config);
    assert!(
        text.contains("model = ") && text.contains("base_url = "),
        "默认配置文件里该有 model / base_url：\n{text}"
    );
}

#[test]
fn child_config_file_and_workspace_do_not_override_inherited_storage() {
    let sandbox = Sandbox::new("task-storage");
    sandbox.write_session("from-parent", &sandbox.cwd(), "parent");
    let global = sandbox.root.join("global");
    let other = sandbox.root.join("other");
    let snapshot = sandbox.work.join("config.toml");
    std::fs::write(&snapshot, "model = 'child'").unwrap();
    let output = sandbox
        .pie(&[
            "-c",
            snapshot.to_str().unwrap(),
            "-w",
            ".",
            "sessions",
            "--json",
        ])
        .env("PIE_HOME", &other)
        .env("PIE_TASK_PARENT", "parent")
        .env("PIE_TASK_ROOT", &sandbox.home)
        .env("PIE_TASK_GLOBAL", &global)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows[0]["id"], "from-parent");
    assert!(global.join("memory.md").is_file());
    assert!(!other.exists());
}

#[test]
fn handmade_session_is_listed_by_sessions_and_json() {
    let sandbox = Sandbox::new("list");
    // 手造最小会话：一行 header + 一条 user 消息（形状抄的真实 `.pie/sessions/*/session.jsonl`）。
    let file = sandbox.write_session("hand-made", &sandbox.cwd(), "手造的最小会话");
    assert!(file.is_file());

    let out = sandbox.run(&["sessions"]);
    assert_eq!(out.code, 0, "`pie sessions` 该成功：{}", out.detail());
    assert!(
        out.stdout.contains("hand-made"),
        "列表里该有会话 id：{}",
        out.detail()
    );
    assert!(
        out.stdout.contains("turns=1") && out.stdout.contains("api_calls=0"),
        "该数出 1 轮用户消息、0 次 API：{}",
        out.detail()
    );
    assert!(
        out.stdout.contains("手造的最小会话"),
        "该把首个用户消息当标题打出来：{}",
        out.detail()
    );

    // `--json` 是同一份数据（`sessions_main` 只换序列化）：给脚本用的稳定面。
    let json = sandbox.run(&["sessions", "--json"]);
    assert_eq!(
        json.code,
        0,
        "`pie sessions --json` 该成功：{}",
        json.detail()
    );
    for needle in [
        "\"id\": \"hand-made\"",
        "\"turns\": 1",
        "\"api_calls\": 0",
        "\"first_query\": \"手造的最小会话\"",
    ] {
        assert!(
            json.stdout.contains(needle),
            "`sessions --json` 里该有 `{needle}`：{}",
            json.detail()
        );
    }
}

#[test]
fn legacy_trashed_sessions_stay_out_of_the_catalog_and_resume() {
    let s = Sandbox::new("legacy-trashed");
    let file = s.write_session("old-hidden", &s.cwd(), "removed");
    let before = read(&file);
    std::fs::write(file.parent().unwrap().join(".trashed"), "").unwrap();
    let list = s.run(&["sessions", "--json"]);
    assert_eq!(list.code, 0, "{}", list.detail());
    assert!(!list.stdout.contains("old-hidden"));
    let resume = s.run(&["-r"]);
    assert_eq!(resume.code, 0, "{}", resume.detail());
    assert!(!resume.stderr.contains("old-hidden"));
    assert_eq!(read(&file), before);
}

#[test]
fn session_flag_accepts_the_journal_path() {
    let sandbox = Sandbox::new("session-log-path");
    let path = sandbox.write_session("from-file", &sandbox.cwd(), "hello");
    let out = sandbox.run(&["-s", path.to_str().unwrap()]);
    assert_eq!(out.code, 0, "{}", out.detail());
    assert!(out.stderr.contains("from-file"), "{}", out.detail());
    assert_eq!(read(&path).matches("\"type\":\"message/user\"").count(), 1);
}

#[test]
fn resume_adopts_the_handmade_session_instead_of_opening_a_new_one() {
    let sandbox = Sandbox::new("resume-hit");
    let path = sandbox.write_session("hand-made", &sandbox.cwd(), "接着上次那条");
    let before = read(&path);

    // 空任务的 `-r`（非交互）：只加载 + 打印会话状态 + 落盘，不发任何请求。
    let out = sandbox.run(&["-r"]);
    assert_eq!(out.code, 0, "`pie -r` 该成功：{}", out.detail());
    assert!(
        out.stdout.trim().is_empty(),
        "会话状态走 stderr，stdout 该是空的：{}",
        out.detail()
    );
    assert!(
        out.stderr.contains("[session]"),
        "该打印会话状态：{}",
        out.detail()
    );
    assert!(
        out.stderr.contains("hand-made"),
        "该认出**手造的那条**（而不是新开一条 chat-*）：{}",
        out.detail()
    );
    assert!(
        out.stderr.contains("1 轮历史"),
        "该按 header + user 消息数出 1 轮：{}",
        out.detail()
    );

    // 没有多出第二条会话：`-r` 是「接上次」，不是「再开一条」。
    let dirs = session_dirs(&sandbox);
    assert_eq!(dirs, vec!["hand-made".to_string()], "会话根下只该有那一条");

    // 账本只追加不改写：header 还在第 1 行，且有 `usage` 记录（`calls` 仍是 0 = 没发请求）。
    let after = read(&path);
    assert!(
        before.lines().next() == after.lines().next(),
        "第 1 行 header 不该被改写：\n{after}"
    );
    assert!(
        after.starts_with(&before),
        "session.jsonl 是 append-only，旧内容该是前缀：\n{after}"
    );
    assert!(
        after.contains("\"type\":\"session/usage\""),
        "跑过一次该留下 usage 账：\n{after}"
    );
    assert!(
        after.contains("\"calls\":0"),
        "没调模型，API 调用数该是 0：\n{after}"
    );
    // 关键：**没有新增用户消息** = 真的没走回合循环（没有联网问模型）。
    assert_eq!(
        after.matches("\"type\":\"message/user\"").count(),
        1,
        "不该多出 user 消息（那就是真跑了一轮）：\n{after}"
    );
}

#[test]
fn resume_ignores_a_session_from_another_directory() {
    let sandbox = Sandbox::new("resume-miss");
    let other = sandbox.root.join("elsewhere");
    std::fs::create_dir_all(&other).expect("建另一个目录");
    let other_cwd = std::fs::canonicalize(&other)
        .expect("规范化")
        .display()
        .to_string();
    // cwd 对不上就是「别的项目的对话」：`-r` 不许跨项目凑数，只按 cwd / 项目根找。
    let path = sandbox.write_session("someone-else", &other_cwd, "别处的对话");
    let before = read(&path);

    let out = sandbox.run(&["-r"]);
    assert_eq!(out.code, 0, "`pie -r` 该成功：{}", out.detail());
    assert!(
        out.stderr.contains("没有") && out.stderr.contains("开一个新会话"),
        "该明确说「这里没有历史，新开一条」：{}",
        out.detail()
    );
    assert!(
        out.stderr.contains("chat-"),
        "该报出新会话的路径：{}",
        out.detail()
    );
    // 别处那条一动不动（一个字都没被读进去改写）。
    assert_eq!(read(&path), before, "不该碰别的 cwd 的会话文件");
    // 会话根下多出一条新的（它自己那条），原来那条还在。
    let dirs = session_dirs(&sandbox);
    assert_eq!(dirs.len(), 2, "该是「新建的那条 + 别处那条」：{dirs:?}");
    assert!(
        dirs.iter().any(|d| d == "someone-else") && dirs.iter().any(|d| d.starts_with("chat-")),
        "两条都是谁：{dirs:?}"
    );
}

/// 会话根下的目录名（排好序，方便断言；`sessions/.staging` 之类是暂存区，不算会话）。
fn session_dirs(sandbox: &Sandbox) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(sandbox.sessions())
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}
