//! `bash`：shell 执行 + 子进程管线（`spawn_shell` / `collect` / `tail_lines`…，TUI 的 `!cmd` 共用）。
//!
//! 原在 `src/tools/core.rs`（单文件）里，拆出来时**逻辑一行没改**，只搬位置 + 补 `use`。

use std::process::Stdio;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::core::*;
/// 执行 shell 命令，返回 stdout / stderr（**无 tty**：stdin 为空、无控制终端）。
///
/// 交互式命令在这里跑不了（编辑器 / 密码 / 确认提示）：请改用非交互参数
/// （`git commit -m` / `-y` / `--no-pager` / `ssh -o BatchMode=yes`），或把这一步交给用户。
#[derive(Deserialize, JsonSchema)]
pub struct Bash {
    /// Shell command to execute
    pub command: String,
    /// 超时秒数（可选；缺省 `DEFAULT_TIMEOUT_SECS`，`0` = 不限时）。
    /// `[tools.bash] timeout_seconds = N` 会给它一个默认值（模型显式给的优先）。
    pub timeout_seconds: Option<i64>,
    /// 私有参数：由配置注入，不进 schema
    #[schemars(skip)]
    pub _max_lines: Option<i64>,
    #[schemars(skip)]
    pub _max_bytes: Option<i64>,
    /// 私有参数：受限模式（`--tools` 给了子命令白名单）时注入，command 首词必须命中
    #[schemars(skip)]
    pub _allow_cmds: Option<Vec<String>>,
}

