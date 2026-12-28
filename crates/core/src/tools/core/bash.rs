//! `bash`：shell 执行 + 子进程管线（`spawn_shell` / `collect` / `tail_lines`…，TUI 的 `!cmd` 共用）。

use crate::sync::LockExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    path.is_file()
}

fn on_path(file: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH");
    #[cfg(unix)]
    let path = path.or_else(|| Some("/bin:/usr/bin".into()));
    std::env::split_paths(&path?)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(file))
        .find(|path| executable(path))
}

#[cfg(windows)]
fn git_bash() -> Option<PathBuf> {
    use winreg::{RegKey, enums::*};
    // git-bash.exe is the GUI launcher. The interpreter lives under bin/.
    let from_git = on_path("git.exe").and_then(|git| {
        let dir = git.parent()?;
        let root = dir.parent()?;
        if dir.ends_with("bin")
            && ["mingw64", "mingw32", "usr"]
                .iter()
                .any(|part| root.ends_with(part))
        {
            root.parent().map(Path::to_owned)
        } else {
            Some(root.to_owned())
        }
    });
    let registered = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
        .into_iter()
        .filter_map(|hive| {
            let key = RegKey::predef(hive)
                .open_subkey(r"SOFTWARE\GitForWindows")
                .ok()?;
            key.get_value::<String, _>("InstallPath")
                .ok()
                .map(PathBuf::from)
        });
    let common = [
        ("ProgramFiles", "Git"),
        ("LOCALAPPDATA", r"Programs\Git"),
        ("ProgramFiles(x86)", "Git"),
    ]
    .into_iter()
    .filter_map(|(var, suffix)| std::env::var_os(var).map(|root| PathBuf::from(root).join(suffix)));
    from_git
        .into_iter()
        .chain(registered)
        .chain(common)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(r"bin\bash.exe"))
        .find(|p| p.is_file())
}

impl Shell {
    fn executable(&self) -> Option<PathBuf> {
        match self.program {
            #[cfg(windows)]
            "git-bash" => {
                static GIT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
                if let Some(p) = GIT.get().filter(|p| p.is_file()) {
                    return Some(p.clone());
                }
                let p = git_bash()?;
                let _ = GIT.set(p.clone());
                Some(p)
            }
            #[cfg(not(windows))]
            "git-bash" => None,
            #[cfg(windows)]
            "bash" => {
                let p = PathBuf::from(std::env::var_os("SystemRoot")?).join(r"System32\bash.exe");
                p.is_file().then_some(p)
            }
            name => on_path(&format!("{name}{}", std::env::consts::EXE_SUFFIX)),
        }
    }

    fn note(&self, cwd: &Path) -> String {
        let host = std::env::consts::OS;
        let syntax = match self.program {
            "pwsh" => "PowerShell 7 (pwsh)，使用 PowerShell 语法",
            "powershell" => "Windows PowerShell (powershell)，使用兼容 5.1 的语法，不支持 && 和 ||",
            "cmd" => "cmd.exe，使用 Windows 命令提示符语法",
            "git-bash" => "Git Bash (MSYS)，使用 Bash 语法，盘符路径通常写作 /c/...",
            "bash" if cfg!(windows) => {
                "WSL Bash，命令在 Linux 执行，Windows 盘符路径通常写作 /mnt/c/..."
            }
            "bash" if std::env::var_os("WSL_DISTRO_NAME").is_some() => "Bash (WSL Linux)",
            "sh" => "sh，使用 POSIX sh 语法",
            name => name,
        };
        let mut note = format!(
            "宿主 {host}，执行环境为 {syntax}。每次调用启动独立的非交互进程，目录和环境变量的更改不跨调用保留。"
        );
        if cfg!(windows) && matches!(self.program, "bash" | "git-bash") {
            let path = cwd.to_string_lossy();
            let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
            if let Some((drive, rest)) = path
                .split_once(':')
                .filter(|(d, _)| d.len() == 1 && d.as_bytes()[0].is_ascii_alphabetic())
            {
                let root = if self.program == "bash" { "/mnt" } else { "" };
                note.push_str(&format!(
                    "按默认挂载规则，工作目录为 {root}/{}{}。",
                    drive.to_ascii_lowercase(),
                    rest.replace('\\', "/")
                ));
            }
        }
        note
    }
}

