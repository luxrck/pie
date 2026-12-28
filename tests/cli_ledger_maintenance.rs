//! 组 3：`pie -s <名>` 起一次**会话**（不发请求）→ 账本落盘可见，以及几个不需要模型的
//! 维护 / 用法错误路径。
//!
//! 为什么是这几条：本来想验的是「`pie exec` 起内核 → 账本可见」，但 CLI **没有** `exec`
//! 子命令（`exec` 是给模型用的**工具**，见 `src/tools/exec.rs`，要真 Python 解释器），也没有
//! `context` 维护命令 —— `Cmds` 只有 `setup` / `files` / `sessions` 三个。所以换成了
//! 同一件事的**可离线那一半**：空任务的 `-s` 会真的把会话骨架写进 `session.jsonl`
//! （system 消息 / usage / session/state (runtime) 带 pid），但**一个请求都不发**；
//! 于是「起会话 → 账本可见」这一整段（建目录、写账本、`sessions` 读回来）都被覆盖。

mod common;

use std::process::Stdio;

use common::{Sandbox, read};

#[test]
fn session_flag_writes_a_ledger_with_runtime_and_usage() {
    let sandbox = Sandbox::new("ledger");

    // 要拿到子进程 pid 才能断言账本里记的是**它** —— 所以 spawn 而不是 run。
    let mut cmd = sandbox.pie(&["-s", "ledger"]);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = cmd.spawn().expect("跑 `pie -s ledger`");
    let pid = child.id();
    let output = child.wait_with_output().expect("等 `pie -s ledger`");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(
        output.status.code(),
        Some(0),
        "`pie -s ledger` 该成功\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert!(
        stdout.trim().is_empty(),
        "会话状态走 stderr，stdout 该是空的：{stdout}"
    );
    assert!(
        stderr.contains("[session]") && stderr.contains("ledger"),
        "该打印会话路径与状态：{stderr}"
    );

    let path = sandbox.session_file("ledger");
    let text = read(&path);
    let header = text.lines().next().unwrap_or_default();
    // 第 1 行是 header：`type` 判别位 + `format: 4` + id + **cwd 就是进程 cwd**。
    assert!(
        header.contains("\"type\":\"session/header\"") && header.contains("\"format\":4"),
        "第 1 行该是 header：{header}"
    );
    assert!(
        header.contains("\"id\":\"ledger\""),
        "header 的 id 该是会话名：{header}"
    );
    assert!(
        header.contains(&format!("\"cwd\":\"{}\"", sandbox.cwd())),
        "header 的 cwd 该是子进程 cwd {}：{header}",
        sandbox.cwd()
    );

    // 账本里该看得见这次「起会话」：system 消息 + usage + session/state (runtime)（带 pid）。
    // （`llm_change` 只在 `/model` / `/thinking` 真切换时才写，不再在建会话时写一条默认值。）
    for needle in [
        "\"type\":\"message/system\"",
        "\"type\":\"session/usage\"",
        "\"owner\":\"runtime\"",
    ] {
        assert!(text.contains(needle), "账本该有 `{needle}`：\n{text}");
    }
    assert!(
        text.contains(&format!("\"pid\":{pid}")),
        "runtime 记录该写子进程 pid {pid}：\n{text}"
    );
    assert!(
        text.contains("\"calls\":0"),
        "没调模型，API 调用数该是 0：\n{text}"
    );
    // 关键：没有 user 消息 = 没跑回合、没联网问模型。
    assert!(
        !text.contains("\"role\":\"user\""),
        "空任务不该产生 user 消息：\n{text}"
    );

    // 账本写对之后，`sessions` 该把它读回来（目录名 = 会话 id = header 的 id）。
    let json = sandbox.run(&["sessions", "--json"]);
    assert_eq!(
        json.code,
        0,
        "`pie sessions --json` 该成功：{}",
        json.detail()
    );
    for needle in ["\"id\": \"ledger\"", "\"turns\": 0", "\"api_calls\": 0"] {
        assert!(
            json.stdout.contains(needle),
            "`sessions --json` 里该有 `{needle}`：{}",
            json.detail()
        );
    }
}

