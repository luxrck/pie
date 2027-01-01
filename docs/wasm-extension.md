# WASM 扩展

Pie 使用 [WIT v3](../wit/v3/pie.wit) 和 Wasmtime 52。一个组件声明一个具名注册表，可同时提供操作和事件监听器。Rust 扩展使用 `pie-core` 的 WASI 构建，其他语言直接实现 WIT 的 `extension` world。旧版组件需要按新接口重新编译。

## 编译和验证

在仓库根目录执行以下命令。宿主需要开启 `wasm` feature。构建 Rust 组件需要支持 `wasm32-wasip3` 的工具链和对应的标准库。

```sh
cargo build --manifest-path examples/wasm-memory/Cargo.toml --target wasm32-wasip3
cargo build --manifest-path examples/wasm-safe-bash/Cargo.toml --target wasm32-wasip3
cargo test -p pie-core --features wasm --lib wasm
cargo test -p pie --all-features --test cli_mcp --test cli_server
```

将要启用的 `.wasm` 文件放入工作区的 `.pie/extensions/` 或全局的 `~/.pie/extensions/`。可执行文件仍按 [bin 工具协议](tool-contract.md) 加载。模型、命令和 MCP 的出口分别按 [操作与出口](extension.md) 筛选。

## Rust 扩展

参考 [计数与事件](../examples/wasm-memory/src/lib.rs) 和 [异步确认与工具调用](../examples/wasm-safe-bash/src/lib.rs)。库类型为 `cdylib`，依赖声明见 [Cargo.toml](../examples/wasm-memory/Cargo.toml)。

```rust
use pie::{Ctx, OpResult, Registry};

/// Find a value in the extension's session state.
#[pie::op(tool, command = "/lookup", mcp)]
fn lookup(ctx: Ctx, key: String) -> OpResult {
    Ok(ctx.state.get(&key).unwrap_or_default().into())
}

#[pie::export]
fn extension() -> Result<Registry, String> {
    let mut r = Registry::new("memory");
    r.register(lookup)?;
    Ok(r)
}
```

- 每个组件放一个 `#[pie::export]`，函数返回 `Result<Registry, String>`。工厂只注册声明，避免在这里读取会话或发起操作。
- `#[pie::op]` 支持同步和异步函数。首个 `Ctx` 参数由宿主注入。其余参数、文档注释和 `#[serde(default)]` 生成参数描述。无出口的操作只在注册表中可见。
- `r.on(topic, |event, ctx| Box::pin(async move { ... }))` 注册监听器。修改 `event.data` 后返回 `Ok(())`，宿主按 [事件契约](events.md) 校验。返回 `Err(reason)` 可否决允许拒绝的事件。TUI 快捷键使用 `ui/key`，读取 `data["key"]`，将 `data["consumed"]` 设为 true 可消费按键。
- 操作和监听器共享同一会话的 `ctx.state`。用 `get`、`insert`、`remove`、`keys` 和 `clear` 操作 JSON 值。持久状态写入 `session/state`。组件自身的内存只在当前实例内有效。

## 跨语言协议

`manifest()` 返回 JSON，`contract` 为 3。`operations` 按本地名声明，`events` 的数组下标标识监听器。可选的 `system_note` 可以放在组件或操作上。

```json
{
  "contract": 3,
  "name": "memory",
  "events": ["input/submitted"],
  "operations": [{
    "name": "stats",
    "description": "Count prompts",
    "parameters": {"type": "object"},
    "exports": {"tool": true, "command": "/stats", "mcp": true}
  }]
}
```

`invoke` 是 WIT 异步函数，接收以下两种 JSON 之一。

| 调用 | 输入 | 成功返回 |
| --- | --- | --- |
| 操作 | `{"method":"memory/stats","params":{}}` | `{"status":"success","content":{"inputs":1}}` |
| 监听器 | `{"event":"input/submitted","listener":0,"data":{...}}` | 修改后的事件对象或 `null` |

宿主按扩展分配身份，`snapshot` 提供 `owner`、`session` 和 `call`。状态读写使用 WIT 的 `state-*` 函数。缺失键返回 `none`，JSON 空值返回 `some("null")`。可通过 `is-cancelled` 查询取消或异步等待 `cancelled`。

`emit` 仅能发布本扩展域的事件。`submit` 异步调用当前启用的其他扩展或内置工具、`turn/cancel`、界面提示与问答、标签页操作。禁止自调用、循环调用、私有操作和直接修改会话。按键路径仅允许非阻塞的宿主操作。Rust 中用 `ctx.submit(method, params)?.await?` 取得结果。

完成的操作返回结构化结果，状态为 `success`、`failed`、`cancelled` 或 `timeout`，超时附带 `timeout_secs`。宿主会向组件提供正文、头区、溢出路径和附件信息。组件返回的文件路径不会直接变成本机附件。提交失败或权限不足走 WIT 的 `err`。

## 运行时

同一路径的组件按会话分别实例化。一次调用结束就释放该次的上下文。陷阱或调用被中途丢弃后，下次调用重新实例化。宿主不预开放目录、网络和环境变量。启用的工具仍可执行本机操作，安装组件前应核对工具范围。

操作有 120 秒上限，事件执行预算 10 秒，按键回调预算 50 毫秒。用户回答界面问题的等待时间从执行预算中扣除，调用仍受总时限约束。同步死循环由 Wasmtime epoch 中断。
