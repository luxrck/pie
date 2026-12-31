//! 长活 Python 宿主的**传输 + 进程生命周期**。
//!
//! 形状：一个子进程 + **一行一条 JSON**（一问一答、靠 `id` 配对、**应答可乱序**）：
//!
//! ```text
//! stdout 第一行  ← 驱动启动清单 {"ready":true}
//! stdin  每行    → {"id":N, …}
//! stdout 之后    ← {"id":N, …}
//! ```
//!
//! 几条踩过的规矩：
//!   - **首行永远是清单**：启动期就把「驱动起不来 / 卡在 import」暴露出来，而不是拖到第一次调用；
//!   - **读线程独占 stdout**：`read_line` 不是 cancel-safe，进了 `select!` 会留半行、把后续帧全部错位
//!     —— 所以调用方只等 `oneshot`，取消/超时**永远不需要碰读循环**；
//!   - **应答路由带「进程代」**：进程死了懒重启，重启后老调用的 `id` 可能和新调用撞上 → 只清自己那一代；
//!   - **起进程 = 独立进程组**（`process_group(0)`）+ `kill_on_drop`：取消按组杀（[`crate::cancel::kill_group`]），
//!     谁都不管它时也不留孤儿；
//!   - 子进程 stderr 留**尾巴**（出错时附在消息里，比如 `ModuleNotFoundError: IPython`），
//!     需要的话再逐行转成告警（`Spec::stderr_prefix`）。
//!
//! `repl` 早先自己实现过一套：一个 owner task 串行「读请求 → 写帧 → 读帧 → 应答」，理由只是绕
//! 「`read_exact` 不是 cancel-safe」。换成读线程 + `oneshot` 之后同样安全，还白拿「多请求在飞 +
//! 乱序应答」，而且取消/超时不必再靠「杀进程」把读循环逼出来。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinHandle;

use crate::cancel::{self, Cancel};
use crate::sync::LockExt;

/// 启动期等清单的上限：驱动卡在 import 时别把 `pie` 也拖住。
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);

/// 默认解释器：Unix `python3`，其它 `python`（`repl` / `pyplugin` 共用同一份）。
#[cfg(unix)]
pub const DEFAULT_PYTHON: &str = "python3";
#[cfg(not(unix))]
pub const DEFAULT_PYTHON: &str = "python";

/// 子进程 stderr 最多留几行（出错时附在消息里）。
const STDERR_TAIL: usize = 20;

/// 怎么起这个宿主。字段直接摆着，`new` 只给最常见的三件。
#[derive(Clone)]
pub struct Spec {
    /// 错误消息 / 告警里的名字：`[repl] …`。
    pub label: String,
    /// 解释器（调用方解析好：`[python] interpreter` → `envs/base` → `python3`，`~` 已展开）。
    pub python: String,
    /// 驱动正文（`-c` 传进去；官方的用 `include_str!` 嵌，测试传假驱动）。
    pub driver: String,
    /// 交给驱动的文件（`pyplugin` 的工具文件；`repl` 空）。
    pub files: Vec<PathBuf>,
    /// 额外环境变量（`PIE_TRANSCRIPT` 之类）。
    pub env: Vec<(String, String)>,
    /// 子进程的工作目录（会话级 cwd）；`None` = 继承进程 cwd。
    pub cwd: Option<PathBuf>,
    /// `Some(prefix)` = 子进程 stderr 逐行转成 `[prefix] …` 告警；`None` = 只留尾巴。
    pub stderr_prefix: Option<String>,
    pub handshake_timeout: Duration,
}

impl Spec {
    pub fn new(label: &str, python: &str, driver: &str) -> Self {
        Self {
            label: label.to_string(),
            python: python.to_string(),
            driver: driver.to_string(),
            files: Vec::new(),
            env: Vec::new(),
            cwd: None,
            stderr_prefix: None,
            handshake_timeout: HANDSHAKE_TIMEOUT,
        }
    }
}

/// 取消 / 超时怎么打断这次请求：给进程组发 `sig`（**尽量保住状态**），
/// 再等 `grace` 里驱动自己回帧；及时回就保留解释器，否则按组 `SIGKILL`。
///
/// （以前还有个「直接 kill、不商量」的变体，只服务 pyplugin 的取消；repl 只用协商式，删了。）
#[derive(Clone, Copy, Debug)]
pub struct Interrupt {
    pub sig: i32,
    pub grace: Duration,
}

