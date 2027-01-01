# 构建、环境与踩坑（本机特有）

> 从 `MEMORY.md` 搬出来的长文细节（2026-11-29 整理）；`MEMORY.md` 只留结论与指针。

## Pie App 前端依赖

仓库内的 `web/framework7.js`、`web/framework7.css` 和 `web/framework7.LICENSE` 由 [构建脚本](../tools/web/build.mjs) 生成，Tauri 和浏览器服务直接使用这些文件。只有更新组件或依赖时才需要重新生成，并和锁文件一起提交。

```sh
cd tools/web
npm ci --ignore-scripts
npm run build
```

## 构建与环境

- cargo 不在默认 PATH → 用 `~/.cargo/bin`。源码在 9p 盘时要 `CARGO_TARGET_DIR=$HOME/.cache/pie-target`（macOS 本地盘可省）。
- **fmt / 工具链（2026-11-29 整理过）**：本机 rustup 1.29.3、默认 nightly `1.102.0-nightly`(2026-11-25)、另装了 stable `1.100.1`（两者对同一代码的 rustfmt 输出逐字节相同）。仓库在 `6ce1bb1` 做过一次全仓 `cargo fmt --all`（根 + bindings，纯格式）——那是 edition 2021→2024 之后一直没重跑 fmt 的存量，不是版本漂移。⚠ **跑 fmt 前先 `cargo fmt --all --check` 看规模**（换工具链后会漂），别让它混进逻辑提交；仓库**没有** `rust-toolchain.toml`（未钉版本；要钉就写 `channel = "1.100.1"` + `components = ["rustfmt", "clippy"]` + `targets = ["aarch64-unknown-linux-ohos"]`）。现在仓库是 fmt 干净的，但**没有** CI / 钩子闸门。
- ⚠ **本机 `pie` 命令是 `cargo install --path .` 装进 `~/.cargo/bin/pie` 的一份拷贝**——改完代码不刷新，跑的还是旧版
  （2026-10-22 踩过：跑的是 10-17 的 1.3.0，`PIE_HOME` 当然被无视，白查一轮）。刷新：
  `cargo build --release && cargo install --path . --force --target-dir target`（`--target-dir` 复用已编好的产物）。
  先确认到底在跑哪个：`lsof -p <pid> | grep txt`。
- 公司代理 MITM crates.io → `~/.cargo/config.toml` 配了 `http.cainfo=~/.cargo/certs/bundle.pem` 与 `http.proxy`；`api.deepseek.com` **没被** MITM（系统根证书够用）→ reqwest 走 rustls。⚠ **reqwest 0.13 的 `rustls` feature 默认带 aws-lc-rs**（一大坨 C，跨平台要 cmake/NASM）→ pie 用 `rustls-no-provider` + 显式依赖 `rustls`（`ring`）并在 `LlmClient::new` 里 `install_default()`，provider 才是 ring；**不需要** libssl/pkg-config/cmake/perl，依赖只要 `cc`。信任根是 0.13 默认的 `rustls-platform-verifier`（macOS = Keychain，认系统装的企业 CA；`SSL_CERT_FILE` 那条老路不再生效）。
- **OHOS 交叉编译**（`cargo --config .cargo/config.ohos.toml build --target aarch64-unknown-linux-ohos`，
  SDK 在 `~/Projects/ohos/macos/sdk/default/openharmony/native`）：
  ⚠ **这套配置故意不在 `.cargo/config.toml` 里**（2026-12-12 挪出）：`[unstable] build-std`
  **没有 per-target 形式、全局生效**，而且带了 `panic_abort`。留在默认配置里 = **任何**交叉编译
  都从源码重编 std —— 实测 `--target aarch64-apple-darwin`（tier-1，官方有预编译 std）也会去编
  `compiler_builtins` / `core` / `std`，多几分钟 + 几 GB target 目录；而 `panic_abort` 会让那条构建上
  的 `catch_unwind` 失效（`Registry::dispatch` 靠它兜住工具 panic）。要编 OHOS 就显式 `--config`。
  ⚠ **cargo 不展开配置里的 `~`**（`linker = "~/…"` 会被当相对 cwd 的 `./~/…` → `linker not found`）→ 路径全写绝对。
  ⚠ `[target.*].linker` 只喂 rustc 链接；`cc` crate 编 C（**ring**）只认 `CC_<triple>` / `TARGET_CC` / `CC` / `CROSS_COMPILE` → 必须在 `[env]` 里钉 `CC_aarch64_unknown_linux_ohos` / `AR_…`，否则退回宿主 Apple clang → `'assert.h' file not found`（2026-10-19 实测）。
  SDK 那几个 `*-linux-ohos-clang` 是包了 `-target … --sysroot=… -D__MUSL__` 的 shell 脚本，cc-rs 再补一个 `--target=` 也能工作；`AR` 用 SDK 的 `llvm-ar`。`target_os` 仍是 `linux`、OHOS 体现在 `target_env = "ohos"` → 条件编译用 `cfg(target_env = "ohos")`。
