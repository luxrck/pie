//! pie —— 极简 agent harness（YOLO，内置 read / edit / writ / bash / exec）的 CLI 入口。
//!
//! 这里只做参数解析与分发：一次性（子 agent）/ 会话 / TUI 三种形态，外加 `sessions` /
//! `context` / `files` / `setup` 维护类子命令。核心逻辑都在 `pie` 库（见 `src/lib.rs`）。

// 这里换成对 lib 的引用（核心层已提成 `pie` 库，CLI 只是它的一个消费者）。
// ⚠ 模块声明在 `src/lib.rs`，别在这里再写 `mod xxx;`——那会变成两份独立的编译单元。
use std::io::{IsTerminal, Write};
use std::net::SocketAddr;
use std::path::Path;

use clap::{Parser, Subcommand};
use serde_json::Value;

use pie::Pie;
use pie::llm::{LlmClient, Purpose, RequestOptions};
use pie::tools::{Registry, tools_from_spec};
use pie::{cli, config};

/// 一次性模式的输出格式（`text` / `json` / `transcript`）。
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// 只输出答案本身（stdout 能被 shell 直接接住）
    Text,
    /// 一行 JSON：`answer` / `session` / `usage`
    Json,
    /// 完整历史（`full_history()`）的 JSON，缩进 1
    Transcript,
}

#[derive(Parser, Debug)]
#[command(name = "pie", version, about = "pie 的 Rust 重构")]
struct Cli {
    /// 指定配置文件**或数据目录**：
    /// 给目录 → 读 `<dir>/config.toml`（缺了就报错），且会话/缓存/图片都落在该目录；
    /// 给文件 → 只换配置文件，数据目录仍按 PIE_HOME → <cwd>/.pie → ~/.pie
    #[arg(short = 'c', long = "config")]
    config: Option<std::path::PathBuf>,

    /// 本次运行的模型（覆盖配置，不持久化）
    #[arg(short = 'm', long)]
    model: Option<String>,

    /// 本次思考强度（off / none / low / medium / high / xhigh / max；`off` = `none`，覆盖配置，不持久化）
    #[arg(short = 't', long, value_parser = config::THINKING_LEVELS)]
    thinking: Option<String>,

    /// 每次请求为输出预留的 token（即 API 的 max_tokens；例：131072 / 128k / auto；覆盖配置）
    #[arg(long, alias = "max-tokens", value_name = "N")]
    reserved_tokens: Option<String>,

    /// 单回合最多问几次模型（**本次运行**的旋钮，不写进配置）
    #[arg(long)]
    max_steps: Option<usize>,

    /// 强制非流式（一次性 `complete`；同样只是本次运行的旋钮）
    #[arg(long)]
    no_stream: bool,

    /// 上下文 token 估算超过该值即自动压缩（覆盖软阈值，不持久化）
    #[arg(long)]
    auto_compact_threshold: Option<usize>,

    /// 「等不到数据」的秒数上限（建连 / 响应头 / 流式数据块间隔；不是总时长）
    #[arg(long)]
    timeout_seconds: Option<f64>,

    /// 请求重试次数（覆盖配置）
    #[arg(long)]
    max_retries: Option<usize>,

    /// 重试等待上限秒数（覆盖配置）
    #[arg(long)]
    max_retry_delay_seconds: Option<f64>,

    /// 指定项目根（提示词 `SYSTEM.md` / `AGENTS.md` / `MEMORY.md` 的 workspace）。
    /// 不给就自动从 cwd 往上找（`project_root_markers`，默认 `[".git"]`）
    #[arg(short = 'w', long = "workspace", value_name = "DIR")]
    workspace: Option<std::path::PathBuf>,

    /// （已移除）工具目录永远是进程 cwd —— 保留这个参数只为给一句人话报错
    #[arg(long, hide = true)]
    cwd: Option<std::path::PathBuf>,

    /// 替换默认基础提示（SYSTEM.md）：字面文本或 UTF-8 文件路径
    #[arg(long)]
    system_prompt: Option<String>,

    /// 追加到 system prompt（可重复；字面文本或 UTF-8 文件路径）
    #[arg(long = "append-system-prompt", action = clap::ArgAction::Append)]
    append_system_prompt: Vec<String>,

    /// 把 `MEMORY.md` / 全局记忆**从提示词里去掉**（覆盖配置 `memory`）。
    /// 一次性 subagent 不需要记忆，开着只是白烧 token
    #[arg(long = "no-memory")]
    no_memory: bool,

    /// 强制打开记忆（覆盖配置 `memory = false`）
    #[arg(long = "memory", conflicts_with = "no_memory")]
    memory: bool,

    /// 关闭自动摘要（覆盖配置 `[compaction]`）。
    #[arg(long = "no-compaction")]
    no_compaction: bool,

    /// 打开自动摘要，未配置 `[compaction]` 时使用默认参数
    #[arg(long = "compaction", conflicts_with = "no_compaction")]
    compaction: bool,

    /// 列出端点可用的模型 id
    #[arg(long)]
    models: bool,

    /// 限制可用工具（逗号分隔）。组名：`core` = 核心四件 + 动态工具，`hub` = 协作两件（board/task；递话用 `task send`，原来的 `mail` 已并入）；
    /// 其余内置名（read/edit/writ/bash/exec）逐个启用，插件工具名启用它，其余名字当 shell 子命令白名单
    /// （如 `--tools read,ls,grep` = read + 只允许 ls/grep 的受限 bash）
    #[arg(long)]
    tools: Option<String>,

    /// 恢复**上次**的会话继续（先同 cwd，再同项目根 workspace；都没有就新开，跨处接旧会话用 `-s`）；
    /// 不写这个就跑一次性模式（不落盘）
    #[arg(short = 'r', long = "resume")]
    resume: bool,

    /// 指定会话 id 或路径（已存在则载入，否则新建）
    #[arg(short = 's', long = "session")]
    session: Option<String>,

    /// **常驻模式**：跑完首轮后**不退出**，继续等 `inbox` 消息（谁都能递：父 agent / `mail` /
    /// 往 `<会话目录>/inbox.jsonl` 追加一行）。`task spawn mode=resident` 用它拉起。
    /// 输出不进 stdout：每轮回答落在 `session.jsonl`（订阅者用 `/tab task:<id>` 或 tail 看）。
    #[arg(long)]
    resident: bool,

    /// 一次性模式的输出格式：`text` = 只输出答案（默认）；
    /// `json` = 一行 JSON：`answer/session/usage`；`transcript` = 完整历史 JSON
    #[arg(long, value_name = "MODE", default_value = "text")]
    mode: Mode,

    /// 结束时把 `/stat` 报告打到 **stderr**（上下文占用 / 水位 / 压缩事件 / API 用量）
    #[arg(long)]
    stat: bool,

    /// 一次性任务（子 agent 模式；不写则从 stdin 读，stdin 也空才打印帮助）
    task: Vec<String>,

    #[command(subcommand)]
    command: Option<Cmd>,
}