/// 一次请求的结局。
#[derive(Debug)]
pub enum Outcome {
    Reply(Value),
    Cancelled,
    NotStarted,
    TimedOut(Option<Value>),
}

/// 排队、启动、写入和等应答共用同一个截止时间。
pub async fn stopped(cancel: Option<&Cancel>, deadline: Option<tokio::time::Instant>) -> Outcome {
    tokio::select! {
        _ = async {
            match cancel {
                Some(c) => c.cancelled().await,
                None => std::future::pending().await,
            }
        } => Outcome::Cancelled,
        _ = async {
            match deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        } => Outcome::NotStarted,
    }
}

// Future 被调用方丢弃时也不能留下半帧或仍在运行的单元格。
struct InFlight<'a> {
    host: &'a PyHost,
    id: u64,
    pid: u32,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if self.host.pending.lock_ok().remove(&self.id).is_some() {
            self.host.terminate(self.pid);
        }
    }
}

/// `id` →（**进程代**，应答通道）。见模块头「应答路由带进程代」。
type Pending = Arc<Mutex<HashMap<u64, (u64, oneshot::Sender<Value>)>>>;

/// 握手也可能被取消。子进程、同组后代及 stderr 读取任务共用同一个生命周期。
struct HostProcess {
    child: Child,
    #[cfg(windows)]
    _job: cancel::windows::Job,
    stderr: tokio::task::AbortHandle,
}

impl Drop for HostProcess {
    fn drop(&mut self) {
        self.stderr.abort();
        if let Some(pid) = self.child.id() {
            cancel::kill_group(pid, cancel::SIGKILL);
        }
    }
}

/// 驱动正文超过这么多字节就**落临时文件**，不用 `-c` 传。
///
/// Windows 的 `CreateProcess` 命令行上限是 **32767 字符**，而 `repl` 的驱动正文 12 KB ——
/// 现在还没撞上限，但留这条阈值免得驱动一长大就在 Windows 上悄悄起不来。
/// 阈值取 8 KB：当前驱动就走文件那条路（`python <文件>`），行为与 `-c` 一致。
const MAX_INLINE_DRIVER: usize = 8 * 1024;

/// 临时驱动文件名的序号（同一进程可以有好几个宿主：每个会话一个 `repl`）。
static DRIVER_SEQ: AtomicU64 = AtomicU64::new(1);

/// 一个长活 Python 宿主：有进程就写、没有就起、死了下次调用懒重启。
pub struct PyHost {
    spec: Spec,
    /// 驱动正文太长时落的临时文件（`None` = 直接走 `-c`）。见 [`MAX_INLINE_DRIVER`]。
    /// 生命周期跟这个 `PyHost` 走：最后一个 `Arc` 掉了就删（懒重启复用同一份文件）。
    driver_file: Option<PathBuf>,
    /// 写通道（`None` = 还没起 / 已死）。
    ///
    /// `Arc` 是为了让**读线程**也能写 —— 宿主发来的 `call` 帧由读线程接、回执也得由它写
    /// （那两个方向共用这根管道）。
    stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
    /// 当前进程的 pid（0 = 没有）——信号路径**只读它，不碰锁**（取消要能立刻发出去）。
    pid: Arc<AtomicU32>,
    // Windows venv 的 python.exe 可能是启动器，真正解释器有独立的 pid。
    #[cfg(windows)]
    interrupt_pid: AtomicU32,
    shutdown: Mutex<Option<(u32, Cancel)>>,
    pending: Pending,
    next_id: AtomicU64,
    generation: AtomicU64,
    /// 子进程 stderr 的尾巴（出错时附上）。
    stderr_tail: Arc<Mutex<Vec<String>>>,
    /// **事件帧的出口**（`{"event": …}` 那些行：进度 / 流式输出）。
    ///
    /// 与应答（`id` 配对）分开：事件可以有任意多条、不需要谁来等。没装（`None`）就丢掉。
    events: EventSink,
    calls: CallHandler,
}

/// 事件出口：宿主每收到一条 `{"event": …}` 就调一次（在**读线程**上跑，要快）。
pub type EventSink = Arc<Mutex<Option<Arc<dyn Fn(&Value) + Send + Sync>>>>;

type CallHandler = Arc<Mutex<Option<Arc<dyn Fn(&Value) -> Value + Send + Sync>>>>;