- **OHOS 上跑 TUI（模拟器已实测，2026-10-22）**：crossterm 的 `enable_raw_mode` 用 `tcsetattr(TCSANOW)` → ioctl `TCSETS`，
  而 shell 域对**继承来的 pty fd** 只放行 `TCSETSW`/`TCSETSF`（`TCSETS` 回 `EACCES`）→ `ratatui::init()` 直接 panic。
  另：`hdc` 不给设备侧 pty 传窗口大小（`TIOCGWINSZ` 报 0×0、`TIOCSWINSZ` 也被拒）→ 全屏视口退成 0 行 0 列。
  解法全在 `crates/tui/src/ohos.rs`（`cfg(target_env = "ohos")`，网络兼容代码在 `crates/core/src/arch/ohos/net.rs`）：
  自己用 `TCSADRAIN` 进 raw 模式 + 报 0×0 时退 `Viewport::Fixed`
  （尺寸取 `COLUMNS`/`LINES`，缺省 80×24 → 设备上 `export COLUMNS=100 LINES=30` 才能对上自己的终端）。
  交互测法：`hdc shell`（**不带命令**才给设备侧 pty）+ 本机 pty 驱动，`hdc shell "cmd"` 是非 tty。
- 本机 nightly（1.100.0）格式串**不接受 `f` 类型**：`{x:.1f}` 报 `unknown format trait f` → 用 `{x:.1}`。
- 跨平台检查（rustup 装 target 会被代理证书挡住）：用 curl 下 `rust-std-<target>.tar.xz` 解到 `$(rustc --print sysroot)/lib/rustlib/`，再拿临时 crate 把要查的代码 `include!` 进去 `cargo check --target`（整包会被 `ring` 的 build script 挡住）。

## 踩坑记录

- **pty 驱动验证 TUI**：必须设 winsize（`ioctl(TIOCSWINSZ)`），否则界面根本不出现；断言屏幕内容用 pyte 还原（`screen.buffer[y][x].data` 自己拼文本），且**必须在 Ctrl+C 之前抓屏**（退出时 restore 会抹掉）。
- **字符串按字节切片前退到字符边界**（`markdown.rs::fingerprint` 曾因中文超 64 字节 panic 崩整屏、会话都没落盘）。
- **TUI 期间写 stderr = 砸屏** → 一行文本走 `notice::warn`（`tracing`，`pie::notice`；TUI 装一个只接这个
  target 的 layer 进消息流），进度/流式走 `ui::progress` / `ui::stream`（进程级单槽 sink，`App::run` 装/卸）。
- **PyO3**：`Python::with_gil`/`allow_threads` 改名 `attach`/`detach`，`detach` 闭包按引用捕获要求 `Sync`（`mpsc::Receiver` 得按值进闭包）；`bool::into_pyobject` 给 `Borrowed<PyBool>`（要 `.to_owned()`）；给异常实例挂属性得 `call1` 建实例再 `PyErr::from_value`。自动摘要默认关闭。手动 `compact()` 返回折叠的消息数。
- **修 TUI 的测试别用 `PIE_HOME` 环境变量隔离**（进程级，会与并行用例抢）；`/model`、`/thinking` 这类会写回配置的用例要自己给 `Config { config_file: Some(临时路径), .. }` —— 否则覆盖用户真实的 `~/.pie/config.toml`。目录隔离现在有更好的路子：`Pie::new(config, Storage::at(临时目录))`（落盘都走 `storage.store(...)`，不再读 `PIE_HOME`）——存量用例仍沿用 `PIE_HOME` + `env_lock`（只迁了 `context::tests::gc_keeps_referenced_files_only` 作示范）。**env 改动一律走 `config::set_env` / `config::unset_env`**（2024 edition 起 `std::env::set_var` / `remove_var` 是 `unsafe`，那层 unsafe 收在 helper 里）。
- **`prompts/` 里的内置正文用小写名**（`system.md` / `memory.md`）：代码是 `include_str!("../prompts/system.md")`，macOS 大小写不敏感照样编过，**Linux 上会直接编译失败**。
- **批/扇出的 sink 与 `tracing` 的全局 subscriber 都是进程级的**：`ui::tests::installed_sink_takes_over_until_dropped`
  原来断言 sink 的**全部**内容 → 别的用例同时 `warn` 就会随机红；现在只比对本用例那几条。
  抓 `tracing` 的用例统一走 `crate::test_trace`（全局 subscriber 只能装一次，谁先跑谁赢过）。
- 并行跑 `cargo test` 时偶发假失败（macOS）：刚 spawn 的子进程偶尔立刻以 SIGKILL 返回（`[exit=137]`，旧版记 `-1`），表现为 `shell_*` 随机挂一条；单跑或 `--test-threads=1` 永远通过，与代码无关 → 挂了先重跑。
- **第二类假失败：env 竞态**（2026-10-08 实测）。`config::tests::ensure_config_file_writes_defaults_once_and_keeps_existing` 调 `Config::load` 读 `OPENAI_API_KEY`，但**自己不持 `ENV_LOCK`**，而别的用例（`config::tests::env_overrides_*`）会临时把该变量设成 `sk-env` → 断言 `left: sk-469c… / right: sk-env` 随机红。`cargo test --lib ensure_config_file` 单跑必过。同款风险：凡「`Config::load()` + 断言 env 相关字段」的用例都该拿 `ENV_LOCK`。

