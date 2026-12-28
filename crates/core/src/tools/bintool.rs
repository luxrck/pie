//! **bin 工具（L1）**：一个可执行文件就是一个工具，靠 `--schema` 自报 manifest。
//!
//! 契约（`docs/tool-contract.md`）：
//!
//! | | 怎么走 |
//! | --- | --- |
//! | **manifest** | `<exec> --schema` → stdout 一行 JSON，exit 0 |
//! | **入参** | **只走 stdin**（一行 JSON）：`{"args": {…}, "config": {…}, "state": {…}, "tool": "名字"}` |
//! | **出参** | stdout 一份 **JSON**（`body` / `limits` / `state` / `attachments` / `meta`）+ **exit code**（0 = ok，非 0 = failed） |
//!
//! 为什么入参只走 stdin、不走 argv：argv 是**文本**接口，从 JSON 往 argv 投影要给每种类型发明形状
//! （布尔两种形态、数组重复 flag、`--name=value` 的转义…），而且 tool 侧还得反解一遍。stdin 直接
//! 送 JSON，两端都只面对**一份**形状 —— 那整层转译规则直接消失。
//! （argv 只在**手跑**时才有意义，由工具自己定；pie 不生成它。）
//!
//! 出参与 wasm 工具**同一条路**（`tools::Reply`）：工具只交数据，`header!` 块与 `saved` 指针
//! 都由宿主渲染 —— 所以「一个工具从 bin 换成 wasm」只需要换执行器，契约一个字不用改。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};

use crate::tools::{CallFn, Ctx, Registry, Status, ToolError, ToolOutput};

/// `--schema` 的探测上限：它跑在**启动路径**上，一个卡住的工具不能把 pie 拖死。
const PROBE_LIMIT: Duration = Duration::from_secs(5);

/// 一个 bin 工具：名字 / 描述 / 参数 schema 都来自 `--schema`。
#[derive(Debug, Clone)]
pub struct BinTool {
    pub name: String,
    pub description: String,
    pub system_note: Option<String>,
    pub parameters: Value,
    pub path: PathBuf,
    /// 工具自报的 `timeout_seconds`（`0` = 不限时）；真正生效的由
    /// `crate::tools::effective_timeout` 算（参数 `timeout_seconds` 会盖掉它）。
    pub timeout_seconds: Option<u64>,
}

/// 一条**工具描述**：`--schema` 与 wasm 的 `manifest` 共用这一份形状（见 [`Schema`]）。
///
/// 加载单元不同（一个可执行文件 = 一个入口点；一个组件可以贡献多个工具），所以**信封**不同：
/// `--schema` 直接返回一条，wasm 的 `manifest` 返回 `{"tools": [ … ]}`。单条的形状必须是同一份 ——
/// 否则“一个工具从 bin 换成 wasm”就要改两边的规则。
pub(crate) struct ToolSpec {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) system_note: Option<String>,
    pub(crate) parameters: Value,
    /// 原样保留（`None` = 没写、`0` = 不限时）—— 归一交给
    /// [`crate::tools::effective_timeout`]，别在加载时就钉成 `Duration`。
    pub(crate) timeout_seconds: Option<u64>,
}