fn server_addr(value: &str) -> Result<SocketAddr, &'static str> {
    let (host, port) = value.rsplit_once(':').unwrap_or(("", value));
    if host.is_empty() && port.is_empty() {
        return Err("请指定端口或本机地址");
    }
    let host = match host {
        "" | "localhost" => "127.0.0.1",
        host => host,
    };
    let port = if port.is_empty() { "0" } else { port };
    format!("{host}:{port}")
        .parse()
        .map_err(|_| "请使用端口或本机地址，如 8080、127.0.0.1:8080 或 [::1]:8080")
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 后台启动 pie-app，后续参数原样传给桌面端（如 --tools core,exec,task）
    #[command(alias = "desktop", disable_help_flag = true)]
    App {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// 打开 Dive 浮窗，传入任务时直接在终端执行
    #[command(disable_help_flag = true)]
    Dive {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// 启动 pie-cu，后续参数原样传给 Computer Use
    #[command(disable_help_flag = true)]
    Cu {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// 启动 stdio MCP 服务，默认按 [mcp].spec 导出
    Mcp {
        /// 列出扩展及启用数量，指定扩展时列出工具和启用状态
        #[arg(long)]
        list: bool,
        /// 扩展名，如 cu。多个名称用逗号分隔
        #[arg(value_name = "EXTENSIONS", value_delimiter = ',', num_args = 1)]
        extensions: Vec<String>,
    },
    /// 启动 JSON-RPC 服务，默认走 stdio，指定端口时启动本机 Web 服务
    #[command(override_usage = "pie server [host:][port]")]
    Server {
        /// 端口或本机地址（需要 web feature）。默认主机为 127.0.0.1，端口为 0 或省略时由系统分配
        #[arg(value_name = "host:port", value_parser = server_addr)]
        address: Option<SocketAddr>,
        /// SSH 客户端使用本机 Pie App，未运行时使用独立 stdio
        #[arg(long, conflicts_with = "address")]
        attach: bool,
        #[arg(long, hide=true, conflicts_with_all=["attach","address"])]
        app: bool,
    },
    /// 生成默认配置文件与全局记忆（已存在则原样保留）
    ///
    /// 落点跟配置层级同一条优先级：有 workspace（或 cwd 有 `.pie`）就写**作用域根**
    /// （`<ws>/.pie`），否则写全局根（`~/.pie`）。`--global` 强制全局根。
    Setup {
        /// 强制写到全局根（`~/.pie`），忽略 workspace / cwd 那一层
        #[arg(long)]
        global: bool,
    },
    /// 图片上传件维护
    Files {
        #[command(subcommand)]
        action: FilesAction,
    },
    /// 列出历史会话
    Sessions {
        /// 最多列出 N 个（默认 20）
        #[arg(short = 'l', long, default_value_t = 20)]
        limit: usize,
        /// 列出全部会话（忽略 --limit）
        #[arg(long)]
        all: bool,
        /// 输出 JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum FilesAction {
    /// 列出云端上传件（调 Files API `GET /files`；本地副本跟会话目录走，不由这个子命令管）
    List,
    /// 删掉一份云端上传件（之后那条历史里的图会降级成占位文本）
    Rm {
        /// 附件 id（`files list` 第一列，形如 `file-3f9a…`）
        id: String,
    },
    /// 把一个本地文件传到 Files API（打印 `file_id`；不写会话记录）
    Upload {
        /// 要上传的文件
        path: std::path::PathBuf,
        /// MIME 类型（缺省按扩展名推断）
        #[arg(long)]
        mime: Option<String>,
        /// 用途：`user_data` / `text_recognition` / `rich_layout_recognition`
        /// （缺省：PDF / Word / PowerPoint 听 `[files] purpose`，其余一律 `user_data`）
        #[arg(long, value_name = "PURPOSE")]
        purpose: Option<String>,
    },
}

// 只分离桌面窗口。帮助、版本和无效参数仍交给 pie-app 在前台输出。
fn opens_desktop(tools: Option<&str>, args: &[std::ffi::OsString]) -> bool {
    match args {
        [] => true,
        [flag] if tools.is_none() => flag.to_str().is_some_and(|s| s.starts_with("--tools=")),
        [flag, value] if tools.is_none() && flag == "--tools" => {
            value.to_str().is_some_and(|s| !s.starts_with('-'))
        }
        _ => false,
    }
}

fn launch_companion(
    binary: &str,
    tools: Option<&str>,
    args: &[std::ffi::OsString],
) -> std::io::Result<i32> {
    let pie = std::env::current_exe()?;
    let name = format!("{binary}{}", std::env::consts::EXE_SUFFIX);
    let launch = |path: &Path| {
        let mut cmd = std::process::Command::new(path);
        if std::env::var_os("PIE_BIN").is_none() {
            cmd.env("PIE_BIN", &pie);
        }
        if let Some(spec) = tools {
            cmd.arg("--tools").arg(spec);
        }
        cmd.args(args);
        if binary == "pie-app" && opens_desktop(tools, args) {
            use std::process::Stdio;
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(unix)]
            pie::tools::grouped(&mut cmd); // setsid，脱离控制终端
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                use std::os::windows::process::CommandExt;
                use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
                // Stdio::null 重定向了子进程的标准流，但 Windows 还会继承原管道句柄，
                // 让捕获输出的调用方一直等不到 EOF。CLI 启动完成就退出，无须恢复。
                for handle in [
                    std::io::stdin().as_raw_handle(),
                    std::io::stdout().as_raw_handle(),
                    std::io::stderr().as_raw_handle(),
                ] {
                    // SAFETY: 标准流持有这些句柄。无控制台时句柄可能无效，可忽略。
                    unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
                }
                cmd.creation_flags(0x0000_0008); // DETACHED_PROCESS
            }
            return cmd.spawn().map(|_| 0);
        }
        // 前台命令在 Unix 上直接替换进程，终端信号和退出状态交给子程序。
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            Err(cmd.exec())
        }
        #[cfg(not(unix))]
        {
            cmd.status().map(|status| status.code().unwrap_or(1))
        }
    };
    let sibling = pie.with_file_name(&name);
    if sibling.is_file() {
        return launch(&sibling);
    }
    launch(Path::new(&name))
}

fn main() {
    // OHOS 的 `getsockopt` 兜底不需要在这里装：`pie::arch::ohos::net` 是**同名符号定义**，
    // 链接期就把 tokio 那句调用接过去了（见该模块注释），没有初始化步骤、也没有顺序要求。

    let cli = Cli::parse();
    let companion = match &cli.command {
        Some(Cmd::App { args }) => Some(("pie-app", cli.tools.as_deref(), args)),
        Some(Cmd::Dive { args }) => Some(("pie-dive", None, args)),
        Some(Cmd::Cu { args }) => Some(("pie-cu", None, args)),
        _ => None,
    };
    if let Some((binary, tools, args)) = companion {
        let code = launch_companion(binary, tools, args).unwrap_or_else(|e| {
            eprintln!("无法启动 {binary}，请检查它是否位于 pie 同目录或 PATH 中。{e}");
            1
        });
        std::process::exit(code);
    }
    init_tracing(&cli);
    // CLI **自己**装叙事的出口（进度 / 流式 / 重试）：库只把 `Notice` 递出来，画是前端的事。
    // TUI 形态下由 TUI 自己装（它要画进 alternate screen），所以这里跳过 —— 判据同 `init_tracing`。
    let _progress_sink = if matches!(cli.command, Some(Cmd::Server { .. } | Cmd::Mcp { .. })) {
        None
    } else {
        init_progress_sink(&cli)
    };
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let code = rt.block_on(run(cli));
    std::process::exit(code);
}

/// 这次是不是**交互式 TUI**（没有任务 + 没有维护类子命令 + stdin 是 tty）。
///
/// 两个 `init_*` 共用这一条判据：TUI 形态下 stderr 是画布，库/CLI 都不能往里写字节。
fn is_tui(cli: &Cli) -> bool {
    cli.task.iter().all(|s| s.trim().is_empty())
        && cli.command.is_none()
        && !cli.models
        && !cli.resident
        && std::io::stdin().is_terminal()
}

/// CLI 的**叙事出口**：把库递出来的 `Notice`（进度 / 流式 / 重试）画到 stderr。
///
/// 为什么在 bin 里：库不该替调用方决定“在终端上画一行”—— TUI 画进 alternate screen、
/// CLI 就画在 stderr、Python SDK 什么都不画（要画用 `rich` 自己画）。所以那套
/// `\r\x1b[K` 就地刷新从这里起归 CLI 所有。
///
/// 返回的 `Guard` 要活到进程结束（drop 即卸载出口）。
fn init_progress_sink(cli: &Cli) -> Option<pie::ui::Guard> {
    if is_tui(cli) {
        return None;
    }
    Some(pie::ui::install(|msg| {
        // CLI 只关心叙事帧（结构化消息 / 对话框是 TUI 的事）
        if let pie::ui::Msg::Notice(notice) = msg {
            render_progress(&notice);
        }
    }))
}

/// stderr 是不是 tty —— 决定能不能“就地刷新一行”。
fn stderr_is_tty() -> bool {
    static TTY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TTY.get_or_init(|| std::io::stderr().is_terminal())
}

/// 当前“占着那一行”的进度：`(key, 写下去的正文)` —— 存正文是为了去重
/// （同一行同一个字不重写；告警把它擦掉后必须重画）。
fn open_line() -> &'static std::sync::Mutex<Option<(String, String)>> {
    static OPEN: std::sync::OnceLock<std::sync::Mutex<Option<(String, String)>>> =
        std::sync::OnceLock::new();
    OPEN.get_or_init(|| std::sync::Mutex::new(None))
}

/// 给 tty 上的那一行上色：把 `✓ ✗ ⚠ ↻` 标上色（只在 tty 路径上做）。
fn styled(text: &str) -> String {
    if !text.chars().any(|c| matches!(c, '✓' | '✗' | '⚠' | '↻')) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 32);
    for c in text.chars() {
        match c {
            '✓' => out.push_str("\x1b[32m✓\x1b[0m"),
            '✗' => out.push_str("\x1b[31m✗\x1b[0m"),
            '⚠' => out.push_str("\x1b[33m⚠\x1b[0m"),
            '↻' => out.push_str("\x1b[33m↻\x1b[0m"),
            _ => out.push(c),
        }
    }
    out
}