impl Bash {
    /// 起 shell 的**候选**（按优先级）：Unix 先 `bash`（模型写的多半是 bash 语法），起不来再退 `sh`。
    ///
    /// 为什么要有退路：OHOS / busybox / alpine 这类系统**根本没有 bash**，而 `execvp` 找 `bash`
    /// 时会把 PATH 里那些不可读目录下的同名文件算成 **EACCES 而不是 ENOENT**（OHOS 实测：
    /// `PATH=/usr/local/bin:/bin:/usr/bin`，`/usr/bin/bash` 所在目录不可读 → `Os { code: 13 }`），
    /// 所以两种错都得换下一个候选。
    ///
    /// ⚠ **单一事实来源**：起进程一律走 [`spawn_shell`]（`bash` 工具与 TUI 的 `!cmd` 共用），
    /// 别在别处再写 `bash` / `sh` / `-c` 的字面量。
    #[cfg(unix)]
    const SHELLS: [&'static str; 2] = ["bash", "sh"];
    #[cfg(not(unix))]
    const SHELLS: [&'static str; 1] = ["cmd"];

    /// 运行 shell 时传的选项：`bash -c <cmd>` / `sh -c <cmd>` / `cmd /C <cmd>`。
    #[cfg(unix)]
    const SHELL_FLAG: &'static str = "-c";
    #[cfg(not(unix))]
    const SHELL_FLAG: &'static str = "/C";

    /// 输出行数的**兜底上限**：`[tools.bash] _max_lines` 没配时用它。
    ///
    /// 行数取 [`DYNAMIC_LIMITS`] 的一半（2000 → 1000）：动态工具重跑一次未必便宜，bash 的命令
    /// 重跑一次就有，所以同一份字节预算下行数可以更紧。
    ///
    /// 为什么要有兜底（原本 `_max_lines`/`_max_bytes` 默认都是 `None` = 不设上限）：不设上限时
    /// 一次 `print` 就能把几十 MB 塞进**一条** tool 消息，之后每个请求都把整段历史重发一遍 →
    /// 网关（openresty 的 `client_max_body_size`）直接回 413，而且压不动（水位只认 API 上报的
    /// `prompt_tokens`，413 没有 usage）。实测被 78 MB 的字体 dump 坑过一次。
    ///
    /// 语义不变：`_max_lines` 显式写 `0` 仍是「正文空、全文落盘」，只有 **None** 才取兜底。
    const DEFAULT_MAX_LINES: i64 = 1000;

    /// 输出字节数的**兜底上限**（128 KiB，与 [`DYNAMIC_LIMITS`] 同量级）：理由同上。
    ///
    /// 单行超长也受限（[`head_prefix`] 会从行内切到预算处，退到字符边界），所以一条几百 KB 的
    /// 长行不会整行塞进 tool 消息 —— 兜底对「一次性 dump 成一行」和「几万行」一样有效。
    const DEFAULT_MAX_BYTES: i64 = 128 * 1024;
}

/// 起子进程时给它的**终端形态**。
///
/// 两种路径在「stdio / 进程组 / 要不要 tty」上是相反的，参数化一遍就好过在两个地方各写一套：
///
/// | | `Piped`（模型跑的 `bash`） | `Foreground`（人的 `!!cmd`） |
/// |---|---|---|
/// | stdin | 空（`/dev/null`，读到就说 EOF） | 继承真终端 |
/// | stdout/stderr | 管道 | 继承真终端 |
/// | 会话 / 控制终端 | `setsid`：新会话、**无控制终端**（`/dev/tty` 打不开） | 留在原地（必须有控制终端，`vim` 才能用） |
/// | 进程组 | 新会话自带（`pgid = pid`），`kill_group` 照样能杀 | 新进程组，但需调用方把它提成前台组（`tcsetpgrp`） |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellMode {
    /// 管道 + 无 tty：给模型的数据通道（输出能收、能落盘）。
    Piped,
    /// 继承真终端：给用户的前台作业（`vim` / `git commit` / `ssh` 密码）。
    Foreground,
}

/// 起一个跑 `command` 的 shell 进程。
///
/// 输出：stdout 一根管道；**stderr 在 unix 上被 `dup2(1, 2)` 并进同一根**（顺序稳定、只有一条流）；
/// Windows 上没有 `pre_exec` / dup2 → stderr 是**另一根**管道，调用方必须也读它（[`drain_lines`]），
/// 否则命令往 stderr 写满管道缓冲（约 64KB）就会把自己卡死，而那些字也一个都看不到。
///
/// 候选与选项见 `Bash::SHELLS` / `Bash::SHELL_FLAG`：逐个试，`ENOENT`（没这个件）与
/// `EACCES`（PATH 里那个目录不可读）都算「这个候选不行」，换下一个；其余错（以及全部候选
/// 都起不来）带上 shell 名直接抛出去。
///
/// 独立进程组与「stderr 进 stdout」也在这儿：**只杀 shell 本体**会让它起的子孙变孤儿、
/// 一直抱着管道写端，取消/超时就会卡到子孙自然退出（`cancel::kill_group` 靠的就是这个进程组）。
///
/// `mode` 定 stdio 与「有没有控制终端」的形态（见 [`ShellMode`]）；`Piped` 还会把 stdin 接成
/// `/dev/null` —— 否则 TUI 下子进程会**继承 raw mode 的终端**，`vim` / `git commit` 能直接抢键盘，
/// 把界面搞死。
pub fn spawn_shell(
    command: &str,
    mode: ShellMode,
    cwd: Option<&std::path::Path>,
) -> std::io::Result<tokio::process::Child> {
    let mut last: Option<(&'static str, std::io::Error)> = None;
    for shell in Bash::SHELLS {
        let mut cmd = tokio::process::Command::new(shell);
        cmd.arg(Bash::SHELL_FLAG).arg(command);
        // 会话级 cwd（`Pie::open(dir)` 设的）：不给就继承进程 cwd（CLI / TUI 的 `!` 命令）
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        match mode {
            ShellMode::Piped => {
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                grouped(cmd.as_std_mut());
            }
            ShellMode::Foreground => {
                cmd.stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit());
                foreground(cmd.as_std_mut());
            }
        }
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                last = Some((shell, e));
            }
            Err(e) => return Err(with_shell(e, shell)),
        }
    }
    // 所有候选都起不来：报**最后一个**的错（带上它的名字——不然一句 “Permission denied”
    // 看不出是哪个 shell）
    let (shell, e) = last.expect("SHELLS 非空");
    Err(with_shell(e, shell))
}