#[test]
fn another_cli_cannot_write_a_leased_session() {
    let sandbox = Sandbox::new("ledger-lease");
    let path = sandbox.write_session("shared", &sandbox.cwd(), "first");
    let before = read(&path);
    let lease = std::fs::File::create(path.with_file_name(".running")).unwrap();
    lease.lock().unwrap();
    let out = sandbox.run(&["-s", "shared"]);
    assert_ne!(out.code, 0, "{}", out.detail());
    assert_eq!(read(&path), before);
    drop(lease);
    sandbox
        .run(&["-s", "shared"])
        .assert_quiet_ok("释放租约后可恢复");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn interactive_resume_checks_the_lease_before_entering_the_tui() {
    use std::fs::File;
    use std::os::fd::FromRawFd;

    let sandbox = Sandbox::new("tty-lease");
    let path = sandbox.write_session("shared", &sandbox.cwd(), "first");
    let before = read(&path);
    let lease = File::create(path.with_file_name(".running")).unwrap();
    lease.lock().unwrap();
    for args in [&["-r"][..], &["-s", "shared"]] {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty 写入两个有效的 fd 输出槽。只在成功后各接管一次。
        let (_master, slave) = unsafe {
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut()
                ),
                0
            );
            (File::from_raw_fd(master), File::from_raw_fd(slave))
        };
        let mut child = sandbox
            .pie(args)
            .stdin(slave)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("租约被占时不应进入 TUI");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains("无法独占写入会话"), "{err}");
        assert_eq!(read(&path), before);
    }
}

#[test]
fn resume_appends_to_the_existing_ledger_without_growing_the_session_set() {
    let sandbox = Sandbox::new("ledger-append");
    let path = sandbox.session_file("ledger");
    sandbox
        .run(&["-s", "ledger"])
        .assert_quiet_ok("`pie -s ledger`");
    let first = read(&path);

    let out = sandbox.run(&["-r"]);
    assert_eq!(out.code, 0, "`pie -r` 该成功：{}", out.detail());
    assert!(
        out.stderr.contains("ledger"),
        "`-r` 该接着 ledger（同 cwd 的上次）：{}",
        out.detail()
    );

    let second = read(&path);
    // append-only：第二次运行只往后追加（`usage` / `custom` 这类记账 entry）。
    assert!(
        second.starts_with(&first),
        "`-r` 不该改写已有账本，只该追加：\n{second}"
    );
    assert_eq!(
        second.matches("\"role\":\"user\"").count(),
        0,
        "空任务的 `-r` 不该产生 user 消息（那就是真跑了一轮）：\n{second}"
    );
    // 也没多开一条会话 —— 会话根下仍只有 ledger。
    let mut dirs: Vec<String> = std::fs::read_dir(sandbox.sessions())
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    dirs.sort();
    assert_eq!(dirs, vec!["ledger".to_string()], "会话根下只该有 ledger");
}

#[test]
fn empty_root_listing_says_there_are_no_sessions() {
    let sandbox = Sandbox::new("empty-list");

    let text = sandbox.run(&["sessions"]);
    assert_eq!(text.code, 0, "`pie sessions` 该成功：{}", text.detail());
    assert!(
        text.stdout.contains("暂无会话") && text.stdout.contains("sessions"),
        "空数据根该说「暂无会话」并指出目录：{}",
        text.detail()
    );

    let json = sandbox.run(&["sessions", "--json"]);
    assert_eq!(
        json.code,
        0,
        "`pie sessions --json` 该成功：{}",
        json.detail()
    );
    assert_eq!(
        json.stdout.trim(),
        "[]",
        "空数据根的 JSON 该是 []：{}",
        json.detail()
    );
}

