//! 三组 CLI 端到端用例共用的脚手架：一次性沙箱 + 跑 `pie` 二进制的命令包装。
//!
//! 这里有两条硬约束，都写在 [`Sandbox::pie`] 里：
//!
//!   1. **不发网络请求**：用例只走「不调模型」的路径（`--version` / `--help` / `setup` /
//!      `sessions` / 空任务的 `-s` `-r`），并且把宿主环境里可能让请求真发出去的
//!      `OPENAI_API_KEY` / `OPENAI_BASE_URL` 一律清掉 —— 万一哪天某条路径走岔了，
//!      也是「没有 key」地失败，而不是真去烧 token；
//!   2. **不读宿主的账**：`PIE_HOME` / `PIE_CONFIG_FILE` 全部钉进沙箱，`PIE_TASK_*`
//!      也清掉 —— 那些是 `task spawn` 传给子 agent 的，被继承下来会把「派我的那句话」
//!      写进被验的会话账本（`Session::announce` 会照抄进 `custom{runtime}`）。
//!
//! 清理靠 [`Sandbox`] 的 `Drop`：用例 panic 时也会删（unwind 会跑析构）。

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

/// 被测二进制：cargo 给集成测试注入的绝对路径（不依赖 `PATH`，也不用 `cargo run`）。
pub const BIN: &str = env!("CARGO_BIN_EXE_pie");

/// 每个子进程都要清掉的环境变量（理由见本文件头）。
const DROP_ENV: &[&str] = &[
    // `task spawn` 递下来的身份：继承下来会污染被验会话的账本
    "PIE_TASK_PROMPT",
    "PIE_TASK_TOOLS",
    "PIE_TASK_MODE",
    "PIE_TASK_ROOT",
    "PIE_TASK_GLOBAL",
    "PIE_TASK_PARENT",
    "PIE_TASK_AGENT",
    // 真 key / 真端点：用例一律不调模型，走岔了也要「没 key」地失败
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    // 宿主指定的配置文件 / 日志出口
    "PIE_CONFIG_FILE",
    "PIE_LOG",
];

/// 一次性沙箱：`<temp>/pie-e2e-<tag>-<pid>-<n>/`，`home/` 是数据根、`work/` 是子进程 cwd。
pub struct Sandbox {
    /// 沙箱根（`Drop` 时整棵删掉）。
    pub root: PathBuf,
    /// 数据根（子进程的 `PIE_HOME`）。
    pub home: PathBuf,
    /// 工作目录（子进程的 cwd —— 会话 header 里记的就是它的规范化形态）。
    pub work: PathBuf,
}

impl Sandbox {
    /// 建一个空沙箱：只有 `root/` 与 `work/`，`home/` **故意不建**
    /// （这样「`--version` 一个字节都不落盘」这类断言才有意义）。
    pub fn new(tag: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("pie-e2e-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("work");
        std::fs::create_dir_all(&work).expect("建沙箱工作目录");
        Self {
            home: root.join("home"),
            root,
            work,
        }
    }

    /// 子进程 cwd 的**规范化**字符串：`/tmp` 在 macOS 上真实是 `/private/tmp`，
    /// 而 `pie` 拿 `current_dir()` 去比会话 header 里的 `cwd` —— 手造会话时得给这个。
    pub fn cwd(&self) -> String {
        std::fs::canonicalize(&self.work)
            .expect("规范化沙箱工作目录")
            .display()
            .to_string()
    }

    /// 会话根（`<PIE_HOME>/sessions`）。
    pub fn sessions(&self) -> PathBuf {
        self.home.join("sessions")
    }

    /// 某个会话的真相文件。
    pub fn session_file(&self, name: &str) -> PathBuf {
        self.sessions().join(name).join("session.jsonl")
    }

    /// 手造一个最小会话：一行 header + 一条 user 消息（格式对齐 `src/entry.rs`，
    /// 字段形状抄的是真实 `.pie/sessions/*/session.jsonl` 的第一/第三条）。
    ///
    /// `cwd` 给 [`Self::cwd`] 才会被 `pie -r` 认成「这个目录的上次」。
    pub fn write_session(&self, name: &str, cwd: &str, user_msg: &str) -> PathBuf {
        let path = self.session_file(name);
        std::fs::create_dir_all(path.parent().expect("会话目录")).expect("建会话目录");
        // 逐段推，别用嵌套 `format!`：转义括号数一遍就容易错一位。
        let mut text = String::new();
        text.push_str("{\"type\":\"session/header\",\"format\":4,\"id\":");
        text.push_str(&json_str(name));
        text.push_str(",\"timestamp\":\"2026-12-11T10:00:00.000\",\"cwd\":");
        text.push_str(&json_str(cwd));
        text.push_str("}\n");
        text.push_str(
            "{\"type\":\"message/user\",\"id\":\"e1\",\"timestamp\":\"2026-12-11T10:00:01.000\",\
             \"content\":",
        );
        text.push_str(&json_str(user_msg));
        text.push_str("}\n");
        std::fs::write(&path, text).expect("写会话文件");
        path
    }

    /// 造一条命令：cwd = [`Self::work`]，`PIE_HOME` = [`Self::home`]，宿主的环境变量清干净。
    pub fn pie(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .current_dir(&self.work)
            .env("PIE_HOME", &self.home)
            .env("PIE_RELAY", "off")
            // 子进程读不到宿主的 stdin：非交互形态（`pie` 无任务 + 非 tty → 退出码 2 /
            // `-r` 无任务 → 只打印会话状态，这两条正是我们要验的）
            .stdin(Stdio::null());
        for key in DROP_ENV {
            cmd.env_remove(key);
        }
        cmd
    }

    /// 跑一条命令，收集退出码与输出。
    pub fn run(&self, args: &[&str]) -> Out {
        let output = self.pie(args).output().expect("跑 pie");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// 一次子进程的收获。
pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    /// 断言辅助里带上子进程的原话 —— 否则 `assert_eq!(code, 0)` 只报一个数字，
    /// 看不到 `pie` 到底抱怨了什么。
    pub fn detail(&self) -> String {
        format!(
            "\n  exit = {}\n  --- stdout ---\n{}\n  --- stderr ---\n{}",
            self.code,
            indent(&self.stdout),
            indent(&self.stderr),
        )
    }

    /// 退出码 + stdout 都干净（只用于「成功且不许往 stdout 写字节」的命令）。
    pub fn assert_quiet_ok(&self, what: &str) {
        assert_eq!(self.code, 0, "{what} 该成功：{}", self.detail());
        assert!(
            self.stdout.trim().is_empty(),
            "{what} 成功时不该往 stdout 写字节：{}",
            self.detail()
        );
    }
}

/// 读一个文件（用例里到处要用，失败信息带上路径）。
pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("读不了 {}: {e}", path.display()))
}

/// 极简 JSON 字符串转义（只够造会话文件用：不依赖 serde，也不引 dev-dependency）。
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|l| format!("    {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}