/// 读完一根管道，按行追加进 `sink`（保留原始字节，不做行重整）。
///
/// 两个消费者：[`Bash::call`] 与 TUI 的 `!cmd`（`tui::app::exec_shell`）。两边都必须把 stderr 也读掉
/// —— 见 [`spawn_shell`] 关于平台的说明（unix 上它读到的是立即 EOF：那根 fd 已在子进程里被 dup2 换掉）。
pub async fn drain_lines<R: tokio::io::AsyncRead + Unpin>(reader: R, sink: &mut Vec<String>) {
    use tokio::io::AsyncBufReadExt;
    let mut reader = tokio::io::BufReader::new(reader);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        sink.push(String::from_utf8_lossy(&buf).into_owned());
    }
}

/// 给错误带上 shell 名（`启动失败: sh: Permission denied (os error 13)`）——kind 保留，方便调用方判。
fn with_shell(e: std::io::Error, shell: &str) -> std::io::Error {
    std::io::Error::new(e.kind(), format!("{shell}: {e}"))
}
// ---------------------------------------------------------------- 子进程（bash / !cmd 共用）

/// 一个子进程的**结局**。三态都带着**已读输出**——超时/取消时它往往是唯一的线索。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// 自己退出了：`stdout` / `stderr` **分开给**（谁拼谁定）。
    ///
    /// 为什分开：bash 那边 stderr 早就在 `dup2` 里并进了 stdout（这里 `stderr` 恒空，拼一下等价），
    /// 而 **bin 工具的出参是 JSON**（`docs/tool-contract.md §8`）——stderr 并进去就把信封揺了。
    Done {
        stdout: String,
        stderr: String,
        code: i32,
    },
    TimedOut {
        output: String,
        secs: i64,
    },
    Cancelled {
        output: String,
    },
}

impl Ended {
    /// 已读到的输出（三态都有；`Done` 是**拼好的** stdout+stderr，只给诊断用）。
    pub fn output(&self) -> &str {
        match self {
            Self::Done { stdout, .. } => stdout,
            Self::TimedOut { output, .. } | Self::Cancelled { output } => output,
        }
    }
}

/// 起进程的公共 configure（`Piped` 路径）：**脱开控制终端** + 独立会话 + **stderr 并进 stdout**。
///
/// 三件事：
///   - `setsid()`：子进程成为新会话 / 新进程组的首领（`pgid = pid`）→ `kill_group` 照样能杀；
///     同时**失去控制终端**，`/dev/tty` 打不开 → `vim` / `ssh` 密码提示这类会**直接失败**，
///     而不是在 raw mode 的终端上抢键盘；
///   - stdin 由调用方接 `/dev/null`（见 [`spawn_shell`]）；
///   - `dup2(1, 2)`：stderr 并进 stdout，一根流、顺序稳定（Windows 没有 `pre_exec`，由调用方拼）。
///
/// ⚠ 不能与 `process_group(0)` 叠：先把自己变成进程组首领的话 `setsid()` 会 `EPERM`。
pub fn grouped(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::dup2(1, 2) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

/// 起进程的公共 configure（`Foreground` 路径）：只开一个**新进程组**，**不**碰会话 / 控制终端。
///
/// 为什么只到进程组：交还终端时子进程必须有自己的进程组，调用方才能用 `tcsetpgrp` 把它提成
/// 前台组（Ctrl-C / Ctrl-Z / `SIGWINCH` 都按前台组派发）；但**绝不能** `setsid`——那会丢掉
/// 控制终端，`vim` 一起来就 `inappropriate ioctl`。
pub fn foreground(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        unsafe {
            cmd.pre_exec(|| {
                // 这里**没有作业控制**：Ctrl-Z 把子进程停住就再没人把它拉回来（`wait()` 会挂死），
                // 所以让它在 exec 前就把 SIGTSTP 设成忽略 —— 忽略的处置会跨 exec 继承。
                libc::signal(libc::SIGTSTP, libc::SIG_IGN);
                Ok(())
            });
        }
    }
}