impl PyHost {
    /// 起一个宿主：spawn + 读首行清单（原样返回，由调用方解释）。
    pub async fn start(spec: &Spec) -> Result<(Arc<Self>, Value), String> {
        // 正文太长就不走 `-c`（Windows 命令行的 32767 字符上限，见 [`MAX_INLINE_DRIVER`]）。
        let driver_file = if spec.driver.len() > MAX_INLINE_DRIVER {
            let seq = DRIVER_SEQ.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("pie-driver-{}-{seq}.py", std::process::id()));
            // ⚠ 必须补一行 **coding cookie**，否则 macOS 自带的 Python 3.9 会在
            // 「一行里多字节字符超过几百字节」时误报
            // `SyntaxError: Non-UTF-8 code starting with '\xe5'` —— 那是 CPython 老版本
            // tokenizer 的读缓冲区边界 bug（多字节序列被切在块边界上），**`-c` 那条路不会踩**
            // （源码是已解码的 str）。实测：同一份中文文本，400 字节一行必挂、加 cookie 就好。
            // 驱动里中文注释/文档串很多，不补这行 `repl` 在系统 Python 上直接起不来。
            let mut body = String::with_capacity(spec.driver.len() + 24);
            body.push_str("# -*- coding: utf-8 -*-\n");
            body.push_str(&spec.driver);
            crate::storage::write_tmp(&path, body.as_bytes(), Some(0o600), false).map_err(|e| {
                format!("[{}] 写驱动文件失败（{}）: {e}", spec.label, path.display())
            })?;
            Some(path)
        } else {
            None
        };
        let host = Arc::new(Self {
            spec: spec.clone(),
            driver_file,
            stdin: Arc::new(AsyncMutex::new(None)),
            pid: Arc::new(AtomicU32::new(0)),
            #[cfg(windows)]
            interrupt_pid: AtomicU32::new(0),
            shutdown: Mutex::new(None),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(1),
            generation: AtomicU64::new(0),
            stderr_tail: Arc::new(Mutex::new(Vec::new())),
            events: Arc::new(Mutex::new(None)),
            calls: Arc::new(Mutex::new(None)),
        });
        let (manifest, stdin) = host.spawn().await?;
        *host.stdin.lock().await = Some(stdin);
        Ok((host, manifest))
    }

    /// 在读线程上同步回答解释器的查询。处理器不得阻塞或再次请求解释器。
    pub fn on_call(&self, handler: impl Fn(&Value) -> Value + Send + Sync + 'static) {
        *self.calls.lock_ok() = Some(Arc::new(handler));
    }

    /// 装一个**事件出口**（`{"event": …}` 帧的消费者）：进度 / 流式输出走这里。
    ///
    /// 每条事件在**读线程**上同步回调 —— 别在里面做重活（`ui::progress` 这种就够）。
    pub fn on_event(&self, sink: Arc<dyn Fn(&Value) + Send + Sync>) {
        *self.events.lock_ok() = Some(sink);
    }

    /// 起子进程 + 读首行清单，把剩下的 stdout 交给读线程；返回 `stdin` 让调用方自己存
    /// （不能由这儿去锁 `self.stdin`：`ensure` 正持着它）。
    async fn spawn(&self) -> Result<(Value, ChildStdin), String> {
        let spec = &self.spec;
        let mut cmd = tokio::process::Command::new(&spec.python);
        // `-X utf8`：中文经 stdin/stdout 进出不靠 locale；`-u`：别让 stdout 缓冲住一行应答
        cmd.arg("-X").arg("utf8").arg("-u");
        // 会话级 cwd：内核里的相对路径（`open("a.txt")`、`!ls`）跟 `bash` 看到的是同一个目录
        if let Some(dir) = &spec.cwd {
            cmd.current_dir(dir);
        }
        // 长正文走临时文件（`python <文件> <插件…>`）；短的就还 `-c`（`sys.argv[1:]` 两种一样）
        match &self.driver_file {
            Some(path) => {
                cmd.arg(path);
            }
            None => {
                cmd.arg("-c").arg(&spec.driver);
            }
        }
        cmd.args(&spec.files);
        for (key, value) in &spec.env {
            cmd.env(key, value);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.kill_on_drop(true); // 谁都不管它时别留孤儿（配合读线程）
        #[cfg(unix)]
        cmd.process_group(0); // 独立进程组：取消/超时按组发信号
        #[cfg(windows)]
        let spawned = cancel::windows::spawn(&mut cmd, false);
        #[cfg(not(windows))]
        let spawned = cmd.spawn().map(|child| (child, ()));
        let (mut child, _job) = spawned.map_err(|e| {
            format!(
                "[{}] 启动解释器失败（{}）: {e}（可用 [python] interpreter 指到别的解释器）",
                spec.label, spec.python
            )
        })?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");

        self.stderr_tail.lock_ok().clear();
        let stderr_task = tokio::spawn(stderr_loop(
            stderr,
            Arc::clone(&self.stderr_tail),
            spec.stderr_prefix.clone(),
        ));
        let process = HostProcess {
            child,
            #[cfg(windows)]
            _job,
            stderr: stderr_task.abort_handle(),
        };

        let mut reader = BufReader::new(stdout);
        let mut first = String::new();
        let got = tokio::time::timeout(spec.handshake_timeout, reader.read_line(&mut first)).await;
        let manifest = match got {
            Err(_) => {
                let tail = self.drain_stderr(stderr_task).await;
                return Err(format!(
                    "[{}] 宿主 {}s 内没有给出清单（驱动是不是卡在 import 了？）{tail}",
                    spec.label,
                    spec.handshake_timeout.as_secs()
                ));
            }
            Ok(Err(e)) => {
                let tail = self.drain_stderr(stderr_task).await;
                return Err(format!("[{}] 读清单失败: {e}{tail}", spec.label));
            }
            Ok(Ok(0)) => {
                let tail = self.drain_stderr(stderr_task).await;
                return Err(format!("[{}] 宿主没有给出清单就退出了{tail}", spec.label));
            }
            Ok(Ok(_)) => match serde_json::from_str::<Value>(first.trim()) {
                Ok(value) => value,
                Err(e) => {
                    let tail = self.drain_stderr(stderr_task).await;
                    return Err(format!(
                        "[{}] 清单不是合法 JSON: {e}（原文: {}）{tail}",
                        spec.label,
                        first.trim()
                    ));
                }
            },
        };
        // 清单读完了才交棒：读线程接着用同一个 `BufReader`（它可能已经把后续字节缓冲进去了）。
        let pid = process.child.id().unwrap_or(0);
        let shutdown = Cancel::new();
        *self.shutdown.lock_ok() = Some((pid, shutdown.clone()));
        #[cfg(windows)]
        self.interrupt_pid.store(
            manifest
                .get("interrupt_pid")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(pid),
            Ordering::SeqCst,
        );
        self.pid.store(pid, Ordering::SeqCst);
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        tokio::spawn(reader_loop(
            reader,
            process,
            shutdown,
            // 读线程不能持有写端，否则最后一个宿主释放后双方都还在等对方关闭。
            Arc::downgrade(&self.stdin),
            Arc::clone(&self.pending),
            Arc::clone(&self.pid),
            generation,
            spec.label.clone(),
            Arc::clone(&self.events),
            Arc::clone(&self.calls),
        ));
        Ok((manifest, stdin))
    }

    /// 确保有一个活着的进程（懒重启；重启时清单丢掉——调用方早就用过了）。
    async fn ensure(&self) -> Result<tokio::sync::MutexGuard<'_, Option<ChildStdin>>, String> {
        let mut guard = self.stdin.lock().await;
        if guard.is_none() || self.pid.load(Ordering::SeqCst) == 0 {
            *guard = None;
            let (_, stdin) = self.spawn().await?;
            *guard = Some(stdin);
        }
        Ok(guard)
    }

    pub async fn request(
        &self,
        payload: Value,
        cancel: Option<&Cancel>,
        deadline: Option<tokio::time::Instant>,
        interrupt: Interrupt,
    ) -> Result<Outcome, String> {
        if !payload.is_object() {
            return Err(format!("[{}] 请求体必须是 JSON 对象", self.spec.label));
        }
        let stop = stopped(cancel, deadline);
        tokio::pin!(stop);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = payload;
        msg["id"] = json!(id); // 上面查过是对象
        let mut line = serde_json::to_string(&msg)
            .map_err(|e| format!("[{}] 请求序列化失败: {e}", self.spec.label))?;
        line.push('\n');

        let (tx, mut rx) = oneshot::channel();
        let pid;
        let _in_flight;
        {
            // 锁只护「挂上应答通道 + 写一行」，不等应答：应答可以乱序回来。
            let mut guard = tokio::select! {
                biased;
                reason = &mut stop => return Ok(reason),
                ready = self.ensure() => ready?,
            };
            let Some(stdin) = guard.as_mut() else {
                return Err(format!("[{}] 宿主没起来", self.spec.label));
            };
            let generation = self.generation.load(Ordering::SeqCst);
            {
                let mut pending = self.pending.lock_ok();
                pid = self.pid.load(Ordering::SeqCst);
                if pid == 0 {
                    return Err(format!("[{}] 宿主已退出，下次调用会重启", self.spec.label));
                }
                pending.insert(id, (generation, tx));
            }
            _in_flight = InFlight {
                host: self,
                id,
                pid,
            };
            let written = tokio::select! {
                reason = &mut stop => return Ok(match reason {
                    Outcome::Cancelled => Outcome::Cancelled,
                    _ => Outcome::TimedOut(None),
                }),
                result = async {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.flush().await
                } => result,
            };
            if let Err(e) = written {
                // 写不进去 = 管道断了（进程刚死）→ 标记待重启，本次调用算失败
                return Err(format!(
                    "[{}] 写请求失败: {e}{}",
                    self.spec.label,
                    self.stderr_suffix()
                ));
            }
        }

        tokio::select! {
            reply = &mut rx => match reply {
                Ok(value) => Ok(Outcome::Reply(value)),
                Err(_) => Err(format!(
                    "[{}] 宿主没有应答（进程可能已退出，下次调用会重启）",
                    self.spec.label
                )),
            },
            reason = &mut stop => {
                let reply = self.interrupt(pid, interrupt, &mut rx).await;
                Ok(match reason {
                    Outcome::Cancelled => Outcome::Cancelled,
                    _ => Outcome::TimedOut(reply),
                })
            }
        }
    }

    async fn interrupt(
        &self,
        pid: u32,
        interrupt: Interrupt,
        rx: &mut oneshot::Receiver<Value>,
    ) -> Option<Value> {
        if self.pid.load(Ordering::SeqCst) != pid {
            return None;
        }
        let target = pid;
        #[cfg(windows)]
        let target = if interrupt.sig == cancel::SIGINT {
            self.interrupt_pid.load(Ordering::SeqCst)
        } else {
            target
        };
        cancel::kill_group(target, interrupt.sig);
        match tokio::time::timeout(interrupt.grace, rx).await {
            Ok(Ok(reply)) => Some(reply),
            _ => {
                self.terminate(pid);
                None
            }
        }
    }

    fn terminate(&self, pid: u32) {
        if self
            .pid
            .compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            cancel::kill_group(pid, cancel::SIGKILL);
            if let Some((active, shutdown)) = self.shutdown.lock_ok().as_ref()
                && *active == pid
            {
                shutdown.cancel();
            }
        }
    }

    /// 给 stderr 读线程一点时间把尾巴收干净（子进程刚退出时它还在读），再拼成一句后缀。
    async fn drain_stderr(&self, task: JoinHandle<()>) -> String {
        let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
        self.stderr_suffix()
    }

    /// 出错时附上的 stderr 尾巴（没有就是空串）。
    fn stderr_suffix(&self) -> String {
        let tail = self.stderr_tail.lock_ok().clone();
        if tail.is_empty() {
            String::new()
        } else {
            format!("；宿主 stderr：{}", tail.join("\n").trim())
        }
    }
}