/// 画一条叙事帧：tty 上同一个 `key` **就地刷新一行**，重定向时**一行一条**。
fn render_progress(notice: &pie::ui::Notice) {
    use pie::ui::Notice;
    use std::io::Write;
    let (key, text) = match notice {
        Notice::Progress { key, text, .. } => (key, text.as_deref()),
        // 流式输出没有“一行”可言（那是 TUI 才有的事）：CLI 里丢掉
        Notice::Stream { .. } => return,
    };
    // 重定向到文件/管道：一行一条，绝不塞 `\r`（那是给终端看的）
    if !stderr_is_tty() {
        if let Some(text) = text.filter(|t| !t.is_empty()) {
            eprintln!("{text}");
        }
        return;
    }
    let mut err = std::io::stderr().lock();
    // 这里是 bin crate（只拿得到 `pie::` 的公开面），用不了 lib 内的 `sync::LockExt`——全仓
    // 只剩这一处裸样板，其余 140+ 处都是 `.lock_ok()`。
    let mut open = open_line().lock().unwrap_or_else(|e| e.into_inner());
    match text {
        // 刷新那一帧（同一个字不重写）
        Some(text) => {
            let text = styled(text);
            let same = open.as_ref().is_some_and(|(k, t)| k == key && t == &text);
            if !same {
                let _ = write!(err, "\r\x1b[K{text}");
                *open = Some((key.clone(), text));
            }
        }
        // 这串结束：换行定格
        None => {
            if open.as_ref().map(|(k, _)| k.as_str()) == Some(key.as_str()) {
                let _ = writeln!(err);
                *open = None;
            }
        }
    }
    let _ = err.flush();
}