/// 收一个子进程的输出：读流 + 超时 + 取消，**三态都保留已读输出**。
///
/// `timeout = None` 表示不限时；超时/取消走 `kill_group`（杀掉整个进程组），
/// 然后先 `drop` 读取 future 再取缓冲区——否则「报错后才卡住」的那段输出会丢。
///
/// `stream = Some(key)` 时**边读边发**（`crate::ui::stream`）：TUI 那条工具行能实时看到输出；
/// `None` = 不推（一次性模式 / 「只想要最后结果」的调用方）。
pub async fn collect(
    mut child: tokio::process::Child,
    timeout: Option<std::time::Duration>,
    cancel: Option<crate::cancel::Cancel>,
    stream: Option<&str>,
) -> std::io::Result<Ended> {
    // 读流 + 攒进 `buf` + 顺手节流推给界面。
    //
    // 节流三道闸（`Streamer`）：时间（≥100ms）、大小（≥8 KiB）、总量（≤256 KiB）。
    // 为什么要限：一条 `yes` / 一个几 MB 的 dump 一帧能发上千个事件，而界面只留尾部 8 KiB
    // —— 多发一个字节都是白花的 CPU 与队列内存。结尾 `flush` 保证“最后那点”不丢。
    async fn read_all<R: tokio::io::AsyncRead + Unpin>(
        reader: Option<R>,
        buf: &mut Vec<u8>,
        sink: &mut Streamer,
    ) {
        let Some(mut reader) = reader else { return };
        use tokio::io::AsyncReadExt as _;
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    sink.push(&chunk[..n]);
                }
            }
        }
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let pid = child.id().unwrap_or(0);
    let kill = || crate::cancel::kill_group(pid, crate::cancel::SIGKILL);

    let mut out = Vec::new();
    let mut err = Vec::new();
    // stdout / stderr 各有自己的 `Streamer`（两个 reader 在 `join!` 里并发，共用 `&mut` 会
    // 撞借用；加锁又要为一个纯同步的调用付锁钱）。推出去就是**各自到达的顺序**；
    // 最终正文仍是“先 stdout 后 stderr”（那是两个 consumer，不必一致）。
    let mut out_sink = Streamer::new(stream);
    let mut err_sink = Streamer::new(stream);
    let mut reading = Box::pin(async {
        let (_, _, status) = tokio::join!(
            read_all(stdout, &mut out, &mut out_sink),
            read_all(stderr, &mut err, &mut err_sink),
            child.wait(),
        );
        out_sink.finish();
        err_sink.finish();
        status
    });
    let mut cancel_waiter = Box::pin(async {
        match cancel {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    });

    let mut timed_out = false;
    let mut cancelled = false;
    let waited = if let Some(limit) = timeout {
        tokio::select! {
            r = tokio::time::timeout(limit, &mut reading) => match r {
                Ok(status) => Some(status),
                Err(_) => {
                    timed_out = true;
                    None
                }
            },
            _ = &mut cancel_waiter => {
                cancelled = true;
                None
            }
        }
    } else {
        tokio::select! {
            status = &mut reading => Some(status),
            _ = &mut cancel_waiter => {
                cancelled = true;
                None
            }
        }
    };
    // 先放开借用再取缓冲区
    drop(reading);
    drop(cancel_waiter);

    if timed_out || cancelled {
        kill();
        // 杀完给 3s 回收（D-state 进程不能把调用方拖死）
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await;
    }

    let stdout = String::from_utf8_lossy(&out).into_owned();
    let stderr = String::from_utf8_lossy(&err).into_owned();
    let mut output = stdout.clone();
    output.push_str(&stderr);
    if cancelled {
        return Ok(Ended::Cancelled { output });
    }
    if timed_out {
        let secs = timeout.map(|d| d.as_secs() as i64).unwrap_or(0);
        return Ok(Ended::TimedOut { output, secs });
    }
    let status = waited.expect("未取消/未超时必然等到结果")?;
    Ok(Ended::Done {
        stdout,
        stderr,
        code: exit_code(&status),
    })
}