/// 读线程：按 `id` 把应答交还对应的调用；`call` 帧交给同步查询处理器；
/// EOF（进程死了 / 被杀了）→ 丢掉**本代**在飞的调用。
///
/// ⚠ 两个方向的 `id` 各用各的键：rust → host 是 `id`，host → rust 是 `call`；回执用 `call_reply`
/// （**不**复用 `id`：两边各自从 1 开始数，同一个键会撞）。
#[allow(clippy::too_many_arguments)] // 都是长活任务的必要句柄，包成结构体只是换个地方列
async fn reader_loop(
    reader: BufReader<ChildStdout>,
    mut process: HostProcess,
    shutdown: Cancel,
    stdin: std::sync::Weak<AsyncMutex<Option<ChildStdin>>>,
    pending: Pending,
    active_pid: Arc<AtomicU32>,
    generation: u64,
    label: String,
    events: EventSink,
    calls: CallHandler,
) {
    let pid = process.child.id().unwrap_or(0);
    let mut lines = reader.lines();
    loop {
        let line = tokio::select! {
            _ = shutdown.cancelled() => {
                // 正常释放先让解释器读到 EOF 并执行退出清理。强制终止无须再等。
                if active_pid.load(Ordering::SeqCst) == pid {
                    let _ = tokio::time::timeout(Duration::from_millis(500), process.child.wait()).await;
                }
                break;
            },
            line = lines.next_line() => match line {
                Ok(Some(line)) => line,
                _ => break,
            },
        };
        if active_pid.load(Ordering::SeqCst) != pid {
            break;
        }
        let value = match serde_json::from_str::<Value>(&line) {
            Ok(value) => value,
            Err(e) => {
                crate::notice::warn(format!("[{label}] 应答不是合法 JSON: {e}（{line}）"));
                continue;
            }
        };
        if let Some(call_id) = value.get("call").and_then(Value::as_u64) {
            let handler = calls.lock_ok().clone();
            let result = match handler {
                Some(handle) => handle(&value),
                None => json!({"ok": false, "error": "这个宿主没有动作处理器"}),
            };
            let reply = json!({"call_reply": call_id, "result": result}).to_string() + "\n";
            let Some(stdin) = stdin.upgrade() else { break };
            let mut guard = stdin.lock().await;
            if active_pid.load(Ordering::SeqCst) != pid {
                break;
            }
            let Some(child_stdin) = guard.as_mut() else {
                continue;
            };
            if let Err(e) = child_stdin.write_all(reply.as_bytes()).await {
                crate::notice::warn(format!("[{label}] 写动作回执失败: {e}"));
                break;
            } else {
                let _ = child_stdin.flush().await;
            }
            continue;
        }
        // **事件帧**（`{"event": …}`）：进度 / 流式输出，任意多条，不参与应答配对。
        if value.get("event").is_some() {
            if let Some(sink) = events.lock_ok().as_ref().cloned() {
                sink(&value);
            }
            continue;
        }
        match value.get("id").and_then(Value::as_u64) {
            Some(id) => {
                if let Some((_, tx)) = pending.lock_ok().remove(&id) {
                    let _ = tx.send(value);
                }
            }
            // 没有 id 的行 = 宿主连请求都认不出来（协议外的东西）→ 当告警
            None => {
                if let Some(err) = value.get("error").and_then(Value::as_str) {
                    crate::notice::warn(format!("[{label}] {err}"));
                }
            }
        }
    }
    // 进程没了：把自己这一代还挂着的应答通道丢掉（丢弃 = 调用方拿到「没有应答」）。
    // 已经启动下一代时，旧进程迟到的 EOF 不能把新进程标死。
    let _ = active_pid.compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst);
    pending
        .lock_ok()
        .retain(|_, (gen_of, _)| *gen_of != generation);
}