/// 装 `tracing` 的出口（**只在非 TUI 形态**）：文本通知/诊断都走这儿。
///
/// 三条约定：
///   1. **不设 `PIE_LOG` 也装**：默认只放 `pie::notice`（info），并且**只要那行正文**
///      （不带 target / 级别 / 时间戳）—— 与以前 `eprintln!` 的逐字一样；
///   2. **TUI 形态下不装**：那是 raw mode + alternate screen，往 stderr 写字节会砸坏屏幕；
///      TUI 自己装一个只接 `pie::notice` 的 layer（`crate::tui::trace`）；
///   3. 库只发事件，装 subscriber 是应用的事（`pie` 作为库被别的程序用时同理）。
fn init_tracing(cli: &Cli) {
    // 交互式 TUI 会把 stderr 当画布用 → 不装（判据见 [`is_tui`]）。
    let tui = is_tui(cli);
    let spec = std::env::var("PIE_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty());
    if tui {
        if spec.is_some() {
            eprintln!("[pie] TUI 形态下不装 PIE_LOG 的 subscriber（要调试就用 --task/-p）");
        }
        return;
    }
    let builder = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        // 重定向到文件时别塞 ANSI（默认是“总是带上”）
        .with_ansi(std::io::stderr().is_terminal());
    let _ = match spec {
        // 用户显式给了 spec：照它过（通知那句由 `env_filter_spec` 拼好），带 target / 级别
        Some(spec) => {
            let filter =
                tracing_subscriber::EnvFilter::new(pie::notice::env_filter_spec(Some(&spec)));
            builder
                .with_env_filter(filter)
                .with_target(true)
                .compact()
                .try_init()
        }
        // 默认：只要 `pie::notice`，而且只输出那行正文
        None => {
            let filter = tracing_subscriber::EnvFilter::new(pie::notice::env_filter_spec(None));
            builder
                .with_env_filter(filter)
                .without_time()
                .with_level(false)
                .with_target(false)
                .with_ansi(false)
                .try_init()
        }
    };
}

/// 常驻循环的下一步：拿到新消息就用它，**没有就清空**。
///
/// ⚠ 不能“超时就 `continue` 而留着 `input`”：那会把上一轮的 prompt 当成新输入再跑一遍，
/// 变成一个每 200ms 烧一次模型的死循环（真踩过）。
fn next_resident_input(current: &mut String, got: Option<String>) {
    match got {
        Some(text) => *current = text,
        None => current.clear(),
    }
}

fn build_registry(
    config: &config::Config,
    storage: &pie::Storage,
    cli: &Cli,
) -> Result<Registry, String> {
    // 先装扩展再裁剪，避免把动态工具名误判成 shell 子命令。
    let registry = Registry::builtins(config.tool_defaults());
    // 扩展目录是**分层的**：作用域根（`<ws>/.pie`）优先，全局根（`~/.pie`）兜底，同名覆盖
    let registry = pie::extensions::install_tools(registry, &storage.extension_dirs());
    if let Some(Cmd::Mcp { extensions, list }) = &cli.command {
        for name in extensions {
            if !pie::tools::valid_tool_name(name) {
                return Err(format!("无效的 MCP 扩展名 {name:?}"));
            }
        }
        // Only load structured CU operations. Model tool selections never authorize MCP.
        let patterns: Vec<_> = extensions.iter().map(|s| format!("{s}/*")).collect();
        let load = if patterns.is_empty() {
            config.mcp.spec.as_deref()
        } else {
            Some(patterns.as_slice())
        };
        let mut registry = pie_cu::tool::for_spec(registry, None, load)?;
        registry.filter("tool", &[])?;
        if !patterns.is_empty() || (!list && config.mcp.spec.is_none()) {
            registry.filter("mcp", &patterns)?;
        }
        return Ok(registry);
    }
    // 工具清单：`--tools`（命令行）> 配置 `[expose] tools` > 默认集。
    let spec = effective_spec(cli.tools.as_deref(), config);
    if cli.tools.is_some() {
        return pie_cu::tool::from_spec(spec.as_deref(), registry);
    }
    let registry = pie_cu::tool::configured(registry, spec.as_deref(), config)?;
    // 配置里的清单是**静态**的：不认识的 token 会按 `--tools` 语法落进 shell 子命令白名单
    // （`["core","tsak"]` 静默变成「只有受限 bash、只许 tsak」）→ 拼错得看得见。
    if let Some(tokens) = config.expose.tools.as_deref() {
        let unknown = pie::tools::unknown_spec_tokens(tokens, &registry);
        if !unknown.is_empty() {
            pie::notice::warn(format!(
                "配置里的 `[expose] tools` 有认不出的名字：{}（按 shell 子命令白名单处理；\
                 拼错了就改掉，只想用默认那几件就写 `core`）",
                unknown.join(", ")
            ));
        }
    }
    pie::mcp::install(tools_from_spec(spec.as_deref(), registry)?, config)
}

fn list_mcp(
    mut registry: Registry,
    extensions: &[String],
    config: &config::Config,
) -> Result<(), String> {
    let mut enabled = registry.clone();
    if let Some(spec) = &config.mcp.spec {
        enabled.filter("mcp", spec)?;
    } else if extensions.is_empty() {
        enabled.filter("mcp", &[])?;
    }
    // CU is loaded on demand. Discover it for the inventory without enabling it.
    if extensions.is_empty() {
        registry = pie_cu::tool::for_spec(registry, None, Some(&["cu/*".into()]))?;
    }
    let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
    for op in registry.operations() {
        if let Some(name) = op.alias("mcp") {
            let alias = enabled.operation(op.name()).and_then(|r| r.alias("mcp"));
            groups
                .entry(op.owner.as_str())
                .or_default()
                .push((name, alias));
        }
    }
    if extensions.is_empty() {
        println!("{:<24} {:>6} {:>8}", "EXTENSION", "TOOLS", "ENABLED");
        for (owner, tools) in &groups {
            let count = tools.iter().filter(|(_, alias)| alias.is_some()).count();
            println!("{owner:<24} {:>6} {count:>8}", tools.len());
        }
        println!("共 {} 个扩展", groups.len());
    } else {
        for name in extensions {
            if !groups.contains_key(name.as_str()) {
                return Err(format!("扩展 {name} 没有声明 MCP 工具"));
            }
        }
        println!("{:<20} {:<32} ENABLED", "EXTENSION", "TOOL");
        for (owner, tools) in groups {
            for (name, alias) in tools {
                let status = if alias.is_some() { "yes" } else { "no" };
                println!("{owner:<20} {:<32} {status}", alias.unwrap_or(name));
            }
        }
    }
    Ok(())
}

async fn run(cli: Cli) -> i32 {
    // `--cwd` 已移除（2026-11-30）：cwd 就是进程 cwd（`$PWD`），由 shell 的 `cd` 决定；
    // 「在别的目录干活」拆成两件事 —— 项目根用 `-w`，数据根用 `PIE_HOME` / `-c`。
    // 留着这个参数只为给一句人话，而不是 clap 的 "unexpected argument"。
    if let Some(cwd) = &cli.cwd {
        eprintln!(
            "--cwd 已移除（{}）：工具目录始终是进程 cwd（$PWD）。要指定项目根用 -w/--workspace，\
             要换数据根用 PIE_HOME=<目录> 或 -c <目录>",
            cwd.display()
        );
        return 2;
    }

    let workspace = match resolve_workspace(&cli) {
        Ok(ws) => ws,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    // `pie setup`：只补缺的默认件，**不读也不改**已有配置（配置缺失/坏掉正是它要处理的情形），
    // 所以要在 `Config::load` 之前、也在启动时那发记忆种子之前接住它。
    if let Some(Cmd::Setup { global }) = cli.command.as_ref() {
        let ws = workspace.or_else(pie::storage::default_workspace);
        let (storage, file) = pie::Storage::resolve(cli.config.as_deref(), ws.as_deref());
        return setup_main(&storage, file.as_deref(), *global);
    }

    let (mut config, storage) =
        match config::Config::load(cli.config.as_deref(), workspace.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };

    if let Some(Cmd::Mcp {
        list: true,
        extensions,
    }) = &cli.command
    {
        return match build_registry(&config, &storage, &cli)
            .and_then(|registry| list_mcp(registry, extensions, &config))
        {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("MCP 配置错误：{e}");
                2
            }
        };
    }

    // 首次运行写入全局记忆的种子文件（已存在则跳过）：它会被拼进 system prompt，
    // 没文件就白白少一层记忆。落点跟数据根走（与 `pie setup` 同一处：`storage`）。
    let _ = storage.ensure_memory();

    // **cwd**：就是进程 cwd（`$PWD`）。它同时决定两件事：工具的目录（`bash` / `read` / …）
    // 和提示词里最深那一层（`[cwd, workspace]`）。数据根和配置文件已经在 `Config::load` 中确定。
    // SDK 不在这里：`Pie::open(dir)` / `attach(dir)` 自己设。
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    config.cwd = Some(cwd.clone());

    // 一次性覆盖（`-m` / `-t` / `--reserved-tokens` / `-w` …）——只改内存里的 config，不写回文件
    if let Err(e) = apply_overrides(&mut config, &cli) {
        eprintln!("{e}");
        return 2;
    }
    // 维护类子命令（不需要模型）；files 要 config（建 Files API 客户端）
    if let Some(cmd) = &cli.command {
        return match cmd {
            Cmd::App { .. } | Cmd::Cu { .. } | Cmd::Dive { .. } => {
                unreachable!("子程序在初始化运行时前已启动")
            }
            // 正常走不到（`run()` 开头已提前返回）——但这条臂留着：万一提前返回被挪掉，
            // `setup` 依旧是对的（它对已有文件一律不动，与启动时那发种子同级）。
            Cmd::Setup { global } => setup_main(&storage, cli.config.as_deref(), *global),
            Cmd::Mcp { extensions, .. } => {
                let open = || -> Result<Pie, String> {
                    let registry = build_registry(&config, &storage, &cli)?;
                    let client = LlmClient::new(&config).map_err(|e| e.to_string())?;
                    let pie = pie::Attach::Temp.open(
                        pie::Host::Inline,
                        &config,
                        &storage,
                        client,
                        registry,
                    )?;
                    for name in extensions {
                        if !pie
                            .registry
                            .operations()
                            .any(|op| op.owner == *name && op.exports.contains_key("mcp"))
                        {
                            return Err(format!(
                                "扩展 {name} 没有可用的 MCP 出口，请检查扩展和 [mcp].spec"
                            ));
                        }
                    }
                    Ok(pie)
                };
                let pie = match open() {
                    Ok(pie) => pie,
                    Err(e) => {
                        eprintln!("MCP 配置错误：{e}");
                        return 2;
                    }
                };
                match pie::mcp::serve(pie).await {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("MCP 服务失败：{e}");
                        1
                    }
                }
            }
            Cmd::Server {
                address,
                attach,
                app,
            } => {
                #[cfg(unix)]
                if *attach && let Some(r) = pie::server::attach(&storage).await {
                    return match r {
                        Ok(()) => 0,
                        Err(e) => {
                            eprintln!("{e}");
                            1
                        }
                    };
                }
                #[cfg(not(unix))]
                let _ = attach;
                let registry = match build_registry(&config, &storage, &cli) {
                    Ok(reg) => reg,
                    Err(e) => {
                        eprintln!("工具配置错误：{e}");
                        return 2;
                    }
                };
                match pie::server::run(
                    config,
                    storage,
                    registry,
                    cli.max_steps,
                    !cli.no_stream,
                    *address,
                    *app,
                )
                .await
                {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("{e}");
                        1
                    }
                }
            }
            Cmd::Files { action } => files_main(&config, action).await,
            Cmd::Sessions { limit, all, json } => sessions_main(
                &storage,
                if *all { None } else { Some(*limit) },
                *json,
                // `--all` 连子会话（工具开的）一起列
                *all,
            ),
        };
    }

    if cli.models {
        return list_models(&config).await;
    }

    // 任务：位置参数拼起来；没给就从 stdin 读（`echo "任务" | pie`）；都空才打印帮助
    let mut task = cli.task.join(" ");
    if task.trim().is_empty() && !std::io::stdin().is_terminal() {
        let mut buf = String::new();
        if std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf).is_ok() {
            task = buf;
        }
    }
    let session_mode = cli.resume || cli.session.is_some() || cli.resident;

    // 两个**按次**的执行旋钮（不在配置里）：
    // `--max-steps` / `--no-stream` 直接传给每个回合（含 TUI 里的回合）。
    let max_steps = cli.max_steps;
    let stream = Some(!cli.no_stream); // CLI / TUI 默认流式（要看增量；SDK 默认不流式）

    // 客户端与工具集（TUI / 会话 / 一次性三种模式共用；`--tools` 裁出来的工具集就从这里进）
    let client = match LlmClient::new(&config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let registry = match build_registry(&config, &storage, &cli) {
        Ok(reg) => reg,
        Err(e) => {
            eprintln!("工具配置错误：{e}");
            return 2;
        }
    };
    let interactive = is_tui(&cli);
    if task.trim().is_empty() && !interactive && !session_mode {
        // 非 TTY 且没给任务：一行到 stderr + 退出码 2，别污染 stdout 管道
        eprintln!(
            "pie {}（配置 {}）",
            config.model,
            config
                .config_file
                .as_deref()
                .unwrap_or(std::path::Path::new("(默认)"))
                .display()
        );
        eprintln!(
            "上下文窗口 {} tokens，可用输入预算 {}（为输出预留 {}）",
            config.context_window(),
            config.context_budget(),
            config.reserved_tokens.unwrap_or(0)
        );
        eprintln!(
            "请提供任务描述（`pie \"任务\"`，或从 stdin 传入）；真实终端里不带任务运行会进 TUI"
        );
        return 2;
    }

    // 一次性模式：**stdout 只放结果**，工具活动／步骤
    // 与调试日志都不往 stderr 写（`--mode text` 时 stdout = 答案本身，shell 能直接接住；
    // `stream` 只影响到达时间）。
    let mode = cli.mode;

    /// 只有文本模式需要逐段输出。非流式答案由 dump_result 一次写出。
    fn stream_output(agent: &Pie, mode: Mode) -> Option<pie::event::Subscription> {
        if mode != Mode::Text {
            return None;
        }
        Some(
            agent
                .bus
                .sink("message/delta", |event| {
                    if let Some(text) = event.data["delta"].as_str() {
                        print!("{text}");
                        let _ = std::io::stdout().flush();
                    }
                })
                .expect("message/delta"),
        )
    }

    // 会话模式（--resume / --session）：读写 `~/.pie/sessions/`，跑完落盘；一次性模式不碰磁盘。
    if session_mode || interactive {
        let mut agent = match open_session(
            &config,
            &storage,
            cli.resume,
            cli.session.as_deref(),
            client,
            registry,
        ) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        #[cfg(windows)]
        if std::env::var_os("PIE_TASK_PARENT").is_some()
            && let Err(e) = pie::cancel::listen_for_interrupt(agent.cancel.clone())
        {
            eprintln!("无法监听子任务取消事件：{e}");
            return 1;
        }
        if interactive {
            return match pie::run_tui(agent, max_steps, stream).await {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("TUI 启动失败: {e}");
                    1
                }
            };
        }
        // **SIGINT = 取消当前回合，不退出**（`/cancel` 就是往这儿发信号）。
        // 没有这一段时 SIGINT 就是“进程直接死”，跟 SIGKILL 没区别 —— 那样 `/cancel` 就没意义了。
        // TUI 不走这条分支（raw mode 下 Ctrl-C 是按键，不是信号）。
        let cancel_handle = agent.cancel.clone();
        let _sigint = tokio::spawn(async move {
            loop {
                if tokio::signal::ctrl_c().await.is_err() {
                    break;
                }
                eprintln!("[session] 收到 SIGINT：取消当前回合（进程不退出）");
                cancel_handle.cancel();
            }
        });
        if !cli.resident && task.trim().is_empty() {
            eprintln!("[session] {}", agent.session.path.display());
            // 只恢复/建个文件：打印状态即可（交互式 REPL 属 TUI 那一块）
            if cli.stat {
                eprintln!("{}", pie::commands::status(&agent));
            }
            return match agent.save() {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            };
        }
        let output_mode = if cli.resident { Mode::Json } else { mode };
        let _output = stream_output(&agent, output_mode);
        // 一轮：跑 `input`（空串跳过 —— 常驻模式可能只建会话等消息）
        // `parallel_tools` 跟随配置（CLI 没有覆盖它的旗标）；`stream` 是**请求的属性**。
        let mut input = task.clone();
        let mut cancelled = false;
        loop {
            if !input.trim().is_empty() {
                // 有新输入 = 它又在干活了 → 摘掉“等消息”标记
                let _ =
                    std::fs::remove_file(agent.session.path.join(pie::tools::task::IDLE_MARKER));
                match agent
                    .turn(
                        input.as_str(),
                        max_steps,
                        None,
                        RequestOptions {
                            stream,
                            ..Default::default()
                        },
                    )
                    .await
                {
                    Ok(output) => {
                        // **被 cancel 的一轮**：不算“跑完了”。`once` 也不退出 —— 转“等消息”
                        // （写 `.idle` 标记，父侧 `wait`/`status` 靠它一眼看出“它在等我说话”）。
                        // 要不要收场由人/调用方决定（`/send` 继续，或 `/exit` 杀掉）。
                        cancelled = output.status == pie::event::TurnStatus::Cancelled;
                        if !cli.resident && !cancelled {
                            dump_result(&agent, &output.answer, mode, cli.stat, stream);
                        }
                    }
                    Err(e) => {
                        eprintln!("\n{e}");
                        // 失败也把历史写回去：`aturn` 已经补了一条 `[请求失败] <错误>` 的
                        // assistant，落盘才留得住（否则这次提问连同失败原因一起消失）。
                        let _ = agent.save();
                        if !cli.resident {
                            return 1;
                        }
                    }
                }
                if let Err(e) = agent.save() {
                    eprintln!("{e}");
                    if !cli.resident {
                        return 1;
                    }
                }
            }
            // 取消信号只属于刚结束的回合。等信时保留它会让 inbox.poll 一直立即返回。
            agent.cancel.reset();
            if !cli.resident && !input.trim().is_empty() {
                if !cancelled {
                    return 0;
                }
                // 被 cancel：**不退**，写标记后去等消息（与 resident 同一条路）
                if let Err(e) =
                    std::fs::write(agent.session.path.join(pie::tools::task::IDLE_MARKER), "")
                {
                    eprintln!("写 idle 标记失败: {e}");
                }
                let _ = agent.save();
            }
            // 常驻：等下一封（内存队列 + `inbox.jsonl`，200ms 一轮）。输出只落轨迹
            // —— 订阅方用 `/tab task:<id>` 或 tail `<会话目录>/session.jsonl` 看。
            next_resident_input(
                &mut input,
                agent
                    .inbox
                    .poll(
                        &agent.session.path,
                        &agent.cancel,
                        std::time::Duration::from_millis(200),
                    )
                    .await,
            );
        }
    }

    // 一次性模式：临时会话（不落盘、压缩事件也只在内存），跑完就扔；
    // 回合循环现在就在 `Pie::turn` 里（原 loop.rs 已并入）；
    // `--system-prompt` / `--append-system-prompt` 已通过 `apply_overrides` 进了 config
    let mut agent =
        match pie::Attach::Temp.open(pie::Host::Process, &config, &storage, client, registry) {
            Ok(agent) => agent,
            Err(err) => {
                eprintln!("{err}");
                return 1;
            }
        };
    let _output = stream_output(&agent, mode);
    match agent
        .turn(
            task.as_str(),
            max_steps,
            None,
            RequestOptions {
                stream,
                ..Default::default()
            },
        )
        .await
    {
        Ok(output) => {
            dump_result(&agent, &output.answer, mode, cli.stat, stream);
            0
        }
        Err(e) => {
            eprintln!("\n{e}");
            1
        }
    }
}