#[derive(Default)]
struct LastShell(std::sync::Mutex<Option<(Vec<Shell>, Shell)>>);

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
    /// 私有参数：候选 shell 的名字（按优先级），`[tools.defaults.bash] _shells = ["pwsh", "cmd"]`。
    /// 不配 = 平台默认候选（[`Bash::DEFAULT_SHELLS`]）；认得的名字见 [`Shell::by_name`]。
    #[schemars(skip)]
    pub _shells: Option<Vec<String>>,
}

/// 一个 shell 候选：**程序名** + 命令前面那几个参数（命令本身跟最后）。
///
/// 名字 → 参数的对照表只有 [`Shell::by_name`] 一份：
///
/// | 名字 | 起法 |
/// |---|---|
/// | `git-bash` | Windows Git 安装目录下的 `bin/bash.exe -c` |
/// | `bash` / `sh` / `zsh` | `<shell> -c <命令>` |
/// | `cmd` | `cmd /C <命令>` |
/// | `powershell` / `pwsh` | `… -NoProfile -NonInteractive -Command <命令>` |
///
/// PowerShell 那两个前导参数不是装饰：`-NoProfile` 省掉启动开销、也不让用户 profile 改输出；
/// `-NonInteractive` 是必需的——`Piped` 模式 stdin 是空的，交互式提示（`-Confirm` 类）会一直
/// 卡到超时。
///
/// Windows 上 `bash` 固定走 System32 下的 WSL 启动器。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shell {
    pub program: &'static str,
    pub args: &'static [&'static str],
}

/// 认得的 shell 名字（告警里列给用户看）。
pub const SHELL_NAMES: [&str; 7] = ["git-bash", "bash", "sh", "zsh", "cmd", "powershell", "pwsh"];

impl Shell {
    /// 按名字认 shell（大小写不敏感、两头空白忽略）。认不出来 → `None`。
    pub fn by_name(name: &str) -> Option<Self> {
        let shell = match name.trim().to_ascii_lowercase().as_str() {
            "git-bash" => ("git-bash", &["-c"][..]),
            "bash" => ("bash", &["-c"][..]),
            "sh" => ("sh", &["-c"][..]),
            "zsh" => ("zsh", &["-c"][..]),
            "cmd" => ("cmd", &["/C"][..]),
            "powershell" => (
                "powershell",
                &["-NoProfile", "-NonInteractive", "-Command"][..],
            ),
            "pwsh" => ("pwsh", &["-NoProfile", "-NonInteractive", "-Command"][..]),
            _ => return None,
        };
        Some(Self {
            program: shell.0,
            args: shell.1,
        })
    }

    /// 是不是 PowerShell 系（`powershell` / `pwsh`）：输出编码那条修正只对它们。
    pub fn is_powershell(&self) -> bool {
        matches!(self.program, "powershell" | "pwsh")
    }
}

/// PowerShell 的**输出编码修正**（拼在命令前面）。
///
/// 为什么需要：`[Console]::OutputEncoding` 默认跟**控制台输出代码页**走（中文 Windows 是
/// 936/GBK），重定向时 PowerShell 写出来的就是 GBK 字节 → 我们按 UTF-8 解（`from_utf8_lossy`）
/// 就乱码。设成 UTF-8 后它自己的输出、连同命令里调的原生命令（`cmd /c …`，跟着改的控制台 CP）
/// 都是 UTF-8。
///
/// ⚠ 只在这个进程的输出**不是** UTF-8 时才拼（见 [`output_is_utf8`]）：系统级「Beta: Unicode
/// UTF-8」或控制台 `chcp 65001` 已经把代码页设成 65001 的机器上，这句子是多余的。
const PS_UTF8_PREFIX: &str = "[Console]::OutputEncoding=[Text.Encoding]::UTF8; ";