/// 单个工具的 manifest 形状（键几乎都可选，只有 `parameters` 是硬的）。
#[derive(Debug, serde::Deserialize)]
pub(crate) struct Schema {
    /// 契约版本。将来加能力时靠它判断；现在只认 1（缺省当 1）。
    #[serde(default = "one")]
    contract: u32,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: String,
    system_note: Option<String>,
    /// 给模型的参数 schema（缺失 = 这个工具不接受参数，但**必须显式写 `{}`**，见 [`Schema::finish`]：
    /// 缺 `parameters` 一律当声明坏了）。
    #[serde(default)]
    parameters: Option<Value>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

pub(crate) fn one() -> u32 {
    1
}

impl Schema {
    /// 校验并定型成一条工具描述。
    ///
    /// `fallback_name` = 没写 `name` 时用什么（两边都是文件名主干）；`noun` 只进「没写描述」那句兜底
    /// （`bin 工具` / `wasm 工具`）。
    pub(crate) fn finish(self, fallback_name: &str, noun: &str) -> Result<ToolSpec, String> {
        if self.contract != 1 {
            return Err(format!("contract 是 {}，这个 pie 只认 1", self.contract));
        }
        let parameters = self
            .parameters
            .ok_or_else(|| "缺 `parameters`（不接受参数也要写 `{}`）".to_string())?;
        let name = self.name.unwrap_or_else(|| fallback_name.to_string());
        if !crate::tools::valid_tool_name(&name) {
            return Err(format!(
                "工具名 {name:?} 不合法（只允许 [A-Za-z0-9_-]{{1,64}}，OpenAI 对 `function.name` 的硬要求）"
            ));
        }
        let description = if self.description.is_empty() {
            format!("`{name}`（{noun}，没写描述）")
        } else {
            self.description
        };
        Ok(ToolSpec {
            name,
            description,
            parameters,
            timeout_seconds: self.timeout_seconds,
            system_note: self.system_note,
        })
    }
}

impl BinTool {
    /// 读 `<path> --schema`，编成一条工具定义。
    ///
    /// 失败就是**跳过这个工具**（不降级到 `--help` 推导 —— L3 是另一条路，见
    /// `docs/tool-contract.md §2`）。
    pub fn load(path: &Path) -> Result<Self, String> {
        let out = probe(path, PROBE_LIMIT)?;
        if !out.status.success() {
            return Err(format!(
                "`--schema` 退出码 {}（这不是一个 L1 工具）{}",
                out.status.code().unwrap_or(-1),
                hint(&out.stderr)
            ));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let schema: Schema = serde_json::from_str(text.trim()).map_err(|e| {
            format!(
                "`--schema` 的输出不是合法 JSON: {e}（原文：{}）",
                head(text.trim(), 200)
            )
        })?;
        let spec = schema
            .finish(stem(path), "bin 工具")
            .map_err(|e| format!("`--schema` 不合规：{e}"))?;
        Ok(Self {
            name: spec.name,
            description: spec.description,
            system_note: spec.system_note,
            parameters: spec.parameters,
            path: path.to_path_buf(),
            timeout_seconds: spec.timeout_seconds,
        })
    }

    /// 装进注册表（重名 → 报错，由调用方跳过这一个）。
    pub fn install(&self, registry: Registry) -> Result<Registry, String> {
        if registry.names().contains(&self.name.as_str()) {
            return Err(format!("工具已存在: {}（bin 工具被跳过）", self.name));
        }
        // `[tools.<name>]` **原样**进 payload 的 `config`：私有参数不再需要 `_` 前缀
        // （stdin 的 JSON 自带命名空间，不会跟模型给的参数撞）。
        let config = registry.tool_config(&self.name);
        // 给模型看的 schema 多一个宿主的 `timeout_seconds`（`args` 里会再摘掉，工具看不到它）。
        let registry = registry.with_dynamic(
            &self.name,
            &self.description,
            crate::tools::with_timeout_param(&self.parameters),
            self.call_fn(config),
        );
        Ok(registry.with_static_note(&self.name, self.system_note.clone()))
    }

    fn call_fn(&self, config: toml::Table) -> CallFn {
        let path = self.path.clone();
        let name = self.name.clone();
        let manifest = self.timeout_seconds;
        std::sync::Arc::new(move |args: Value, ctx: Ctx| {
            let path = path.clone();
            let name = name.clone();
            let config = config.clone();
            Box::pin(async move {
                // 名字用**注册名**（`ctx.call.name` 在生产里就是这个，但 `Ctx::default()` 里是空的；
                // 它同时也是 `state` 槽与 `PIE_STATE_DIR` 的键，所以以注册名为准）。
                invoke(&path, &ctx, &name, args, &config, manifest)
                    .await
                    .map_err(ToolError)
            })
        })
    }
}

/// 跑一次工具。
async fn invoke(
    path: &Path,
    ctx: &Ctx,
    name: &str,
    args: Value,
    config: &toml::Table,
    manifest_timeout: Option<u64>,
) -> Result<ToolOutput, String> {
    let config = toml_to_json(config);
    // `state` 与 wasm 工具同源：会话槽里「本工具上一次交回的那份」。
    let state = ctx
        .state
        .tool_states()
        .get(name)
        .unwrap_or_else(|| json!({}));
    // `args` 里 `_` 开头的键是**旧机制的私有参数**（内置工具还在用）：L1 工具从 `config` 读，
    // 所以这里摘掉，别让两个来源同时出现在一个 payload 里。
    let mut args = args;
    // `timeout_seconds` 是**宿主的**参数（模型能看到、也能显式给）：算完超时就摘掉，别让工具收到
    // 一个它没法处理的键。工具自报的 `timeout_seconds` 是另一层（manifest，作者的默认值）。
    let limit = crate::tools::effective_timeout(
        crate::tools::take_timeout_param(&mut args),
        manifest_timeout,
    );
    if let Some(map) = args.as_object_mut() {
        map.retain(|key, _| !key.starts_with('_'));
    }
    let payload = json!({
        "args": args,
        "config": config,
        "state": state,
        "tool": name,
    })
    .to_string();

    let mut cmd = tokio::process::Command::new(path);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PIE_TOOL_NAME", name);
    if let Some(dir) = ctx.session_dir() {
        cmd.env("PIE_SESSION_DIR", dir);
    }
    let state_dir = ctx.config.storage.root.join("state").join(name);
    let _ = std::fs::create_dir_all(&state_dir);
    cmd.env("PIE_STATE_DIR", &state_dir);
    detached(cmd.as_std_mut());

    let mut child = spawn_async(&mut cmd)
        .await
        .map_err(|e| format!("启动 {} 失败: {e}", path.display()))?;
    // 先把 payload 写完再等：小载荷直接写；大载荷交给一个任务（不占这次调用的线程）。
    if let Some(mut stdin) = child.stdin.take() {
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(payload.as_bytes()).await;
            drop(stdin); // 关掉 = 工具知道输入结束
        });
    }