/// `pie setup`：把**落点**（默认作用域根，`--global` 时全局根）下缺的默认件补齐 —— 默认配置文件、
/// 全局记忆种子、`envs/base`（Python 环境）。
///
/// 落点与成败全交给 [`pie::Storage::setup`]（路径跟配置层级同一条优先级，不在这儿拼）。**非交互**
/// （只写默认值，之后自己改），已存在的文件**一律不覆盖**（里面可能有用户自己的 key 与记忆）
/// → 重复跑安全、幂等。**成功时一个字节都不打**（要的就是安静）；只有真出错才走 stderr。
fn setup_main(storage: &pie::Storage, explicit_config: Option<&Path>, global: bool) -> i32 {
    let report = storage.setup(explicit_config, global);
    let mut code = 0;

    if let Err(e) = &report.config_file {
        eprintln!("{e}");
        code = 1;
    }
    if let Err(e) = &report.memory {
        eprintln!(
            "写入全局记忆失败（{}）: {e}",
            storage.global_memory().display()
        );
        code = 1;
    }
    // **不再预设 Python 环境**（2026-12-09）：`pie setup` 只建目录 + 配置 + 全局记忆。
    // 解释器由用户自己装（`exec` 只找 `[python] interpreter` / `python3`）。
    code
}

/// `pie sessions`：列出历史会话。
fn sessions_main(
    storage: &pie::Storage,
    limit: Option<usize>,
    json: bool,
    include_children: bool,
) -> i32 {
    let rows = cli::list_sessions(storage, limit, include_children);
    if json {
        let values: Vec<Value> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "file": r.path.display().to_string(),
                    "mtime": r.mtime,
                    "size": r.size,
                    "first_query": r.first_query,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&values).unwrap_or_default()
        );
        return 0;
    }
    if rows.is_empty() {
        println!("暂无会话（{}）", storage.sessions().display());
        return 0;
    }
    for r in rows {
        println!("{}  {}", r.id, config::fmt_local(r.mtime));
        if r.first_query.is_empty() {
            println!("    ↳ (无用户消息)");
        } else {
            // 压成单行、超 80 字截断
            let one_line: String = r
                .first_query
                .chars()
                .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
                .collect();
            let disp: String = if one_line.chars().count() > 80 {
                format!("{}…", one_line.chars().take(80).collect::<String>())
            } else {
                one_line
            };
            println!("    ↳ {disp}");
        }
    }
    0
}

/// 流式文本只补换行，非流式文本和结构化输出在回合结束后一次打印。
fn result_text(agent: &Pie, answer: &str, mode: Mode, stream: Option<bool>) -> String {
    match mode {
        Mode::Text if stream.unwrap_or(true) => String::new(),
        Mode::Text => answer.to_owned(),
        Mode::Json => serde_json::json!({
            "answer": answer,
            "session": agent.session.path.display().to_string(),
            "usage": agent.session.usage.snapshot(),
        })
        .to_string(),
        Mode::Transcript => cli::transcript(&agent.session.history()),
    }
}

/// 把结果和用量报告分别写到 stdout 和 stderr。
fn dump_result(agent: &Pie, answer: &str, mode: Mode, stat: bool, stream: Option<bool>) {
    println!("{}", result_text(agent, answer, mode, stream));
    if stat {
        // 走 stderr：stdout 的语义只有「结果」（与 `--mode json` 共存不打架）
        eprintln!("{}", pie::commands::status(&agent));
    }
}

fn resolve_workspace(cli: &Cli) -> Result<Option<std::path::PathBuf>, String> {
    // `-w`：显式项目根（相对路径按进程 cwd 解析）。给不存在的目录直接报错，别静默退化成自动查找。
    if let Some(ws) = &cli.workspace {
        let dir = ws
            .canonicalize()
            .map_err(|e| format!("--workspace {} 不可用：{e}", ws.display()))?;
        if !dir.is_dir() {
            return Err(format!("--workspace {} 不是目录", dir.display()));
        }
        return Ok(Some(dir));
    }
    Ok(None)
}