#[test]
fn setup_is_idempotent_and_never_overwrites_user_edits() {
    let sandbox = Sandbox::new("setup-twice");
    sandbox.run(&["setup"]).assert_quiet_ok("`pie setup`");

    // 用户改过的两处：配置文件加一行注释、记忆里写一句自己的。
    let config = sandbox.home.join("config.toml");
    let memory = sandbox.home.join("memory.md");
    let config_edit = format!("{}\n# 用户自己加的注释\n", read(&config));
    std::fs::write(&config, &config_edit).expect("改配置");
    let memory_edit = format!("{}\n- 只在本地留的一句\n", read(&memory));
    std::fs::write(&memory, &memory_edit).expect("改记忆");

    // 再跑一次：只补缺的，已有的一律不动（里面可能有 key 与记忆）。
    let again = sandbox.run(&["setup"]);
    again.assert_quiet_ok("第二次 `pie setup`");
    assert_eq!(read(&config), config_edit, "`setup` 不该覆盖已有配置");
    assert_eq!(read(&memory), memory_edit, "`setup` 不该覆盖已有记忆");
}

#[test]
fn missing_task_in_a_non_tty_is_a_usage_error() {
    let sandbox = Sandbox::new("no-task");
    // 非交互（stdin 是 null）+ 没任务：一行到 stderr + 退出码 2，stdout 不许被污染。
    let out = sandbox.run(&[]);
    assert_eq!(out.code, 2, "该退出 2：{}", out.detail());
    assert!(
        out.stdout.trim().is_empty(),
        "这种用法错误不该往 stdout 写字节（管道要能直接用）：{}",
        out.detail()
    );
    assert!(
        out.stderr.contains("请提供任务描述"),
        "该给一句人话：{}",
        out.detail()
    );
    // 提前失败：会话一条都没建（更没发请求）。
    assert!(
        !sandbox.sessions().exists(),
        "用法错误不该建会话根 {}",
        sandbox.sessions().display()
    );
}

#[test]
fn removed_cwd_flag_points_at_the_replacements() {
    let sandbox = Sandbox::new("removed-cwd");
    let out = sandbox.run(&["--cwd", sandbox.work.to_str().expect("路径是 UTF-8")]);
    assert_eq!(out.code, 2, "该退出 2：{}", out.detail());
    assert!(
        out.stderr.contains("--cwd 已移除"),
        "该说清这个参数已移除：{}",
        out.detail()
    );
    // 报错要能指路：项目根 / 数据根各用什么替代。
    assert!(
        out.stderr.contains("-w") && out.stderr.contains("PIE_HOME"),
        "该指出去哪儿替代：{}",
        out.detail()
    );
    // 还在 `Config::load` 之前就退出了：一个目录都不该建。
    assert!(
        !sandbox.home.exists(),
        "`--cwd` 报错不该建数据根 {}",
        sandbox.home.display()
    );
}

#[test]
fn exec_is_a_tool_not_a_subcommand() {
    let sandbox = Sandbox::new("no-exec");
    // 记一笔「为什么没有 `pie exec -e '…'`」：`exec` 只是内置**工具**名（见 `src/tools/exec.rs`），
    // 不是子命令，所以 `-e` 会被当成多余参数由 clap 拒掉 —— 退出 2，且**不会**把它当任务
    // 交给模型（这条断言就是「没联网」的护栏：真被当任务就会有一条 outbound 请求）。
    let out = sandbox.run(&["exec", "-e", "1+1"]);
    assert_eq!(out.code, 2, "该被 clap 拒掉（退出 2）：{}", out.detail());
    assert!(
        out.stderr.contains("unexpected argument"),
        "该报多余参数：{}",
        out.detail()
    );
    assert!(!sandbox.sessions().exists(), "不该建出会话（更不该发请求）");
}

#[test]
fn resident_without_a_prompt_waits_for_mail() {
    let sandbox = Sandbox::new("empty-resident");
    let mut child = sandbox
        .pie(&["--resident", "-s", "resident"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let path = sandbox.session_file("resident");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !path.is_file() && std::time::Instant::now() < until {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    let running = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let _ = child.wait();
    assert!(path.is_file() && running);
    assert!(!read(&path).contains(r#""role":"user""#));
}