/// 子进程的输出**已经**是 UTF-8 吗（是就不拼 [`PS_UTF8_PREFIX`]）？
///
/// - 非 Windows：`pwsh` 在 Linux / macOS 上本来就用 UTF-8 → `true`；
/// - Windows：看**控制台输出代码页**（PowerShell 自己看的也是这一份，实测过 `chcp 65001`
///   之后它的 `[Console]::OutputEncoding.CodePage` 跟着变）：
///   - 挂了控制台 → `GetConsoleOutputCP()`；
///   - 没挂（返回 0）→ `GetOEMCP()`（系统级「Beta: Unicode UTF-8」打开时 ACP / OEMCP 一起变 65001）。
#[cfg(windows)]
fn output_is_utf8() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleOutputCP() -> u32;
        fn GetOEMCP() -> u32;
    }
    let cp = unsafe { GetConsoleOutputCP() };
    let cp = if cp == 0 { unsafe { GetOEMCP() } } else { cp };
    cp == 65001
}

#[cfg(not(windows))]
fn output_is_utf8() -> bool {
    true
}

/// 真正交给 shell 的那个命令行：PowerShell 系 **且**输出不是 UTF-8 → 前面拼上设定编码那一句；
/// 其他 shell（`bash` / `sh` / `zsh` / `cmd`）原样给（它们不吃 PowerShell 的表达式）。
fn shell_command(command: &str, shell: &Shell, output_is_utf8: bool) -> String {
    if shell.is_powershell() && !output_is_utf8 {
        format!("{PS_UTF8_PREFIX}{command}")
    } else {
        command.to_string()
    }
}

/// 配置里的候选名字（`_shells`）→ 候选表：按给的顺序，认不出的名字发一条 warn 并跳过；
/// 一个都不剩（没配 / 全认不出）→ 平台默认候选（[`Bash::DEFAULT_SHELLS`]）。
///
/// 返回值**永远非空**（[`spawn_shell`] 就靠它）。
pub fn resolve_shells(names: Option<&[String]>) -> Vec<Shell> {
    let mut out: Vec<Shell> = Vec::new();
    for name in names.unwrap_or_default() {
        match Shell::by_name(name) {
            Some(shell) if !out.contains(&shell) => out.push(shell),
            Some(_) => {} // 重复写的跳过（候选表是有序集合）
            None => crate::notice::warn(format!(
                "未知的 shell 名：{name}（认这些：{}）",
                SHELL_NAMES.join(" / ")
            )),
        }
    }
    if out.is_empty() {
        out = Bash::DEFAULT_SHELLS
            .iter()
            .map(|name| Shell::by_name(name).expect("默认候选名都得认得"))
            .collect();
    }
    out
}

impl Bash {
    /// 起 shell 的**默认候选**（按优先级；`[tools.defaults.bash] _shells` 没配时用它）：
    ///
    ///   - Unix：先 `bash`（模型写的多半是 bash 语法），起不来再退 `sh`。为什么要有退路：
    ///     OHOS / busybox / alpine 这类系统**根本没有 bash**，而 `execvp` 找 `bash` 时会把 PATH
    ///     里那些不可读目录下的同名文件算成 **EACCES 而不是 ENOENT**（OHOS 实测：
    ///     `PATH=/usr/local/bin:/bin:/usr/bin`，`/usr/bin/bash` 所在目录不可读 → `Os { code: 13 }`），
    ///     所以两种错都得换下一个候选。
    ///   - Windows：先 `pwsh`（PowerShell 7，同一套语法，输出默认 UTF-8），退 `powershell`（5.1，
    ///     任何机器都有），最后 `cmd` 保底（前两个都起不来时不至于没 shell 可用）。
    ///
    /// ⚠ **单一事实来源**：起进程一律走 [`spawn_shell`]（`bash` 工具与 TUI 的 `!cmd` 共用），
    /// 别在别处再写 shell 名 / 参数的字面量。
    #[cfg(unix)]
    const DEFAULT_SHELLS: [&'static str; 2] = ["bash", "sh"];
    #[cfg(not(unix))]
    const DEFAULT_SHELLS: [&'static str; 3] = ["pwsh", "powershell", "cmd"];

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

#[cfg(not(windows))]
pub type ShellChild = tokio::process::Child;

/// Keep the Windows job alive even when the shell exits before its output pipes close.
#[cfg(windows)]
pub struct ShellChild {
    child: tokio::process::Child,
    job: Option<crate::cancel::windows::Job>,
}
#[cfg(windows)]
impl From<tokio::process::Child> for ShellChild {
    fn from(child: tokio::process::Child) -> Self {
        Self { child, job: None }
    }
}
#[cfg(windows)]
impl std::ops::Deref for ShellChild {
    type Target = tokio::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.child
    }
}
#[cfg(windows)]
impl std::ops::DerefMut for ShellChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.child
    }
}
#[cfg(windows)]
impl ShellChild {
    pub async fn wait_with_output(self) -> std::io::Result<std::process::Output> {
        let output = self.child.wait_with_output().await?;
        if output.status.success()
            && let Some(job) = self.job
        {
            job.kill_on_close(false)?;
        }
        Ok(output)
    }
}