    // 超时 / 取消 / 杀进程组 / 三态保留已读输出：全在 `tools::collect` 一处。
    // 动态工具的正文由它自己的协议给（不是裸流），这里不推实时输出
    let ended = crate::tools::collect(child, limit, ctx.cancel.clone(), None)
        .await
        .map_err(|e| format!("等 {} 失败: {e}", path.display()))?;

    let (stdout, stderr, status) = match &ended {
        crate::tools::Ended::Done {
            stdout,
            stderr,
            code,
        } => {
            let status = if *code == 0 {
                Status::Success
            } else {
                Status::Failed
            };
            (stdout.clone(), stderr.clone(), status)
        }
        crate::tools::Ended::TimedOut { output, secs } => {
            let text = format!(
                "工具 {name} 超过 {secs}s 没返回（已被杀掉）。已读输出：\n{}",
                crate::tools::tail_lines(output, 20)
            );
            return Ok(ToolOutput::text(text).with_status(Status::Timeout { secs: *secs }));
        }
        crate::tools::Ended::Cancelled { .. } => {
            return Ok(ToolOutput::text(crate::cancel::CANCEL_TEXT).cancelled());
        }
    };

    Ok(into_output(ctx, &stdout, &stderr, status))
}

/// stdout 的 **JSON 出参** → [`ToolOutput`]（`docs/tool-contract.md §8`）。
///
/// 为什么不再用 `header!` 帧：工具得复刻宿主的帧渲染（`computer_use.py` 就手写了 30 行）、
/// 正文可能被误当头区、而且同一份元数据被渲染两遍。现在工具只交数据，渲染只有宿主一份。
///
/// 不是合法 JSON = **Failed**（工具知道自己在输出 JSON，静默宽容只会让契约漂），
/// 正文给原文前 2000 字（不然工具作者看不出哪里写坏了）。
fn into_output(ctx: &Ctx, stdout: &str, stderr: &str, status: Status) -> ToolOutput {
    match serde_json::from_str::<crate::tools::Reply>(stdout.trim()) {
        Ok(reply) => reply.into_output(ctx, status, stderr),
        Err(e) => {
            let mut raw = stdout.to_string();
            raw.push_str(stderr);
            ToolOutput::text(format!(
                "[出参不是合法 JSON：{e}] L1 工具必须往 stdout 打一份 JSON —— \
                 `{{\"body\": \"正文\", \"state\": {{…}}, \"attachments\": […], \"meta\": {{…}}}}`\
                 （见 `docs/tool-contract.md §8`）。原文：\n{}",
                head(&raw, 2000)
            ))
            .with_status(Status::Failed)
        }
    }
}

/// 起进程，**遇到 `ETXTBSY` 短重试**。
///
/// 为什么会有 `Text file busy`：工具是“刚写出来的脚本 + 立刻 exec”，而同一进程里别的线程
/// 可能正在 `fork`（子进程在 exec 之前短暂持有继承来的 fd）。内核在执行 `execve` 时会检查
/// “这个文件还被谁以写方式打开”，撞上就返回 `ETXTBSY`。重试几次就过去（实测 10 次并行跑
/// 全量用例时必现）。
///
/// 这也不只是测试问题：部署时**替换正在运行的工具**（写新文件再 rename/覆盖）同样会撞上。
fn text_busy(e: &std::io::Error) -> bool {
    // Linux 的 `ETXTBSY` 是 26；有些工具链把它的 `ErrorKind` 归到 `Uncategorized`，
    // 所以两条都认（字符串比对只在极端情况兜底）。
    e.raw_os_error() == Some(26) || e.to_string().contains("Text file busy")
}

/// 同步重试：`std::process::Command::spawn`（`--schema` 探针那条路）。
#[cfg(not(windows))]
fn spawn_sync(cmd: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    let mut tries = 0;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(e) if text_busy(&e) && tries < 20 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
}