/// 生效的工具清单：`--tools`（命令行）> 配置 `[expose] tools` > 都不给（`None` = 默认集）。
///
/// `Some("")`（配置里 `tools = []`）是「一个工具都不装」，不能被当成「没写」。
fn effective_spec(cli_tools: Option<&str>, config: &config::Config) -> Option<String> {
    match cli_tools {
        Some(spec) => Some(spec.to_string()),
        None => config.expose.spec(),
    }
}

fn apply_overrides(config: &mut config::Config, cli: &Cli) -> Result<(), String> {
    if let Some(m) = &cli.model {
        config.model = m.clone();
    }
    if let Some(t) = &cli.thinking {
        // `-t off` 是给人看的写法 → 归一到配置口径 `none`
        // （API 只认 none，直接发字面 `off` 服务端不认）
        config.reasoning_effort = if t == "off" {
            config::REASONING_NONE.to_string()
        } else {
            t.clone()
        };
    }
    if let Some(raw) = &cli.reserved_tokens {
        config.reserved_tokens = config::parse_reserved_tokens(raw)?;
    }
    if let Some(n) = cli.auto_compact_threshold {
        config.auto_compact_threshold = Some(n);
    }
    if let Some(t) = cli.timeout_seconds {
        config.timeout_seconds = t;
    }
    if let Some(n) = cli.max_retries {
        config.max_retries = n;
    }
    if let Some(d) = cli.max_retry_delay_seconds {
        config.max_retry_delay_seconds = d;
    }
    if let Some(sp) = &cli.system_prompt {
        config.system_prompt = Some(read_text_or_path(sp));
    }
    if !cli.append_system_prompt.is_empty() {
        config.append_system_prompt = cli
            .append_system_prompt
            .iter()
            .map(|v| read_text_or_path(v))
            .collect();
    }
    if cli.no_memory {
        config.memory = false;
    }
    if cli.memory {
        config.memory = true;
    }
    if cli.no_compaction {
        if let Some(policy) = &mut config.compaction {
            policy.auto = false;
        }
    }
    if cli.compaction {
        config.compaction.get_or_insert_default().auto = true;
    }
    Ok(())
}

/// `--system-prompt` / `--append-system-prompt` 的值：是存在的文件就当路径读内容，否则当字面文本。
fn read_text_or_path(value: &str) -> String {
    let path = std::path::Path::new(value);
    if path.is_file() {
        match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) => {
                eprintln!("读取提示词文件失败 {}: {e}（当作字面文本）", path.display());
                value.to_string()
            }
        }
    } else {
        value.to_string()
    }
}

/// `pie files`：附件上传件维护。**只看云端**（Files API）——本地副本跟会话目录走，
/// 归会话所有（`<会话>/files/`，会话删了副本跟着走），这个子命令既列不到也不删它。
async fn files_main(config: &config::Config, action: &FilesAction) -> i32 {
    match action {
        FilesAction::List => files_remote_list(config).await,
        FilesAction::Rm { id } => files_rm(config, id).await,
        FilesAction::Upload {
            path,
            mime,
            purpose,
        } => files_upload(config, path, mime.as_deref(), purpose.as_deref()).await,
    }
}

/// `pie files upload <path>`：把本地文件传到 Files API，打印 `file_id`。
///
/// 显式上传仅操作远端，不写会话记录或本地副本。会话附件由 `LlmClient::complete` 按需上传。
///
/// 三类文件的 `purpose` 不同：图片 / 纯文本 / 表格 / 电子书 → `user_data`（原样收下）；
/// PDF / Word / PowerPoint → 要解析那两档（缺省听 `[files] purpose`）。
async fn files_upload(
    config: &config::Config,
    path: &std::path::Path,
    mime: Option<&str>,
    purpose: Option<&str>,
) -> i32 {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("读不了 {}: {e}", path.display());
            return 1;
        }
    };
    if data.is_empty() {
        eprintln!("{} 是空文件，没什么可传的", path.display());
        return 1;
    }
    // 不读文件头（魔数嗅探是 `read` 那条路的事）：这儿只按扩展名猜，猜不出就让人给 `--mime`
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();
    let mime = match mime {
        Some(m) => m.to_string(),
        None => match config::mime_of_ext(&ext) {
            Some(m) => m.to_string(),
            None => {
                eprintln!(
                    "猜不出 {} 的类型（认得：png/jpg/gif/webp、pdf/doc/docx/ppt/pptx、xls/xlsx/epub/mobi、txt/md/csv/json），请用 --mime 指定",
                    path.display()
                );
                return 1;
            }
        },
    };
    let purpose = match purpose {
        Some(raw) => match upload_purpose(raw) {
            Some(p) => p,
            None => {
                eprintln!(
                    "未知 purpose: {raw}（可选 user_data / text_recognition / rich_layout_recognition）"
                );
                return 1;
            }
        },
        None => match default_purpose(config, &ext) {
            Some(p) => p,
            None => {
                eprintln!(
                    "{} 是要解析的文档，而 `[files] purpose` 是 off：请用 --purpose text_recognition（或 rich_layout_recognition）",
                    path.display()
                );
                return 1;
            }
        },
    };
    let client = match files_client(config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "upload".to_string());
    let bytes = data.len();
    // 有效期跟文件类走：图片看 `image_ttl_days`（重传不花钱），其余看 `ttl_days`（文档重传要重新计费）
    let ttl = if config::is_image_ext(&ext) {
        config.files.image_ttl()
    } else {
        config.files.ttl_days
    };
    let started = std::time::Instant::now();
    let uploaded = match client
        .files
        .upload_bytes(data, &filename, &mime, purpose, ttl as i64)
        .await
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("上传失败: {e}");
            return 1;
        }
    };
    let expires = uploaded
        .expires_at
        .map(config::fmt_local)
        .unwrap_or_else(|| "永久".to_string());
    // 文档那档的耗时包含服务端解析（它解析完才回响应），不是纯网络时间
    println!(
        "{}  {}  {bytes} B  purpose={}  过期={expires}  耗时={:.1}s",
        uploaded.id,
        mime,
        purpose.as_str(),
        started.elapsed().as_secs_f64()
    );
    println!(
        "（只调了 Files API：不写会话记录，`files list` 不会列出它；`files rm <id> --all` 删的是它那种云端件）"
    );
    0
}

/// 扩展名 → MIME（只列上传认的类型；猜不出就让人 `--mime`）。
/// `--purpose` 的解析（几个常见简写也认；其余一律拒）。
fn upload_purpose(raw: &str) -> Option<Purpose> {
    match raw.trim() {
        "user_data" => Some(Purpose::UserData),
        "text_recognition" | "text" => Some(Purpose::TextRecognition),
        "rich_layout_recognition" | "rich" | "layout" => Some(Purpose::RichLayoutRecognition),
        _ => None,
    }
}

/// 缺省 purpose：要解析的文档听 `[files] purpose`（`off` → `None`，让调用方报错），
/// 其余（图 / 纯文本 / 表格 / 电子书）一律 `user_data`。
///
/// 扩展名→档位那张表在 `config::doc_kind`（与 `read` 共用一份，不在这里再抄一遍）。
fn default_purpose(config: &config::Config, ext: &str) -> Option<Purpose> {
    if config::doc_kind(ext) != Some(config::DocKind::Parsed) {
        return Some(Purpose::UserData);
    }
    Purpose::from_doc(config.files.purpose)
}