pub(crate) fn spawn_piped(cmd: &mut tokio::process::Command) -> std::io::Result<ShellChild> {
    #[cfg(windows)]
    {
        let (child, job) = crate::cancel::windows::spawn(cmd, false)?;
        Ok(ShellChild {
            child,
            job: Some(job),
        })
    }
    #[cfg(not(windows))]
    cmd.spawn()
}

/// 起一个跑 `command` 的 shell 进程。
///
/// 输出：stdout 一根管道；**stderr 在 unix 上被 `dup2(1, 2)` 并进同一根**（顺序稳定、只有一条流）；
/// Windows 上没有 `pre_exec` / dup2 → stderr 是**另一根**管道，调用方必须也读它（[`drain_lines`]），
/// 否则命令往 stderr 写满管道缓冲（约 64KB）就会把自己卡死，而那些字也一个都看不到。
///
/// 候选怎么起看 [`Shell`]（名字 → 参数的对照表只有 [`Shell::by_name`] 一份），候选表由调用方
/// 给（[`resolve_shells`]：配置的 `_shells` 或平台默认）：逐个试，`ENOENT`（没这个件）与
/// `EACCES`（PATH 里那个目录不可读）都算「这个候选不行」，换下一个；其余错（以及全部候选
/// 都起不来）带上 shell 名直接抛出去。`shells` 为空是调用方的错（[`resolve_shells`] 不交空表）。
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
    shells: &[Shell],
) -> std::io::Result<ShellChild> {
    spawn_selected(command, mode, cwd, shells).map(|(child, _)| child)
}

