//! 组 1：`pie --version` / `pie --help`（**纯解析路径**：不读配置、不建目录、不联网）。
//!
//! 为什么这三条最值得钉：它们是所有 shell 包装、`pie --help | grep` 类脚本、以及
//! 打包脚本唯一依赖的稳定面 —— 子命令改名 / 参数改名时，这里会立刻红。
//! 另一条隐性契约：`--version` 必须在 `Storage::from_env()` **之前**退出（clap 的
//! `parse()` 直接 exit），所以它不该在任何地方建出数据根。

mod common;

use common::Sandbox;

#[test]
fn version_prints_the_crate_version_and_writes_nothing_to_disk() {
    let sandbox = Sandbox::new("version");
    let want = format!("pie {}", env!("CARGO_PKG_VERSION"));

    // 长短两种写法都得能用（脚本里两种都有人在用）。
    for flag in ["--version", "-V"] {
        let out = sandbox.run(&[flag]);
        assert_eq!(out.code, 0, "`pie {flag}` 该退出 0：{}", out.detail());
        assert_eq!(
            out.stdout.trim(),
            want,
            "`pie {flag}` 的版本行该是 `{want}`：{}",
            out.detail()
        );
        assert!(
            out.stderr.trim().is_empty(),
            "`pie {flag}` 不该往 stderr 写字节：{}",
            out.detail()
        );
    }

    // 版本号走的是 crate 元数据 → 与 Cargo.toml 必然一致；顺手确认它不是写死的旧串。
    assert!(
        !env!("CARGO_PKG_VERSION").is_empty(),
        "CARGO_PKG_VERSION 不该为空"
    );
    // clap 在解析完参数就 exit，没走到 `Storage::from_env()`：数据根一个都不该建出来。
    assert!(
        !sandbox.home.exists(),
        "`--version` 不该建数据根 {}",
        sandbox.home.display()
    );
}

#[test]
fn help_lists_the_subcommands_and_the_main_flags() {
    let sandbox = Sandbox::new("help");
    let out = sandbox.run(&["--help"]);
    assert_eq!(out.code, 0, "`pie --help` 该退出 0：{}", out.detail());

    // 三块都要在：用法行、子命令表、几个关键选项（`-r` / `-s` 是会话形态的入口）。
    for needle in [
        "Usage: pie",
        "Commands:",
        "setup",
        "files",
        "sessions",
        "  app ",
        "  cu ",
        "  mcp ",
        "  server ",
        "-r, --resume",
        "-s, --session",
        "-V, --version",
    ] {
        assert!(
            out.stdout.contains(needle),
            "`pie --help` 里该有 `{needle}`：{}",
            out.detail()
        );
    }
    assert!(
        out.stderr.trim().is_empty(),
        "`pie --help` 不该往 stderr 写字节：{}",
        out.detail()
    );
    // 帮助不碰磁盘（同上：`--version` 那条的姊妹断言）。
    assert!(
        !sandbox.home.exists(),
        "`--help` 不该建数据根 {}",
        sandbox.home.display()
    );

    // `pie help` 与 `--help` 是同一条路（clap 的 help 子命令）—— 给只记 `man` 风格的人留的入口。
    let bare = sandbox.run(&["help"]);
    assert_eq!(bare.code, 0, "`pie help` 该退出 0：{}", bare.detail());
    assert!(
        bare.stdout.contains("Usage: pie") && bare.stdout.contains("Commands:"),
        "`pie help` 该打印顶层帮助：{}",
        bare.detail()
    );
}

#[cfg(unix)]
#[test]
fn app_resolves_sibling_then_path_and_forwards_arguments() {
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    let sandbox = Sandbox::new("app");
    let root = sandbox.root.canonicalize().unwrap();
    let pie = root.join("pie");
    if fs::hard_link(common::BIN, &pie).is_err() {
        fs::copy(common::BIN, &pie).unwrap();
    }
    let run = || {
        let mut cmd = Command::new(&pie);
        cmd.current_dir(&sandbox.work)
            .env("PATH", &sandbox.work)
            .env("PIE_HOME", &sandbox.home)
            .env_remove("PIE_BIN");
        cmd
    };
    let missing = run().arg("app").output().unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("pie-app"));

    let install = |dir: &std::path::Path, name: &str, label: &str| {
        let stub = dir.join(name);
        fs::write(
            &stub,
            format!(
                r#"#!/bin/sh
if [ -n "$DETACH_TEST" ]; then
    printf '%s\n' {label} "$PIE_BIN" "$#" "$@" > "$DETACH_TEST"
    i=0
    while [ ! -f release ] && [ "$i" -lt 100 ]; do
        /bin/sleep 0.05
        i=$((i+1))
    done
    if [ ! -f release ]; then echo timeout > timeout; fi
    echo done > done
else
    printf '%s\n' {label} "$PIE_BIN" "$#" "$@"
fi
exit 42
"#
            ),
        )
        .unwrap();
        fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
    };
    install(&sandbox.work, "pie-app", "path");
    for (args, expected) in [
        (vec!["app", "--tools", ""], "2\n--tools\n\n"),
        (vec!["desktop"], "0\n"),
    ] {
        let out = run()
            .env("DETACH_TEST", "args")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(out.stdout.is_empty() && out.stderr.is_empty());
        // A foreground child (or inherited output pipe) would block output() until timeout.
        fs::write(sandbox.work.join("release"), "").unwrap();
        let done = sandbox.work.join("done");
        for _ in 0..500 {
            if done.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(done.exists() && !sandbox.work.join("timeout").exists());
        assert_eq!(
            fs::read_to_string(sandbox.work.join("args")).unwrap(),
            format!("path\n{}\n{expected}", pie.display())
        );
        fs::remove_file(done).unwrap();
        fs::remove_file(sandbox.work.join("release")).unwrap();
    }
    assert_eq!(
        run()
            .args(["app", "--tools"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(42)
    );
    install(&root, "pie-cu", "cu");
    let out = run()
        .args(["--tools", "core", "cu", "--help"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(42));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("cu\n{}\n1\n--help\n", pie.display())
    );

    install(&root, "pie-app", "sibling");
    let out = run()
        .env("PIE_BIN", "/custom/pie")
        .args(["--tools", "core,task", "app", "--help"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(42));
    assert_eq!(
        out.stdout,
        b"sibling\n/custom/pie\n3\n--tools\ncore,task\n--help\n"
    );
    assert!(!sandbox.home.exists());
}

#[test]
fn sessions_subcommand_help_documents_its_flags() {
    let sandbox = Sandbox::new("sessions-help");
    let out = sandbox.run(&["sessions", "--help"]);
    assert_eq!(
        out.code,
        0,
        "`pie sessions --help` 该退出 0：{}",
        out.detail()
    );
    for needle in ["Usage: pie sessions", "--limit", "--all", "--json"] {
        assert!(
            out.stdout.contains(needle),
            "`pie sessions --help` 里该有 `{needle}`：{}",
            out.detail()
        );
    }
    // 帮助不该建数据根（同第一条）。
    assert!(
        !sandbox.home.exists(),
        "`pie sessions --help` 不该建数据根 {}",
        sandbox.home.display()
    );
}