/// 异步重试：`tokio::process::Command::spawn`（真正调用工具那条路）。
async fn spawn_async(
    cmd: &mut tokio::process::Command,
) -> std::io::Result<crate::tools::ShellChild> {
    let mut tries = 0;
    loop {
        match crate::tools::core::bash::spawn_piped(cmd) {
            Ok(child) => return Ok(child),
            Err(e) if text_busy(&e) && tries < 20 => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// 跑 `<exec> --schema` 并收输出；超时就杀掉整个进程组。
///
/// 用**同步**进程 + 轮询等：它跑在启动路径上（没有 tokio 可用），而且 `--schema` 本来就该立刻返回。
fn probe(path: &Path, limit: Duration) -> Result<std::process::Output, String> {
    let arg = "--schema";
    let mut cmd = std::process::Command::new(path);
    cmd.arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // 别的工具靠 `NO_COLOR` 关掉颜色；`--schema` 是 JSON，颜色会毁掉解析。
        .env("NO_COLOR", "1");
    detached(&mut cmd);

    #[cfg(windows)]
    let (mut child, job) = crate::cancel::windows::spawn_sync(&mut cmd)
        .map_err(|e| format!("启动 {} {arg} 失败: {e}", path.display()))?;
    #[cfg(not(windows))]
    let mut child =
        spawn_sync(&mut cmd).map_err(|e| format!("启动 {} {arg} 失败: {e}", path.display()))?;
    // 先起线程把管道读空：管道写满会把子进程卡住，父进程又在等它退出 → 互等。
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let started = std::time::Instant::now();
    let status = loop {
        // 后台子孙也可能持有管道。先等两条管道读完再回收组长，避免 join 卡死，
        // 也保证超时时组长的 PID 还没有被复用。
        if out_reader.is_finished() && err_reader.is_finished() {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(e) => return Err(format!("等 {} {arg} 失败: {e}", path.display())),
            }
        }
        if started.elapsed() >= limit {
            #[cfg(windows)]
            let _ = job.terminate();
            #[cfg(not(windows))]
            crate::cancel::kill_group(child.id(), crate::cancel::SIGKILL);
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "{} {arg} 超过 {}s 没返回（已杀）",
                path.display(),
                limit.as_secs_f64()
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// `setsid()`：子进程成为新会话 / 进程组的首领（`pgid = pid`）→ 取消时 `kill_group` 杀得掉整棵树。
///
/// 与 bash 的 [`crate::tools::grouped`] 只差一点：**不** `dup2(1, 2)` —— bin 工具的 stderr 得
/// 单独走（头区必须留在 stdout 的最开头，混进 stderr 的告警会把帧顶掉）。
#[cfg(unix)]
fn detached(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn detached(_cmd: &mut std::process::Command) {}

fn stem(path: &Path) -> &str {
    path.file_stem().and_then(|s| s.to_str()).unwrap_or("tool")
}

fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn hint(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    if text.is_empty() {
        String::new()
    } else {
        format!("：{}", head(text, 200))
    }
}

/// TOML 表 → JSON（`toml::Value` 没有现成的 `Into<serde_json::Value>`，走一次序列化最稳）。
fn toml_to_json(table: &toml::Table) -> Value {
    serde_json::to_value(table).unwrap_or_else(|_| json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pie-bintool-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 写一个脚本工具（`#!` 头 + 内容），带执行位。
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[cfg(unix)]
    #[test]
    fn probe_timeout_includes_inherited_pipes() {
        let dir = tmpdir("probe-pipes");
        let path = script(&dir, "linger", "#!/bin/sh\nsleep 4 &\nexit 0\n");
        let start = std::time::Instant::now();
        let err = probe(&path, Duration::from_millis(200)).unwrap_err();
        assert!(err.contains("超过"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// **`ETXTBSY` 要重试**：工具是“刚写出来的脚本 + 立刻 exec”，而同进程别的线程可能正在
    /// `fork`（子进程在 exec 前短暂持有继承来的写 fd），内核会回 `Text file busy`。
    ///
    /// 这里把它变成**确定性**的：自己拿着写句柄 50ms 再放，`load()` 必须靠重试活下来。
    #[test]
    fn load_retries_while_the_script_is_still_open_for_writing() {
        let dir = tmpdir("busy");
        let path = script(
            &dir,
            "busy",
            "#!/bin/sh\necho '{\"contract\":1,\"name\":\"busy\",\"parameters\":{\"type\":\"object\",\"properties\":{}}}'\n",
        );
        let holder = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(holder);
        });

        let tool = BinTool::load(&path).expect("ETXTBSY 该被重试掉，而不是直接失败");
        assert_eq!(tool.name, "busy");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 最小 L1 工具：`--schema` 报 manifest，调用时把 **stdin 载荷**（本身是 JSON）
    /// 塞进 `state` 交回来 —— 系 shell 里不需要转义就能验“载荷原样到了”。
    ///
    /// 这条用例钉的是**整条契约**：manifest 解析 → 注册 → 调用 → 出参 JSON → 正文 / 状态。
    #[tokio::test]
    async fn a_script_tool_round_trips_the_stdin_payload() {
        let dir = tmpdir("echo");
        let path = script(
            &dir,
            "echoargs",
            r#"#!/bin/sh
if [ "$1" = "--schema" ]; then
  cat <<'JSON'
{"contract":1,"name":"echoargs","system_note":"Echo & inspect","description":"把 payload 回显出来","parameters":{"type":"object","properties":{}}}
JSON
  exit 0
fi
printf '{"body":"echoed ok","state":%s}' "$(cat)"
"#,
        );

        let tool = BinTool::load(&path).expect("--schema 该能被解析");
        assert_eq!(tool.name, "echoargs");
        assert!(tool.description.contains("回显"));

        let registry = tool
            .install(Registry::empty(Default::default()))
            .expect("装得进注册表");
        assert!(
            registry
                .capabilities(&dir, &Default::default())
                .contains("Echo &amp; inspect")
        );
        let out = registry
            .dispatch("echoargs", &json!({"x": 1}), Ctx::default())
            .await
            .expect("调用该成功");

        assert_eq!(out.status, Status::Success);
        assert!(out.to_text().contains("echoed ok"), "{out}");
        let state = out
            .headers
            .iter()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v)
            .expect("`state` 该进头区（宿主消费键）");
        assert_eq!(state["args"]["x"], 1, "args 该原样送到：{state}");
        assert_eq!(state["tool"], "echoargs", "工具名该带上：{state}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// exit code 非 0 → `Failed`；`state` / `attachments` 留在头区（宿主消费键）；
    /// `meta` 里的**宿主保留键**（`status`）被丢掉，其它（`actions`）照常进头区。
    #[tokio::test]
    async fn exit_code_and_headers_are_honoured() {
        let dir = tmpdir("exit");
        let path = script(
            &dir,
            "half",
            r#"#!/bin/sh
if [ "$1" = "--schema" ]; then
  echo '{"contract":1,"name":"half","parameters":{"type":"object","properties":{}}}'
  exit 0
fi
cat >/dev/null
printf '{"body":"没成功","meta":{"actions":2,"status":"工具不许写它"},"state":{"n":2},"attachments":["/tmp/x.png"]}'
exit 3
"#,
        );
        let tool = BinTool::load(&path).unwrap();
        let registry = tool.install(Registry::empty(Default::default())).unwrap();
        let out = registry
            .dispatch("half", &json!({}), Ctx::default())
            .await
            .unwrap();

        assert_eq!(out.status, Status::Failed, "exit 3 该是 Failed");
        assert!(
            !out.headers.iter().any(|(k, _)| k == "status"),
            "`status` 是宿主的：`meta` 里写了也要丢掉：{:?}",
            out.headers
        );
        assert!(
            out.headers
                .iter()
                .any(|(k, v)| k == "actions" && v == &json!(2)),
            "工具自定义的 `meta` 键该进头区（模型看得到）：{:?}",
            out.headers
        );
        assert!(
            out.headers.iter().any(|(k, _)| k == "state"),
            "`state` 是宿主消费键，得留在头区：{:?}",
            out.headers
        );
        assert!(
            out.headers.iter().any(|(k, _)| k == "attachments"),
            "`attachments` 同上：{:?}",
            out.headers
        );
        assert!(out.to_text().contains("没成功"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `[tools.<name>]` 原样进 `config`（**不需要 `_` 前缀**），而 `args` 里 `_` 开头的被摘掉。
    #[tokio::test]
    async fn config_table_reaches_the_payload() {
        let dir = tmpdir("config");
        let path = script(
            &dir,
            "cfg",
            r#"#!/bin/sh
if [ "$1" = "--schema" ]; then
  echo '{"contract":1,"name":"cfg","parameters":{"type":"object","properties":{}}}'
  exit 0
fi
printf '{"body":"ok","state":%s}' "$(cat)"
"#,
        );
        let tool = BinTool::load(&path).unwrap();
        let mut defaults = std::collections::HashMap::new();
        let mut table = toml::Table::new();
        table.insert(
            "hdc".to_string(),
            toml::Value::String("/usr/bin/hdc".into()),
        );
        defaults.insert("cfg".to_string(), table);
        let registry = tool.install(Registry::empty(defaults)).unwrap();

        let out = registry
            .dispatch(
                "cfg",
                &json!({"q": "x", "_private": "nope"}),
                Ctx::default(),
            )
            .await
            .unwrap();
        let state = out
            .headers
            .iter()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v)
            .expect("`state` 该进头区");
        assert_eq!(
            state["config"]["hdc"], "/usr/bin/hdc",
            "配置该原样进 `config`：{state}"
        );
        assert!(
            state["args"].get("_private").is_none(),
            "`args` 里 `_` 开头的该被摘掉（配置走 `config`）：{state}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **正文以 `header!` 开头也不被吃掉** —— 换 JSON 出参的直接收益（以前那段会被当协议剥掉）。
    #[tokio::test]
    async fn a_body_that_looks_like_a_header_survives() {
        let dir = tmpdir("lookalike");
        let path = script(
            &dir,
            "fake",
            r#"#!/bin/sh
if [ "$1" = "--schema" ]; then
  echo '{"contract":1,"name":"fake","parameters":{"type":"object","properties":{}}}'
  exit 0
fi
cat >/dev/null
# 引号括起来的 heredoc：shell 不做任何处理，JSON 的转义原样发出去
cat <<'EOF'
{"body":"header! { \"lines\": \"1-1\" }\\n\\n真正的正文"}
EOF
"#,
        );
        let registry = BinTool::load(&path)
            .unwrap()
            .install(Registry::empty(Default::default()))
            .unwrap();
        let out = registry
            .dispatch("fake", &json!({}), Ctx::default())
            .await
            .unwrap();
        assert!(
            out.body.content.contains("header! { \"lines\": \"1-1\" }"),
            "正文里的 `header!` 该原样保留：{:?}",
            out.body.content
        );
        assert!(
            out.to_text().starts_with("header! { \"lines\": \"1-1\" }"),
            "它现在是**正文**，也就是模型看到的那段：{}",
            out.to_text()
        );
        assert!(
            out.headers.is_empty(),
            "头区不该凭空多出键：{:?}",
            out.headers
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `limits: {"lines": 0}` = **全落盘、正文空**（等价内置 bash 的 `_max_lines = 0`）。
    #[tokio::test]
    async fn limits_zero_spills_the_whole_body() {
        let dir = tmpdir("spillall");
        let path = script(
            &dir,
            "spiller",
            r#"#!/bin/sh
if [ "$1" = "--schema" ]; then
  echo '{"contract":1,"name":"spiller","parameters":{"type":"object","properties":{}}}'
  exit 0
fi
cat >/dev/null
printf '{"body":"第一行\\n第二行\\n","limits":{"lines":0}}'
"#,
        );
        let ctx = Ctx::default().in_session(&dir).named("spiller");
        let registry = BinTool::load(&path)
            .unwrap()
            .install(Registry::empty(Default::default()))
            .unwrap();
        let out = registry.dispatch("spiller", &json!({}), ctx).await.unwrap();

        assert_eq!(out.body.content, "", "0 行预算 = 正文空");
        let spill = out.body.spill.as_ref().expect("该落盘");
        let full = std::fs::read_to_string(spill).expect("落盘件该在");
        assert!(full.contains("第二行"), "全文在落盘件里：{full:?}");
        // 给模型的只有指针
        let text = out.to_text();
        assert!(text.contains("\"saved\""), "该有 `saved` 指针：{text}");
        assert!(!text.contains("第二行"), "正文空 → 模型看不到内容：{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **超时是公开参数 `timeout_seconds`**：模型能给（`args` 里）、配置也能给默认值
    /// （`[tools.<name>] timeout_seconds`，走注入）；工具自报的 manifest 值排在它俩后面。
    /// 而且它**不进工具**：`args` 里被宿主摘掉。
    #[tokio::test]
    async fn timeout_seconds_is_a_host_param_that_never_reaches_the_tool() {
        let dir = tmpdir("ctimeout");
        let path = script(
            &dir,
            "sleeper",
            r#"#!/bin/sh
if [ "$1" = "--schema" ]; then
  echo '{"contract":1,"name":"sleeper","parameters":{"type":"object","properties":{}},"timeout_seconds":600}'
  exit 0
fi
in=$(cat)
# `"fast":true` 的调用不睡（只有验超时的那次需要真的慢）
case "$in" in
  *'"fast":true'*) ;;
  *) sleep 2 ;;
esac
printf '{"body":"醒了","state":%s}' "$in"
"#,
        );
        let tool = BinTool::load(&path).expect("--schema 该能被解析");
        assert_eq!(tool.timeout_seconds, Some(600), "manifest 的超时要留着");

        // ① 模型给的 `timeout_seconds` 不进工具（state 里回显的 args 该没有它）
        let registry = tool.install(Registry::empty(Default::default())).unwrap();
        let spec = registry.tool_specs().remove(0);
        assert!(
            spec["function"]["parameters"]["properties"]
                .get("timeout_seconds")
                .is_some(),
            "宿主该把 `timeout_seconds` 加进模型可见的 schema：{spec}"
        );
        let out = registry
            .dispatch(
                "sleeper",
                &json!({"q": 1, "fast": true, "timeout_seconds": 30}),
                Ctx::default(),
            )
            .await
            .unwrap();
        let state = out
            .headers
            .iter()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.clone())
            .expect("`state` 该进头区");
        assert_eq!(state["args"]["q"], 1, "{state}");
        assert!(
            state["args"].get("timeout_seconds").is_none(),
            "`timeout_seconds` 是宿主的参数，不该出现在工具收到的 args 里：{state}"
        );

        // ② 配置给的默认值：1s 盖掉 manifest 的 600s（真睡 2s → 被杀）
        let mut defaults = std::collections::HashMap::new();
        let mut table = toml::Table::new();
        table.insert("timeout_seconds".to_string(), toml::Value::Integer(1));
        defaults.insert("sleeper".to_string(), table);
        let registry = tool.install(Registry::empty(defaults)).unwrap();
        let out = registry
            .dispatch("sleeper", &json!({}), Ctx::default())
            .await
            .unwrap();
        assert!(
            matches!(out.status, Status::Timeout { secs: 1 }),
            "配置的 1s 该盖掉 manifest 的 600s：{:?} {out}",
            out.status
        );

        // ③ 旧键 `_timeout` 不再生效（只告警）→ 不注入，工具照常跑完
        let mut defaults = std::collections::HashMap::new();
        let mut table = toml::Table::new();
        table.insert("_timeout".to_string(), toml::Value::Integer(1));
        defaults.insert("sleeper".to_string(), table);
        let registry = tool.install(Registry::empty(defaults)).unwrap();
        let out = registry
            .dispatch("sleeper", &json!({"fast": true}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(
            out.status,
            Status::Success,
            "旧键不生效（要告警，不静默生效）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 工具自己给了 `spill` → 认它的，**不再截断、不再落第二份**（指针只有一个来源）。
    #[tokio::test]
    async fn a_tool_supplied_spill_wins() {
        let dir = tmpdir("ownspill");
        let mine = dir.join("mine.txt");
        let path = script(
            &dir,
            "own",
            &format!(
                r#"#!/bin/sh
if [ "$1" = "--schema" ]; then
  echo '{{"contract":1,"name":"own","parameters":{{"type":"object","properties":{{}}}}}}'
  exit 0
fi
cat >/dev/null
printf '{{"body":{{"content":"预览","spill":"{}"}},"limits":{{"lines":0}}}}'
"#,
                mine.display()
            ),
        );
        let registry = BinTool::load(&path)
            .unwrap()
            .install(Registry::empty(Default::default()))
            .unwrap();
        let out = registry
            .dispatch("own", &json!({}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(
            out.body.content, "预览",
            "正文用工具给的那份（`limits` 不生效）"
        );
        assert_eq!(out.body.spill.as_deref(), Some(mine.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 出参不是合法 JSON → **Failed** + 原文回显（工具必须知道自己该输出 JSON）。
    #[tokio::test]
    async fn non_json_stdout_is_a_failure() {
        let dir = tmpdir("garbage");
        let path = script(
            &dir,
            "raw",
            r#"#!/bin/sh
if [ "$1" = "--schema" ]; then
  echo '{"contract":1,"name":"raw","parameters":{"type":"object","properties":{}}}'
  exit 0
fi
cat >/dev/null
echo '我很喜欢纯文本'
"#,
        );
        let registry = BinTool::load(&path)
            .unwrap()
            .install(Registry::empty(Default::default()))
            .unwrap();
        let out = registry
            .dispatch("raw", &json!({}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(out.status, Status::Failed);
        let text = out.to_text();
        assert!(text.contains("不是合法 JSON"), "{text}");
        assert!(
            text.contains("我很喜欢纯文本"),
            "原文该回显（否则作者看不出哪坏了）：{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **`examples/computer_use.py` 与契约对拍**：这就是那份「真实工具」的回归测试。
    ///
    /// 钉四件事：① `--schema` 能被 `BinTool::load` 收下（20 个 `oneOf` 变体）；② stdin 载荷能驱动它；
    /// ③ 正文逐动作成行；④ exit code、`attachments`、失败理由都对。
    ///
    /// 需要 `python3` 和 `/bin/sh`；没有就跳过（与 wasm 那几条同一条风格）。
    #[cfg(unix)]
    #[tokio::test]
    async fn the_computer_use_example_speaks_the_contract() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("跳过：没有 python3");
            return;
        }
        let dir = tmpdir("example");
        // 假 `hdc`：不碰真设备，只回固定形状
        let hdc = script(
            &dir,
            "hdc",
            r#"#!/bin/sh
if [ "$1" = "-t" ]; then shift 2; fi
[ "$1" = "shell" ] || { echo "[Fail] unexpected" >&2; exit 1; }
shift
case "$*" in
  *"input query"*) echo '{"x":1200,"y":900}' ;;
  *"dump"*) printf '{\n  "source": "onscreen",\n  "node_count": 0\n}\n' ;;
  *"base64 -w0"*)
    # 截图取回（真工具：设备侧落文件后 `base64 -w0`）：回一张够大的假 PNG
    # （魔数 + 2000 个 x + IEND —— 工具的完整性判据就认这个）
    { printf '\211PNG\r\n\032\n'; i=0; while [ $i -lt 2000 ]; do printf 'x'; i=$((i+1)); done; printf 'IEND'; } | base64 -w0 ;;
  *"shot"*)
    # 截图落设备文件那一步：只打一行“已写入”，字节走上一支的 base64
    echo 'onscreen: 已写入 /data/local/tmp/pie-cu-shot-x.jpeg (2008 bytes)' >&2 ;;
  *) echo "ok: $*" ;;
esac
"#,
        );

        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/computer_use.py");
        let tool = BinTool::load(&example).expect("examples/computer_use.py 该是个合法 L1 工具");
        assert_eq!(tool.name, "computer_use");
        assert!(
            tool.description.contains("Computer-Use"),
            "描述该来自 --schema"
        );
        assert_eq!(
            tool.parameters["properties"]["actions"]["items"]["oneOf"]
                .as_array()
                .map(Vec::len),
            Some(20),
            "20 个动作变体该原样透传（这是 L1 的全部意义：help 推不出这个）"
        );

        // `[tools.computer_use]` 表原样进载荷的 `config`
        let mut defaults = std::collections::HashMap::new();
        let mut table = toml::Table::new();
        table.insert(
            "hdc".to_string(),
            toml::Value::String(hdc.display().to_string()),
        );
        defaults.insert("computer_use".to_string(), table);
        let registry = tool.install(Registry::empty(defaults)).unwrap();

        // ① 正常一批：正文逐动作成行，头区 `actions` = 2
        let out = registry
            .dispatch(
                "computer_use",
                &json!({"actions": [
                    {"action_type": "POSITION"},
                    {"action_type": "WAIT", "seconds": 0.01}
                ]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(out.status, Status::Success, "{out}");
        let text = out.to_text();
        assert!(text.contains("[position]"), "正文该有逐动作结果：{text}");
        assert!(text.contains("[wait]"), "两个动作各一行：{text}");
        // 工具自己不塞头区（没有任何 `meta`）→ 没有 `header!` 帧，正文就是正文
        assert!(!text.starts_with("header! {"), "别自造头区：{text}");

        // ② 失败：SCROLL 的 dx 明确报错 → exit 1 → Failed，理由在正文里
        let failed = registry
            .dispatch(
                "computer_use",
                &json!({"actions": [{"action_type": "SCROLL", "dx": 3}]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(failed.status, Status::Failed, "{failed}");
        assert!(
            failed.to_text().contains("只支持纵向"),
            "失败理由该回到模型：{}",
            failed.to_text()
        );

        // ③ 截图：路径进 `attachments`（宿主消费键，模型看不到）
        let shot = registry
            .dispatch(
                "computer_use",
                &json!({"actions": [{"action_type": "SCREENSHOT"}]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        let attachments = shot
            .headers
            .iter()
            .find(|(k, _)| k == "attachments")
            .map(|(_, v)| v)
            .expect("截图该进头区的 `attachments`");
        let path = attachments
            .as_str()
            .or_else(|| attachments.as_array()?.first()?.as_str())
            .expect("attachments 该是路径");
        assert!(path.starts_with('/'), "该是绝对路径：{path}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 没有 `--schema`（或它输出垃圾）→ 报错，**不降级**。
    #[test]
    fn a_non_l1_executable_is_rejected() {
        let dir = tmpdir("nope");
        let path = script(&dir, "plain", "#!/bin/sh\nexit 2\n");
        let err = BinTool::load(&path).unwrap_err();
        assert!(err.contains("--schema"), "错误里要说清是 `--schema`：{err}");

        let path = script(&dir, "junk", "#!/bin/sh\necho 'not json'\n");
        let err = BinTool::load(&path).unwrap_err();
        assert!(err.contains("不是合法 JSON"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