/// 把读到的东西**边读边推**给界面（`crate::ui::stream`），带三道闸（见 [`collect`]）。
///
/// 不住在异步任务里：两个 reader 在同一个 `join!` 里共一个 `&mut`，不需要锁也不需要 channel。
///
/// 三道闸：时间（≥ 100ms）、大小（每次 ≤ 8 KiB）、总量（≤ 256 KiB）。为什么限：
/// 一条 `yes` / 一个几 MB 的 dump 一帧能发上千个事件，而界面只留尾部 8 KiB —— 多发一个
/// 字节都是白花的 CPU 与队列内存。收尾 `finish()` 保证“最后那点”不丢。
struct Streamer {
    /// `None` = 不推（一次性模式 / 不需要实时输出的调用方）
    key: Option<String>,
    /// 攒着还没发的（节流窗口内的字节）
    pending: String,
    /// 上次真的发出去的时刻
    last: std::time::Instant,
    /// 已经发出去的字节数（总量闸）
    sent: usize,
}

impl Streamer {
    const BATCH: usize = 8 * 1024;
    const EVERY: std::time::Duration = std::time::Duration::from_millis(100);
    const TOTAL: usize = 256 * 1024;

    fn new(key: Option<&str>) -> Self {
        Self {
            key: key.map(str::to_string),
            pending: String::new(),
            last: std::time::Instant::now(),
            sent: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if self.key.is_none() || self.sent >= Self::TOTAL {
            return;
        }
        self.pending.push_str(&String::from_utf8_lossy(bytes));
        if self.pending.len() >= Self::BATCH || self.last.elapsed() >= Self::EVERY {
            self.flush();
        }
    }

    /// 把攒下的发掉（单次 ≤ [`Self::BATCH`] 字节；总量到了就不再发）。
    fn flush(&mut self) {
        let Some(key) = self.key.clone() else { return };
        while !self.pending.is_empty() && self.sent < Self::TOTAL {
            let mut cut = self.pending.len().min(Self::BATCH);
            while cut > 0 && !self.pending.is_char_boundary(cut) {
                cut -= 1; // 中文不能切坏
            }
            if cut == 0 {
                break; // 一个字符都比 BATCH 大（理论上不会）：留着下次
            }
            let rest = self.pending.split_off(cut);
            let chunk = std::mem::replace(&mut self.pending, rest);
            self.sent += chunk.len();
            crate::ui::stream(&key, chunk);
        }
        self.last = std::time::Instant::now();
    }

    /// 收尾：最后那点不留着。
    fn finish(&mut self) {
        self.flush();
    }
}

/// 取一段文本的**尾部** `n` 行（超时/取消时附在正文后面用）。
pub fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// 进程退出码，**按 shell 的口径**：正常退出用它的 `code`；被信号杀掉记 `128 + 信号号`
/// （= 你在自己终端里敲完命令 `echo $?` 看到的那个数，如 `kill -9` → 137）。
///
/// 为什么不就直接用 `status.code()`：被信号杀掉时它给 `None`，以前一律写 `-1` —— 模型/用户
/// 只看到一句 `exit=-1`，既不知道是信号，也不知道是哪个。`-1` 现在只留给「连信号都拿不到」的情形。
pub fn exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(status) {
        return 128 + signal;
    }
    -1
}