/// stderr 读线程：留尾巴 + （可选）逐行转成告警。
async fn stderr_loop(stderr: ChildStderr, tail: Arc<Mutex<Vec<String>>>, prefix: Option<String>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(prefix) = &prefix {
            crate::notice::warn(format!("[{prefix}] {line}"));
        }
        let mut tail = tail.lock_ok();
        tail.push(line);
        if tail.len() > STDERR_TAIL {
            tail.remove(0);
        }
    }
}

impl Drop for PyHost {
    fn drop(&mut self) {
        if let Some((_, shutdown)) = self.shutdown.lock_ok().take() {
            shutdown.cancel();
        }
        if let Some(path) = self.driver_file.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 有 python3 才跑（本模块的测试都要真解释器；没有就跳过，与 `repl` 的测试同款）。
    /// 测试里的「别打断」：这些用例不取消也不超时，signal/grace 都不会走到。
    fn no_interrupt() -> Interrupt {
        Interrupt {
            sig: 0,
            grace: Duration::ZERO,
        }
    }

    fn python3() -> Option<&'static str> {
        std::process::Command::new(DEFAULT_PYTHON)
            .args(["-c", "pass"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
            .then_some(DEFAULT_PYTHON)
    }

    /// 假驱动：按 `delay` 毫秒延迟后回帧，把 `echo` 原样带回来。
    const ECHO: &str = r#"
import json, os, sys, time
inp = os.fdopen(os.dup(sys.stdin.fileno()), "r", encoding="utf-8", buffering=1)
out = os.fdopen(os.dup(sys.stdout.fileno()), "w", encoding="utf-8", buffering=1)
out.write(json.dumps({"ready": True}) + "\n"); out.flush()
while True:
    line = inp.readline()
    if not line:
        break
    req = json.loads(line)
    if req.get("exit"):
        sys.exit(0)
    time.sleep(req.get("delay", 0) / 1000.0)
    out.write(json.dumps({"id": req["id"], "echo": req.get("echo"), "pid": os.getpid()}) + "\n")
    out.flush()
"#;

    /// **事件帧**（`{"event": …}`）走 sink，**不打断应答配对**：驱动先发两帧事件、再回那一帧
    /// 带 `id` 的应答，`request` 必须拿到应答而不是被事件带偏。
    #[tokio::test]
    async fn event_frames_go_to_the_sink_not_the_reply() {
        let Some(_py) = python3() else { return };
        const TALKATIVE: &str = r#"
import json, os, sys
inp = os.fdopen(os.dup(sys.stdin.fileno()), "r", encoding="utf-8", buffering=1)
out = os.fdopen(os.dup(sys.stdout.fileno()), "w", encoding="utf-8", buffering=1)
out.write(json.dumps({"ready": True}) + "\n"); out.flush()
while True:
    line = inp.readline()
    if not line:
        break
    req = json.loads(line)
    out.write(json.dumps({"event": "progress", "text": "1/2"}) + "\n")
    out.write(json.dumps({"event": "stream", "stream": "stdout", "chunk": "tick"}) + "\n")
    out.write(json.dumps({"event": "progress", "text": "2/2"}) + "\n")
    out.write(json.dumps({"id": req["id"], "stdout": "done"}) + "\n")
    out.flush()
"#;
        let host = start(TALKATIVE).await;
        let got: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_out = Arc::clone(&got);
        host.on_event(Arc::new(move |value: &Value| {
            sink_out.lock_ok().push(value.clone());
        }));

        let out = host
            .request(json!({}), None, None, no_interrupt())
            .await
            .expect("回帧");
        let value = match out {
            Outcome::Reply(value) => value,
            _ => panic!("不该被取消/超时"),
        };
        assert_eq!(value["stdout"], "done", "应答照旧按 id 配对");

        // 事件是**异步**读线程回调的：给它几毫秒落地
        for _ in 0..100 {
            if got.lock_ok().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let events = got.lock_ok().clone();
        assert_eq!(events.len(), 3, "三帧事件都该到：{events:?}");
        assert_eq!(events[0]["text"], "1/2");
        assert_eq!(events[1]["chunk"], "tick");
        assert_eq!(events[2]["text"], "2/2");
    }

    async fn start(driver: &str) -> Arc<PyHost> {
        let py = python3().expect("调用方先查过");
        let spec = Spec::new("test", py, driver);
        PyHost::start(&spec).await.expect("宿主该起来").0
    }

    /// 驱动不吐清单就退出（比如缺 IPython）→ `start` 直接报错，并且**带上它的 stderr**。
    #[tokio::test]
    async fn handshake_failure_carries_stderr() {
        let Some(_py) = python3() else { return };
        let spec = Spec::new(
            "test",
            DEFAULT_PYTHON,
            "import sys\nsys.stderr.write('boom: no IPython\\n')\nsys.exit(3)\n",
        );
        let err = match PyHost::start(&spec).await {
            Ok(_) => panic!("驱动没吐清单，不该起来"),
            Err(e) => e,
        };
        assert!(err.contains("没有给出清单"), "{err}");
        assert!(err.contains("no IPython"), "stderr 要带上：{err}");
    }

    /// 驱动正文超过 `MAX_INLINE_DRIVER` → 落临时文件、用 `python <文件>` 跑（而不是 `-c`）：
    /// Windows 命令行上限 32767 字符，而 pyplugin 的正文已经 35 KB。行为必须与 `-c` 完全一样
    /// （`sys.argv[1:]` 还是那批插件文件）。
    #[tokio::test]
    async fn a_long_driver_goes_through_a_temp_file() {
        let Some(_py) = python3() else { return };
        // 正文里必须有一段**长中文行**：那正是 CPython 3.9 tokenizer 会炸的形状
        // （加 coding cookie 之前这条测试会挂，见 `PyHost::start` 里的注释）。
        let driver = format!(
            "{}\nPIE_LONG_CJK = {:?}\n{ECHO}",
            "#".repeat(MAX_INLINE_DRIVER),
            "中文".repeat(400)
        );
        let spec = Spec::new("test", DEFAULT_PYTHON, &driver);
        let (host, manifest) = PyHost::start(&spec).await.expect("长正文也能起");
        assert_eq!(manifest["ready"], true);
        assert!(host.driver_file.is_some(), "该走临时文件那条路");
        let path = host.driver_file.clone().expect("有路径");
        assert!(path.exists(), "跑着的时候文件得在");
        let out = host
            .request(json!({ "echo": "long" }), None, None, no_interrupt())
            .await
            .expect("回帧");
        let value = match out {
            Outcome::Reply(value) => value,
            other => panic!("要有应答：{other:?}"),
        };
        assert_eq!(value["echo"], "long");
        drop(host); // 最后一个 `Arc` → 临时文件该被删
        assert!(!path.exists(), "宿主掉了就把临时驱动文件删掉");
    }

    /// 乱序应答按 `id` 路由：慢的先发、快的先回，两条各自拿到自己的结果。
    #[tokio::test]
    async fn replies_route_by_id_even_when_they_come_back_out_of_order() {
        let Some(_py) = python3() else { return };
        let host = start(ECHO).await;
        let slow = host.request(
            json!({"delay": 300, "echo": "slow"}),
            None,
            None,
            no_interrupt(),
        );
        let fast = host.request(
            json!({"delay": 10, "echo": "fast"}),
            None,
            None,
            no_interrupt(),
        );
        let (slow, fast) = tokio::join!(slow, fast);
        let echo = |outcome: Result<Outcome, String>| match outcome.expect("该有应答") {
            Outcome::Reply(value) => value["echo"].as_str().unwrap().to_string(),
            other => panic!("要有应答：{other:?}"),
        };
        assert_eq!(echo(slow), "slow");
        assert_eq!(echo(fast), "fast");
    }

    #[tokio::test]
    async fn abandoned_request_releases_its_slot_and_restarts() {
        let Some(_py) = python3() else { return };
        let host = start(ECHO).await;
        let old = host.pid.load(Ordering::SeqCst);
        let task_host = host.clone();
        let task = tokio::spawn(async move {
            task_host
                .request(json!({"delay":10000}), None, None, no_interrupt())
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while host.pending.lock_ok().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        task.abort();
        let _ = task.await;
        assert!(host.pending.lock_ok().is_empty());
        let reply = host
            .request(json!({}), None, None, no_interrupt())
            .await
            .unwrap();
        assert!(matches!(reply, Outcome::Reply(_)));
        assert_ne!(host.pid.load(Ordering::SeqCst), old);
    }

    #[tokio::test]
    async fn dropping_host_closes_stdin_and_releases_child() {
        let Some(_py) = python3() else { return };
        let host = start(ECHO).await;
        let pid = host.pid.clone();
        assert_ne!(pid.load(Ordering::SeqCst), 0);
        drop(host);
        tokio::time::timeout(Duration::from_secs(3), async {
            while pid.load(Ordering::SeqCst) != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("写端应随着宿主关闭");
    }

    /// 进程没了 → 下次请求**懒重启**（新 pid），不用调用方操心。
    #[tokio::test]
    async fn a_dead_host_restarts_lazily() {
        let Some(_py) = python3() else { return };
        let host = start(ECHO).await;
        let first = host.request(json!({}), None, None, no_interrupt()).await;
        let pid = |outcome: &Result<Outcome, String>| match outcome {
            Ok(Outcome::Reply(value)) => value["pid"].as_u64().unwrap(),
            other => panic!("要有应答：{other:?}"),
        };
        let first_pid = pid(&first);

        // 让实际解释器退出。Windows 虚拟环境的启动器与解释器 PID 可能不同。
        assert!(
            host.request(json!({"exit":true}), None, None, no_interrupt())
                .await
                .is_err()
        );
        // 读线程要看到 EOF 才会把"宿主已死"标上；并行跑测试时 200ms 不一定够（以前这里
        // 固定 sleep 200ms → 偶发“宿主没有应答”）。改成：反复试，直到它自己重启（带上限）。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let second: Result<Outcome, String> = loop {
            match host.request(json!({}), None, None, no_interrupt()).await {
                Ok(outcome) => break Ok(outcome),
                Err(e) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "一直没能重新拿到应答：{e}"
                    );
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        };
        assert_ne!(pid(&second), first_pid, "该是重启出来的新进程");
    }

    /// 请求体必须是 JSON 对象（本模块要往里塞 `id`）。
    #[tokio::test]
    async fn non_object_payloads_are_rejected() {
        let Some(_py) = python3() else { return };
        let host = start(ECHO).await;
        let err = host
            .request(json!("裸字符串"), None, None, no_interrupt())
            .await
            .unwrap_err();
        assert!(err.contains("必须是 JSON 对象"), "{err}");
    }
}