/// `pie files list`：列出服务端本账号的全部上传件（云端唯一口径）。
async fn files_remote_list(config: &config::Config) -> i32 {
    let client = match files_client(config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let files = match client.files.list(None).await {
        Ok(f) => f,
        Err(e) => {
            eprintln!("调用 Files API 失败: {e}");
            return 1;
        }
    };
    if files.is_empty() {
        println!("服务端没有上传件（云端为空）");
        return 0;
    }
    println!("服务端上传件 {} 个:", files.len());
    for f in files {
        println!(
            "{}  {:>10} B  {}",
            f.id,
            f.bytes.unwrap_or(0),
            f.filename.clone().unwrap_or_else(|| "?".into())
        );
        let created = f
            .created_at
            .map(config::fmt_local)
            .unwrap_or_else(|| "?".into());
        let expires = f
            .expires_at
            .map(config::fmt_local)
            .unwrap_or_else(|| "永久".into());
        println!("    上传={created}  过期={expires}");
    }
    0
}

/// `pie files rm <id>`：删一份**云端**上传件（按文件名反查我们的 `file-<hash>.<ext>`）。
///
/// 本地副本不归这里管：它长在会话目录里（`<会话>/files/`），要看就 `ls` 那个目录、要删就删那一条
/// （或者删整个会话目录）。
///
/// 如果会话仍引用本地副本且允许上传，后续请求可能重新上传并产生文档解析费用。
async fn files_rm(config: &config::Config, id: &str) -> i32 {
    // 云端：按文件名反查（我们上传的名字就是 `file-<hash>.<ext>`）
    let client = match files_client(config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let files = match client.files.list(None).await {
        Ok(f) => f,
        Err(e) => {
            eprintln!("调用 Files API 失败: {e}");
            return 1;
        }
    };
    let mut deleted = 0usize;
    for f in &files {
        let stem = f
            .filename
            .as_deref()
            .and_then(|n| n.rsplit_once('.').map(|(s, _)| s))
            .unwrap_or_default();
        if stem != id {
            continue;
        }
        match client.files.delete(&f.id).await {
            Ok(()) => {
                deleted += 1;
                println!("已删除云端上传件 {}（{}）", f.id, stem);
            }
            Err(e) => eprintln!("删除失败 {}: {e}", f.id),
        }
    }
    if deleted == 0 {
        eprintln!("服务端没有 {id} 对应的上传件");
        return 1;
    }
    println!("（历史里引用它的图会在下一次请求 400 后就地降级成占位文本）");
    0
}

/// 建一个调 Files API 的客户端（不可逆操作前先把「打到哪个账号」写清楚：多套配置时看得出来）。
fn files_client(config: &config::Config) -> Result<LlmClient, String> {
    if config.api_key.is_empty() {
        return Err("未配置 api_key，无法调用 Files API（先跑 pie setup）".to_string());
    }
    let tail: String = config
        .api_key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    println!("Files API: {}  key=…{tail}", config.base_url);
    LlmClient::new(config).map_err(|e| e.to_string())
}

/// 打开会话：`--resume` 恢复「上次」那条（同 cwd → 同项目根 → 没有就新开一个）；
/// `--session <名字|路径>` 已存在则载入、否则新建。
fn open_session(
    config: &config::Config,
    storage: &pie::Storage,
    resume: bool,
    raw: Option<&str>,
    llm: LlmClient,
    registry: Registry,
) -> Result<Pie, String> {
    // `-r`（无参）：挑「上次」那条 —— 先看同一个 cwd，再看同一个 workspace（项目根），
    // 都没有 = 没找到 → 新建。策略在 `cli::latest_session`，`Pie` 只负责 `load`
    if resume {
        let cwd = std::env::current_dir()
            .ok()
            .map(|p| p.display().to_string());
        let workspace = config.workspace.as_ref().map(|p| p.display().to_string());
        let sessions = storage.sessions();
        // **作用域根优先**：它里面有匹配就用它；没有才看全局根（`~/.pie`）。
        let mut found = cli::latest_session(&sessions, cwd.as_deref(), workspace.as_deref());
        if found.is_none() {
            for other in storage.lookup_roots().into_iter().skip(1) {
                if let Some(hit) = cli::latest_session(
                    &other.join("sessions"),
                    cwd.as_deref(),
                    workspace.as_deref(),
                ) {
                    pie::notice::warn(format!(
                        "{} 里没有历史，用了 {} 的",
                        sessions.display(),
                        other.join("sessions").display()
                    ));
                    found = Some(hit);
                    break;
                }
            }
        }
        match found {
            Some(path) => {
                return pie::Attach::Resume(&path).open(
                    pie::Host::Process,
                    config,
                    storage,
                    llm,
                    registry,
                );
            }
            // 没匹配到 → 与裸 `pie` 等价：开一个新会话（`-r` 只是「接着上次聊」的偏好，
            // 不该把这次运行变成失败 —— 首跑 / 刚换数据根时它必然落空）。
            // 注意**不跨项目凑数**：别的项目（不同 cwd 也不同 workspace）的旧对话不是「上次」。
            None => pie::notice::warn(match (&cwd, &workspace) {
                (Some(c), Some(w)) => format!(
                    "{} 里没有 {c}（或项目根 {w} 之内）的历史会话：开一个新会话（要接别处的旧会话用 `-s`）",
                    sessions.display()
                ),
                (Some(c), None) => format!(
                    "{} 里没有 {c} 的历史会话：开一个新会话（要接别处的旧会话用 `-s`）",
                    sessions.display()
                ),
                _ => format!("{} 中没有历史会话：开一个新会话", sessions.display()),
            }),
        }
    }
    // `-s` 的解析（CLI 的规则，文档见 `docs/session-state.md`）：
    //   `<……>/session.jsonl` → 取父目录（方便从目录里点文件）
    //   已存在的路径 / 绝对路径 / 带分隔符 → 原样
    //   其他（纯名字） → `<数据根>/sessions/<名字>`
    let dir = raw.map(|raw| {
        let p = std::path::Path::new(raw);
        if p.file_name().is_some_and(|n| n == pie::entry::FILE) {
            return p
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| p.to_path_buf());
        }
        if p.exists() || p.is_absolute() || p.parent().is_some_and(|d| !d.as_os_str().is_empty()) {
            return p.to_path_buf();
        }
        // 纯名字：**作用域根优先**，再找全局根（`~/.pie`）——
        // 意图是“打开那个会话”，不是“在作用域根里新建一个同名空会话”。
        match config::find_session_dir(storage, raw) {
            Some(dir) => {
                let root = storage.root.clone();
                if dir.parent().and_then(|p| p.parent()) != Some(root.as_path()) {
                    pie::notice::warn(format!(
                        "会话 {raw} 不在作用域根（{}）里，用了 {}",
                        root.display(),
                        dir.display()
                    ));
                }
                dir
            }
            None => storage.session_dir(raw),
        }
    });
    let Some(path) = &dir else {
        return pie::Attach::New.open(pie::Host::Process, config, storage, llm, registry);
    };
    // TUI 的 /cd 可能改变进程 cwd，日志和租约要始终指向打开时的目录。
    let path = std::path::absolute(path).map_err(|e| e.to_string())?;
    pie::Attach::Dir(&path).open(pie::Host::Process, config, storage, llm, registry)
}

async fn list_models(config: &config::Config) -> i32 {
    let client = match LlmClient::new(config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match client.models().await {
        Ok(models) => {
            let mut models: Vec<_> = models.into_iter().map(|m| m.id).collect();
            models.sort();
            for m in models {
                println!("{m}");
            }
            0
        }
        Err(e) => {
            eprintln!("拉取模型列表失败: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli(args: &[&str]) -> Cli {
        Cli::parse_from(std::iter::once("pie").chain(args.iter().copied()))
    }

    #[test]
    fn server_accepts_an_optional_positional_address() {
        assert!(matches!(
            cli(&["server"]).command,
            Some(Cmd::Server { address: None, .. })
        ));
        for (input, expected) in [
            ("0", "127.0.0.1:0"),
            ("8080", "127.0.0.1:8080"),
            ("localhost:8080", "127.0.0.1:8080"),
            ("127.0.0.1:", "127.0.0.1:0"),
            ("127.0.0.1:9000", "127.0.0.1:9000"),
            ("[::1]:8080", "[::1]:8080"),
        ] {
            let Some(Cmd::Server { address, .. }) = cli(&["server", input]).command else {
                panic!("expected server");
            };
            assert_eq!(address, Some(expected.parse().unwrap()), "{input}");
        }
        for invalid in [":", "65536", "localhost:abc", "127.0.0.1:65536"] {
            assert!(Cli::try_parse_from(["pie", "server", invalid]).is_err());
        }
        assert!(Cli::try_parse_from(["pie", "server", "--listen", "127.0.0.1:0"]).is_err());
    }

    #[test]
    fn enable_preserves_compaction_settings_and_flags_conflict() {
        let mut config = config::Config::default();
        config.compaction.get_or_insert_default().soft_ratio = 0.71;
        apply_overrides(&mut config, &cli(&["--compaction"])).unwrap();
        assert_eq!(config.compaction.unwrap().soft_ratio, 0.71);
        assert!(Cli::try_parse_from(["pie", "--compaction", "--no-compaction"]).is_err());
        assert!(Cli::try_parse_from(["pie", "--memory", "--no-memory"]).is_err());
    }

    #[test]
    fn mcp_client_selection_does_not_enable_the_server_or_cu_repl() {
        let config: config::Config = toml::from_str("[expose]\ntools = []\nmcp = ['cu']").unwrap();
        let storage = pie::Storage::at(
            std::env::temp_dir().join(format!("pie-mcp-selection-{}", std::process::id())),
        );
        let registry = build_registry(&config, &storage, &cli(&[])).unwrap();
        assert_eq!(registry.names().len(), 6);
        assert!(registry.get("cu__windows").is_some());
        assert!(registry.get("cu").is_none());
        assert!(registry.operation("cu/run").is_none());
        let server = build_registry(&config, &storage, &cli(&["mcp"])).unwrap();
        assert!(!server.operations().any(|r| r.alias("mcp").is_some()));
        let tools = build_registry(&config, &storage, &cli(&["--tools", "read"])).unwrap();
        assert_eq!(tools.names(), ["read"]);
        let bad: config::Config = toml::from_str(
            "[expose]\nmcp = [{ name = 'bad', command = 'pie-command-does-not-exist' }]",
        )
        .unwrap();
        assert!(build_registry(&bad, &storage, &cli(&["mcp", "--list"])).is_ok());
        assert!(build_registry(&bad, &storage, &cli(&["mcp", "cu"])).is_ok());
    }

    #[test]
    fn desktop_tool_is_only_enabled_when_selected() {
        let config = config::Config::default();
        assert_eq!(
            build_registry(&config, &pie::Storage::default(), &cli(&["--tools", "cu"]))
                .unwrap()
                .names(),
            vec!["cu"]
        );
        assert!(
            build_registry(
                &config,
                &pie::Storage::default(),
                &cli(&["--tools", "core"])
            )
            .unwrap()
            .get("cu")
            .is_none()
        );
    }

    /// 工具清单的优先级：`--tools` > 配置 `[expose] tools` > 默认集（都不给）；
    /// `tools = []` 是「一个都不装」，与「不写」不是一回事。
    #[test]
    fn tool_spec_prefers_cli_then_config() {
        let config: config::Config =
            toml::from_str("[expose]\ntools = [\"core\", \"task\"]\n").unwrap();
        assert_eq!(
            effective_spec(Some("read"), &config).as_deref(),
            Some("read"),
            "命令行 `--tools` 覆盖配置"
        );
        assert_eq!(
            effective_spec(None, &config).as_deref(),
            Some("core,task"),
            "没给 `--tools` 就听配置"
        );
        assert_eq!(
            effective_spec(None, &config::Config::default()),
            None,
            "都不给 = 默认集"
        );

        let empty: config::Config = toml::from_str("[expose]\ntools = []\n").unwrap();
        assert_eq!(
            effective_spec(None, &empty).as_deref(),
            Some(""),
            "`tools = []` = 一个都不装"
        );
    }

    /// `-t off` 归一成配置口径的 `none`，其余值原样透传。
    #[test]
    fn thinking_off_is_normalized_to_none() {
        let mut config = config::Config::default();
        apply_overrides(&mut config, &cli(&["-t", "off"])).expect("off 能过");
        assert_eq!(config.reasoning_effort, "none", "`off` 要归一到 `none`");

        let mut config = config::Config::default();
        apply_overrides(&mut config, &cli(&["-t", "xhigh"])).expect("xhigh 能过");
        assert_eq!(config.reasoning_effort, "xhigh", "服务端认的值原样透传");
    }

    /// `-t` 只收那七档 + `none`；乱写的值在解析期就被拒（不静默发给服务端）。
    #[test]
    fn thinking_levels_are_validated() {
        assert!(Cli::try_parse_from(["pie", "-t", "off"]).is_ok());
        assert!(Cli::try_parse_from(["pie", "-t", "xhigh"]).is_ok());
        assert!(Cli::try_parse_from(["pie", "-t", "none"]).is_ok());
        let err = Cli::try_parse_from(["pie", "-t", "乱写"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("minimal"), "报错要列出合法值：{err}");
    }

    /// `-w` 给的是**目录**（相对路径按 cwd 解析），不存在的直接报错；`--cwd` 已移除但报错要有人话。
    #[test]
    fn workspace_flag_sets_project_root_and_cwd_is_rejected() {
        assert!(resolve_workspace(&cli(&["-w", "."])).unwrap().is_some());

        let err = resolve_workspace(&cli(&["-w", "/definitely/not/here"]))
            .expect_err("不存在的目录要报错");
        assert!(err.contains("--workspace"), "{err}");

        // `--cwd` 还在参数表里（hidden），但 `run()` 会拒绝 —— 解析得通、语义早退
        assert_eq!(
            Cli::try_parse_from(["pie", "--cwd", "/tmp"]).unwrap().cwd,
            Some(std::path::PathBuf::from("/tmp"))
        );
    }

    /// **常驻循环**：等不到消息时必须**清空**上一轮的输入。
    ///
    /// 曾经的 bug：超时走 `continue` 而 `input` 没清 → 同一句 prompt 被当成新输入反复重跑
    /// （实测 12 秒烧了 20+ 次模型调用）。这条钉住那个不变量。
    #[test]
    fn resident_timeout_clears_the_previous_input() {
        let mut input = "只回答两个字：好的".to_string();
        next_resident_input(&mut input, None);
        assert!(input.is_empty(), "超时必须清空：{input:?}");

        next_resident_input(&mut input, Some("再来一句".into()));
        assert_eq!(input, "再来一句");
    }

    /// `--mode` 的三种取值：`text` 补收尾换行、`json` 给一行结构化、`transcript` 给完整历史。
    #[test]
    fn result_text_covers_the_three_modes() {
        let config = config::Config::default();
        let llm = pie::llm::LlmClient::new(&config).expect("client");
        let tools = pie::tools::Registry::builtins(Default::default());
        let agent = pie::Attach::Temp
            .open(
                pie::Host::Process,
                &config,
                &pie::Storage::default(),
                llm,
                tools,
            )
            .unwrap();

        assert_eq!(
            result_text(&agent, "答案", Mode::Text, None),
            String::new(),
            "只补一个换行（println! 负责那个换行）"
        );
        assert_eq!(
            result_text(&agent, "答案", Mode::Text, Some(false)),
            "答案",
            "非流式直接打印最终答案"
        );

        let json: Value =
            serde_json::from_str(&result_text(&agent, "答案", Mode::Json, None)).unwrap();
        assert_eq!(json["answer"], "答案");
        assert!(json.get("turns").is_none());
        assert!(json["usage"].get("calls").is_none(), "{json}");
        assert!(
            json["session"]
                .as_str()
                .unwrap()
                .rsplit('/')
                .next()
                .is_some_and(|id| id.starts_with("chat-")),
            "session 现在是**会话目录**（一次性模式是 `.staging/chat-<戳>`）：{json}"
        );

        let transcript = result_text(&agent, "答案", Mode::Transcript, None);
        assert!(
            transcript.starts_with("[\n "),
            "缩进 1 的 JSON 数组：{transcript}"
        );
    }

    /// `-r` 没有历史会话时**不该失败**：与裸 `pie` 等价，开一个新会话（首跑 / 刚换数据根必然落空）。
    ///
    /// ⚠ 要把 `HOME` 也隔离掉：`-r` 现在会**再找别的根**（`~/.pie` / `<cwd>/.pie`），
    /// 否则这条用例会捡到开发机自己的历史。
    #[test]
    fn resume_without_history_starts_a_new_session() {
        let home = std::env::temp_dir().join(format!("pie-resume-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let old_home = std::env::var_os("HOME");
        // SAFETY: 这个测试二进制里只有本条用例碰环境变量（lib 的用例是另一个进程）。
        unsafe { std::env::set_var("HOME", &home) };

        let root = std::env::temp_dir().join(format!("pie-resume-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sessions")).unwrap();
        let storage = pie::Storage::at(&root);
        let config = config::Config {
            ..config::Config::default()
        };
        let llm = pie::llm::LlmClient::new(&config).expect("client");
        let tools = pie::tools::Registry::builtins(Default::default());

        let agent =
            open_session(&config, &storage, true, None, llm, tools).expect("`-r` 没有历史不算失败");
        assert_eq!(
            agent.session.context().messages().len(),
            1,
            "新会话只有那条 system，没有任何对话"
        );
        assert!(
            agent.session.path.starts_with(storage.sessions()),
            "新会话落在 sessions/ 下：{}",
            agent.session.path.display()
        );
        // SAFETY: 同上
        unsafe {
            match old_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `--reserved-tokens` 认 `N` / `128k` / `auto`；坏值直接报错（不静默改配置）。
    #[test]
    fn reserved_tokens_overrides_are_parsed() {
        let mut config = config::Config::default();
        apply_overrides(&mut config, &cli(&["--reserved-tokens", "64k"])).expect("64k");
        assert_eq!(config.reserved_tokens, Some(64_000));
        apply_overrides(&mut config, &cli(&["--reserved-tokens", "auto"])).expect("auto");
        assert_eq!(config.reserved_tokens, None);
        assert!(apply_overrides(&mut config, &cli(&["--reserved-tokens", "不是数"])).is_err());
    }
}