fn spawn_selected(
    command: &str,
    mode: ShellMode,
    cwd: Option<&Path>,
    shells: &[Shell],
) -> std::io::Result<(ShellChild, Shell)> {
    let mut last: Option<(&'static str, std::io::Error)> = None;
    // 输出已经是 UTF-8 就不拼修正前缀（探一次，这次 spawn 的所有候选共用）
    let utf8 = output_is_utf8();
    for shell in shells {
        let Some(path) = shell.executable() else {
            last = Some((shell.program, std::io::ErrorKind::NotFound.into()));
            continue;
        };
        let mut cmd = tokio::process::Command::new(path);
        for arg in shell.args {
            cmd.arg(arg);
        }
        cmd.arg(shell_command(command, shell, utf8));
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
        let spawned = match mode {
            ShellMode::Piped => spawn_piped(&mut cmd),
            ShellMode::Foreground => cmd.spawn().map(ShellChild::from),
        };
        match spawned {
            Ok(child) => return Ok((child, *shell)),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                last = Some((shell.program, e));
            }
            Err(e) => return Err(with_shell(e, shell.program)),
        }
    }
    // 所有候选都起不来：报**最后一个**的错（带上它的名字——不然一句 “Permission denied”
    // 看不出是哪个 shell）
    let (shell, e) = last.expect("候选非空");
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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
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
    // Windows 前台命令直接继承当前控制台，保留交互和 Ctrl-C。
    #[cfg(not(unix))]
    let _ = cmd;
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
    child: impl Into<ShellChild>,
    timeout: Option<std::time::Duration>,
    cancel: Option<crate::cancel::Cancel>,
    stream: Option<&str>,
) -> std::io::Result<Ended> {
    collect_on(
        &crate::ui::Port::default(),
        child.into(),
        timeout,
        cancel,
        stream,
    )
    .await
}
async fn collect_on(
    port: &crate::ui::Port,
    mut child: ShellChild,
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
    #[cfg(not(windows))]
    let pid = child.id().unwrap_or(0);

    let mut out = Vec::new();
    let mut err = Vec::new();
    // stdout / stderr 各有自己的 `Streamer`（两个 reader 在 `join!` 里并发，共用 `&mut` 会
    // 撞借用；加锁又要为一个纯同步的调用付锁钱）。推出去就是**各自到达的顺序**；
    // 最终正文仍是“先 stdout 后 stderr”（那是两个 consumer，不必一致）。
    let mut out_sink = Streamer::new(stream);
    let mut err_sink = Streamer::new(stream);
    out_sink.port = port.clone();
    err_sink.port = port.clone();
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
        #[cfg(not(windows))]
        crate::cancel::kill_group(pid, crate::cancel::SIGKILL);
        #[cfg(windows)]
        match &child.job {
            Some(job) => job.terminate()?,
            None => {
                let _ = child.start_kill();
            }
        }
        // 杀完给 3s 回收（D-state 进程不能把调用方拖死）
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await;
    }

    let stdout = String::from_utf8_lossy(&out).into_owned();
    let stderr = String::from_utf8_lossy(&err).into_owned();
    if timed_out || cancelled {
        let mut output = stdout;
        output.push_str(&stderr);
        if cancelled {
            return Ok(Ended::Cancelled { output });
        }
        let secs = timeout.map(|d| d.as_secs() as i64).unwrap_or(0);
        return Ok(Ended::TimedOut { output, secs });
    }
    let status = waited.expect("未取消/未超时必然等到结果")?;
    // A successful command may intentionally launch a detached program (e.g. pie app).
    #[cfg(windows)]
    if status.success()
        && let Some(job) = &child.job
    {
        job.kill_on_close(false)?;
    }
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
    port: crate::ui::Port,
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
            port: Default::default(),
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
            self.port.stream(&key, chunk);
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
    let mut lines: Vec<&str> = text.lines().rev().take(n).collect();
    lines.reverse();
    lines.join("\n")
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
    fn system_note(ctx: &SystemNoteContext<'_>) -> Option<String> {
        let names = ctx
            .config
            .get("_shells")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            });
        let shells = resolve_shells(names.as_deref());
        let last = ctx.state.get_or_init(LastShell::default);
        let previous = last
            .0
            .lock_ok()
            .as_ref()
            .filter(|(choices, _)| choices == &shells)
            .map(|(_, s)| *s);
        let selected = previous
            .filter(|s| s.executable().is_some())
            .or_else(|| shells.into_iter().find(|s| s.executable().is_some()));
        Some(
            selected
                .map(|s| s.note(ctx.cwd))
                .unwrap_or_else(|| "当前未找到可用的 Shell。".into()),
        )
    }

    async fn call(self, ctx: Ctx) -> ToolResult {
        let Self {
            command,
            timeout_seconds,
            _max_lines,
            _max_bytes,
            _allow_cmds,
            _shells,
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
        // 命令交给 shell（`bash -c` / `sh -c`；Windows 默认 `pwsh -NoProfile -NonInteractive -Command`，
        // 退 `powershell` / `cmd`）——候选、参数、进程组与管道只在 [`spawn_shell`] 一处。
        // 候选表：`[tools.defaults.bash] _shells` 配了听配的，没配用平台默认。
        let shells = resolve_shells(_shells.as_deref());
        let child =
            match spawn_selected(&command, ShellMode::Piped, Some(&ctx.session.cwd), &shells) {
                Ok((child, shell)) => {
                    *ctx.state.get_or_init(LastShell::default).0.lock_ok() = Some((shells, shell));
                    child
                }
                Err(e) => return err(format!("启动失败: {e}")),
            };
        // 收输出 + 超时 + 取消：三态都保留已读输出（超时/取消时它往往是唯一的线索）。
        // 超时：参数 `timeout_seconds`（模型给的 / `[tools.bash]` 注入的默认值）> 缺省；
        // **显式 0 = 不限时**。`kill_group` 与「先 drop future 再取缓冲」的细节都住在 [`collect`]。
        let limit = effective_timeout(timeout_seconds, None);
        // 实时把输出推给界面（`ui::stream`，key = 这次调用的 call id；没有 id 就退回工具名）。
        // 一次性模式没人订阅 → `ui::stream` 自己丢掉，零渲染开销。
        let key = ctx.stream_key().to_string();
        let ended =
            match collect_on(&ctx.state.ui, child, limit, ctx.cancel.clone(), Some(&key)).await {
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
                (text, Status::Timeout { secs })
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

    /// shell 名字 → 起法（程序 + 前导参数）。PowerShell 那两个前导参数不是装饰：`-NonInteractive`
    /// 尤其不能少（`Piped` 的 stdin 是空的，交互式提示会一直卡到超时）。
    #[test]
    fn shell_names_map_to_program_and_flags() {
        assert_eq!(
            Shell::by_name("bash"),
            Some(Shell {
                program: "bash",
                args: &["-c"]
            })
        );
        assert_eq!(
            Shell::by_name(" sh "),
            Some(Shell {
                program: "sh",
                args: &["-c"]
            }),
            "两头空白忽略"
        );
        assert_eq!(
            Shell::by_name("zsh"),
            Some(Shell {
                program: "zsh",
                args: &["-c"]
            })
        );
        assert_eq!(
            Shell::by_name("CMD"),
            Some(Shell {
                program: "cmd",
                args: &["/C"]
            }),
            "大小写不敏感"
        );
        assert_eq!(
            Shell::by_name("powershell"),
            Some(Shell {
                program: "powershell",
                args: &["-NoProfile", "-NonInteractive", "-Command"]
            })
        );
        assert_eq!(
            Shell::by_name("pwsh"),
            Some(Shell {
                program: "pwsh",
                args: &["-NoProfile", "-NonInteractive", "-Command"]
            })
        );
        // 认不出来 → None（不猜参数：宁可不认，也不瞎传 flag）
        assert_eq!(Shell::by_name("nu"), None);
        assert_eq!(Shell::by_name(""), None);

        // 平台默认候选里写的名字必须都认得（手滑写错会在这条上炸）
        for name in Bash::DEFAULT_SHELLS {
            assert!(Shell::by_name(name).is_some(), "默认候选 {name} 得认得");
        }
        // Windows 默认：先 PowerShell 7，退 5.1，最后 cmd 保底
        #[cfg(not(unix))]
        assert_eq!(Bash::DEFAULT_SHELLS, ["pwsh", "powershell", "cmd"]);
    }

    /// 配置里的 `_shells` → 候选表：按给的顺序、去重；认不出的名字跳过（发 warn）；
    /// 一个都不剩（没配 / 全认不出）→ 平台默认候选。
    #[test]
    fn resolve_shells_honors_config_and_falls_back() {
        let names: Vec<String> = ["cmd", "sh", "cmd", "nu"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let got = resolve_shells(Some(&names));
        assert_eq!(
            got.iter().map(|s| s.program).collect::<Vec<_>>(),
            ["cmd", "sh"],
            "按配置顺序、去重；认不出的（nu）跳过"
        );

        // 没配 → 平台默认
        let default = resolve_shells(None);
        assert_eq!(
            default.iter().map(|s| s.program).collect::<Vec<_>>(),
            Bash::DEFAULT_SHELLS.to_vec()
        );
        // 全认不出 → 也回退平台默认（不至于没 shell 可用）
        let bogus = vec!["nope".to_string()];
        assert_eq!(resolve_shells(Some(&bogus)), default);
    }

    /// PowerShell 的输出编码修正只拼在 PowerShell 系、**且控制台不是 UTF-8** 时；
    /// 已经是 UTF-8（或别的 shell）就原样给命令。
    #[test]
    fn powershell_utf8_prefix_only_when_needed() {
        let pwsh = Shell::by_name("pwsh").expect("pwsh");
        let ps = Shell::by_name("powershell").expect("powershell");
        let bash = Shell::by_name("bash").expect("bash");
        let cmd = Shell::by_name("cmd").expect("cmd");

        assert!(pwsh.is_powershell() && ps.is_powershell());
        assert!(!bash.is_powershell() && !cmd.is_powershell());

        // 控制台不是 UTF-8（中文 Windows 默认 936）→ PowerShell 系拼上设定编码那一句
        assert_eq!(
            shell_command("Write-Output '中文'", &pwsh, false),
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8; Write-Output '中文'"
        );
        assert_eq!(
            shell_command("echo hi", &ps, false),
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8; echo hi"
        );
        // 已经是 UTF-8（全局 Beta UTF-8 / chcp 65001）→ 不拼
        assert_eq!(
            shell_command("Write-Output '中文'", &pwsh, true),
            "Write-Output '中文'"
        );
        // 其他 shell 永遠不动
        for shell in [bash, cmd] {
            assert_eq!(
                shell_command("echo hi", &shell, false),
                "echo hi",
                "{} 不吃 PowerShell 的表达式",
                shell.program
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_job_stops_descendants_even_after_shell_exit() {
        use std::{
            os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
            time::Duration,
        };
        use tokio::io::AsyncBufReadExt;
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::*,
        };
        for cancel in [false, true] {
            // The first shell exits while the second still holds both output pipes.
            let mut child = spawn_shell(
                "(Start-Process powershell.exe -NoNewWindow -PassThru -ArgumentList '-NoProfile -Command Start-Sleep 15').Id",
                ShellMode::Piped,None,&[Shell::by_name("powershell").unwrap()]).unwrap();
            let mut reader = tokio::io::BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(6), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let pid = line.trim().parse::<u32>().expect("grandchild pid");
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            assert!(!handle.is_null());
            let process = unsafe { OwnedHandle::from_raw_handle(handle) };
            child.stdout = Some(reader.into_inner());
            tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                unsafe { WaitForSingleObject(process.as_raw_handle(), 0) },
                WAIT_TIMEOUT
            );
            let token = crate::cancel::Cancel::new();
            if cancel {
                token.cancel();
            }
            let result = collect(child, Some(Duration::from_millis(150)), Some(token), None)
                .await
                .unwrap();
            assert!(matches!(
                (cancel, result),
                (true, Ended::Cancelled { .. }) | (false, Ended::TimedOut { .. })
            ));
            assert_eq!(
                unsafe { WaitForSingleObject(process.as_raw_handle(), 2000) },
                WAIT_OBJECT_0
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn system_note_git_bash() {
        let shell = Shell::by_name("git-bash").unwrap();
        let Some(path) = shell.executable() else {
            return;
        };
        assert!(path.ends_with(r"bin\bash.exe"));
        assert!(shell.note(Path::new(r"D:\pie")).contains("/d/pie"));
        let out = spawn_shell("uname -s", ShellMode::Piped, None, &[shell])
            .unwrap()
            .wait_with_output()
            .await
            .unwrap();
        let uname = String::from_utf8_lossy(&out.stdout);
        assert!(uname.contains("MINGW") || uname.contains("MSYS"), "{uname}");
        let wsl = Shell::by_name("bash").unwrap();
        assert!(wsl.note(Path::new(r"D:\pie")).contains("/mnt/d/pie"));
        if let Some(p) = wsl.executable() {
            assert!(p.ends_with(r"System32\bash.exe"));
        }
    }

    /// 候选链：第一个起不来（`ENOENT`）就换下一个，命令照样跑出来；全起不来报**带名字**的错。
    #[tokio::test]
    async fn spawn_shell_falls_back_to_the_next_candidate() {
        let missing = Shell {
            program: "pie-no-such-shell",
            args: &["-c"],
        };
        let good = Shell::by_name(if cfg!(windows) { "cmd" } else { "sh" }).unwrap();
        let child =
            spawn_shell("echo hi", ShellMode::Piped, None, &[missing, good]).expect("该退到 sh");
        match collect(child, None, None, None).await.expect("收完") {
            Ended::Done { stdout, code, .. } => {
                assert_eq!(code, 0);
                assert_eq!(stdout.trim(), "hi");
            }
            other => panic!("该正常结束：{other:?}"),
        }

        match spawn_shell("echo hi", ShellMode::Piped, None, &[missing]) {
            Ok(_) => panic!("该起不来"),
            Err(e) => assert!(
                e.to_string().contains("pie-no-such-shell"),
                "报错要带上是哪个 shell：{e}"
            ),
        }
    }
}