impl Tool for Bash {
    async fn call(self, ctx: Ctx) -> ToolResult {
        let Self {
            command,
            timeout_seconds,
            _max_lines,
            _max_bytes,
            _allow_cmds,
        } = self;
        // 受限模式（`--tools` 给了子命令白名单）：首词不在白名单里就直接回错，不启动进程
        if let Some(allow) = &_allow_cmds {
            let first = command.split_whitespace().next().unwrap_or("");
            if !allow.iter().any(|c| c == first) {
                let got = if first.is_empty() {
                    "(空命令)"
                } else {
                    first
                };
                // 正文不带头区前缀（旧式的 `[bash] `）：失败语义由 `status` 承载（`session` 这边
                // 会把 `ToolError` 包成 `[工具错误] …`，那是**它**的事，不是工具自己的）
                return err(format!(
                    "本次仅允许以这些命令开头: {}（收到: {got}）",
                    allow.join(", ")
                ));
            }
        }
        // 命令交给 shell（`bash -c`，没有 bash 就 `sh -c`；Windows 是 `cmd /C`）——候选、选项、
        // 进程组与管道只在 [`spawn_shell`] 一处。
        let child = match spawn_shell(&command, ShellMode::Piped, Some(&ctx.session.cwd)) {
            Ok(child) => child,
            Err(e) => return err(format!("启动失败: {e}")),
        };
        // 收输出 + 超时 + 取消：三态都保留已读输出（超时/取消时它往往是唯一的线索）。
        // 超时：参数 `timeout_seconds`（模型给的 / `[tools.bash]` 注入的默认值）> 缺省；
        // **显式 0 = 不限时**。`kill_group` 与「先 drop future 再取缓冲」的细节都住在 [`collect`]。
        let limit = effective_timeout(timeout_seconds, None);
        // 实时把输出推给界面（`ui::stream`，key = 这次调用的 call id；没有 id 就退回工具名）。
        // 一次性模式没人订阅 → `ui::stream` 自己丢掉，零渲染开销。
        let key = ctx.stream_key().to_string();
        let ended = match collect(child, limit, ctx.cancel.clone(), Some(&key)).await {
            Ok(ended) => ended,
            Err(e) => return err(format!("等待子进程失败: {e}")),
        };
        let (out, status) = match ended {
            Ended::Done {
                stdout,
                stderr,
                code,
            } => {
                let status = if code == 0 {
                    Status::Success
                } else {
                    Status::Failed
                };
                // 与以前一脉相承：shell 的 stderr 已经 `dup2` 进 stdout（这里 `stderr` 通常空），
                // 真有时也拼在尾巴上——`bash` 的正文是给人/模型读的一整段，不分开。
                let mut out = stdout;
                out.push_str(&stderr);
                (out, status)
            }
            Ended::TimedOut { output, secs } => {
                // 秒数与终态由 `Status::Timeout { secs }` 承载（`to_text` 注入
                // `status: "timeout"` + `timeout_secs`），正文里不再重复。
                // 超时的头号原因就是「命令在等人」：这里的提示要直接给出改法，
                // 否则模型只会重试同一条命令。
                let mut text = format!(
                    "命令超时，可能仍在后台运行：{command}\n\
                     若它在等输入（编辑器 / 密码 / 确认），这里没法输入：请改用非交互参数\
                     （`git commit -m` / `-y` / `--no-pager` / `ssh -o BatchMode=yes`），\
                     或把这一步交给用户执行。"
                );
                let tail = tail_lines(&output, 20);
                if !tail.trim().is_empty() {
                    text.push_str("\n\n");
                    text.push_str(&tail);
                }
                return Ok(ToolOutput::text(text).with_status(Status::Timeout { secs }));
            }
            Ended::Cancelled { .. } => {
                return Ok(ToolOutput::text(crate::cancel::CANCEL_TEXT).cancelled());
            }
        };

        // shell 的 stdout 不可再生（进程一结束就没了）→ 超限就把**全文**落盘、正文只留头段预览。
        // （截断/落盘/指针的规矩都住在 `ToolBody::fit` 里一处。）
        let body = ToolBody::fit(
            &ctx,
            &out,
            Limits {
                lines: Some(_max_lines.unwrap_or(Self::DEFAULT_MAX_LINES)),
                bytes: Some(_max_bytes.unwrap_or(Self::DEFAULT_MAX_BYTES)),
            },
        );
        Ok(ToolOutput {
            headers: Header::new(),
            body,
            attachments: Vec::new(),
            status,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 接住 `ui::stream` 发出来的东西（`(key, chunk)`）。
    type Got = std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>;

    fn sink() -> (Got, crate::ui::Guard) {
        let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let copy = std::sync::Arc::clone(&got);
        let guard = crate::ui::install(move |msg| {
            if let crate::ui::Msg::Notice(crate::ui::Notice::Stream { key, chunk }) = msg {
                copy.lock().unwrap().push((key, chunk));
            }
        });
        (got, guard)
    }

    /// `Streamer` 的三道闸：时间、大小（≥ 8 KiB 立刻发）、总量（256 KiB 封顶）；
    /// `key = None` 一个字节都不发（一次性模式 / 不需要实时输出的调用方）。
    #[test]
    fn streamer_throttles_and_caps() {
        // `ui::install` 是全局槽：与其它装 sink 的用例串起来（否则并行时会互相偷）
        let _serial = crate::ui::test_serial();
        let (got, _guard) = sink();

        // 小块：先攒着，收尾时一次发出去
        let mut s = Streamer::new(Some("c1"));
        s.push("你好".as_bytes());
        assert!(got.lock().unwrap().is_empty(), "攒着，不立刻发");
        s.finish();
        assert_eq!(
            got.lock().unwrap().as_slice(),
            [("c1".to_string(), "你好".to_string())]
        );
        got.lock().unwrap().clear();

        // 大块（≥ BATCH）：满一批就发
        let mut s = Streamer::new(Some("c2"));
        s.push(&vec![b'x'; Streamer::BATCH]);
        assert_eq!(got.lock().unwrap().len(), 1, "满一批就发：{:?}", got);
        got.lock().unwrap().clear();

        // 总量闸：超过 TOTAL 之后不再发（界面只留尾部 8 KiB，再发没人看得见）
        let mut s = Streamer::new(Some("c3"));
        for _ in 0..(Streamer::TOTAL / Streamer::BATCH + 8) {
            s.push(&vec![b'y'; Streamer::BATCH]);
        }
        s.finish();
        let sent: usize = got.lock().unwrap().iter().map(|(_, c)| c.len()).sum();
        assert!(
            sent <= Streamer::TOTAL + Streamer::BATCH,
            "总量该封顶：{sent}"
        );
        got.lock().unwrap().clear();

        // 没有 key：一个字节都不发
        let mut s = Streamer::new(None);
        s.push(&vec![b'z'; Streamer::BATCH * 2]);
        s.finish();
        assert!(got.lock().unwrap().is_empty(), "没订阅就不该发");
    }

    /// 真跑一个子进程：`collect` 会把它吐的东西**边读边推**（key = 这次调用的 id），
    /// 而最终正文仍是完整的一份。
    ///
    /// 锁要跨 await 握着（不握着的话中间被别的用例抢走 sink，断言就随机假红）——
    /// 这里不存在“持锁等同一把锁”的环形，所以允许。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn collect_streams_while_running() {
        let _serial = crate::ui::test_serial();
        let (got, _guard) = sink();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg("printf 'a\\nb\\n'")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = cmd.spawn().expect("起 sh");
        let ended = collect(child, None, None, Some("call-1"))
            .await
            .expect("收完");
        match ended {
            Ended::Done { stdout, code, .. } => {
                assert_eq!(code, 0);
                assert_eq!(stdout, "a\nb\n", "最终正文照旧是完整的一份");
            }
            other => panic!("该正常结束：{other:?}"),
        }
        // 只看**我这个 key** 的：`ui::stream` 是进程级的，同一个测试二进制里别的用例（`session`
        // 那边跑真 `bash`）也会往它里推。
        let seen = got.lock().unwrap();
        let mine: Vec<String> = seen
            .iter()
            .filter(|(k, _)| k == "call-1")
            .map(|(_, c)| c.clone())
            .collect();
        let joined = mine.concat();
        assert_eq!(joined, "a\nb\n", "流式那一份也得一字不差：{seen:?}");
    }
}
