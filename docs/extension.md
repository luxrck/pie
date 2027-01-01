## 操作与出口

用 `Registry::new("memory")` 声明扩展，用 `Registry::builtins(defaults)` 建宿主表。普通函数使用 `#[pie::op]`。需要自己实现 `Operation` 时用 `registry.typed::<T>(name, exports)`。两种写法共享注册校验与调度。

```rust
/// Look up a memory by name.
#[pie::op(tool, command="/a", mcp)]
async fn search(ctx: pie::Ctx, query: String) -> pie::OpResult {
    Ok(ctx.state.get(&query).unwrap_or_default().into())
}

let mut memory = pie::Registry::new("memory");
memory.register(search)?;
registry.merge(memory)?;
```

规范名是 `memory/search`。默认工具名为 `memory_search`，默认命令为 `/memory search`，MCP 候选名为 `memory__search`。MCP 声明不会启动服务。出口可以通过 `[tools]`、`[commands]`、`[mcp]` 的 `spec` 独立筛选，支持 `memory/*` 和 `memory/search as find`。命令接受 JSON 对象，也可以将唯一必填字符串作为位置参数，其他选项用 `--limit 10`。

持有会话时用 `pie.apply(op).await`。扩展调用 `ctx.submit(method, params)?` 即提交，回执可等待。工具或监听器请求会话写操作时只排队，等待该回执立即报错，不能重提。持有共享会话的外部宿主可预先创建 `Ctx::client(&pie).await`，提交后自动唤醒空闲会话。关闭会话会终止等待。取消不依赖会话锁。

`registry.on(topic, |event, ctx| Box::pin(async move { ... }))` 按会话绑定。可编辑事件串行等待，其他通知经过 256 项有界队列，过载时丢弃新通知并告警。单个通知超时为 30 秒。只有绑定的扩展身份能通过 `ctx.emit("memory/updated", data)` 发布本域通知。

## stdio MCP 服务

```sh
pie mcp --list       # 查看各扩展声明的工具数和默认启用数
pie mcp --list cu    # 查看 pie mcp cu 会提供哪些工具
pie mcp              # 按 [mcp].spec 导出
pie mcp cu           # 选择 CU
pie mcp cu,memory    # 还需编译并安装 memory 示例扩展
```

`--list` 只查看注册表，不启动服务。指定扩展时会列出每个工具的启用状态，已启用的工具显示客户端实际使用的名称。扩展名可以是 `list`，例如 `pie mcp list` 会尝试启动这个扩展。

MCP 客户端通过标准输入输出启动并连接 Pie。日志写入标准错误。每个进程使用独立的临时会话，同一连接内的工具串行执行并共享扩展状态。无需启动 `pie server` 或填写模型 API Key。

```toml
[mcp]
spec = ["cu/windows as windows", "memory/*"]
```

- 不带参数时，未配置 `[mcp].spec` 就不会导出工具。单独设置 `[tools]` 不会开放 MCP 访问。
- 指定扩展时，未配置 `[mcp].spec` 就导出该扩展声明的全部 MCP 工具。已有配置时只取交集，并保留配置中的别名。上例中 `pie mcp cu` 只导出 `windows`。显式指定的扩展不存在或没有可用出口时启动失败。
- `tools/list` 返回导出名和输入 Schema。`tools/call` 仅接受已导出的名字。JSON 对象以文本和 `structuredContent` 两种形式返回，图片以 MCP 图片块返回。执行失败时检查 `isError`。可用 `notifications/cancelled` 取消运行中或等待中的调用。

CU 的客户端配置与权限见 [接入 MCP 客户端](cu.md#接入-mcp-客户端)。WASM 扩展需要启用 `wasm` feature。

## Python SDK 扩展

将可信的、没有执行位的 Python 文件放进数据根的 `extensions/`，如 `extensions/memory.py`。Python SDK 创建 `pie.Pie` 或通过 `Registry.from_spec` 选工具时，按工作区、全局的顺序发现文件，同一目录按文件名排序。以 `_` 开头的文件跳过，Unix 可执行脚本仍按 BinTool 的 `--schema` 契约加载。模块顶层会执行 Python 代码，只在可信目录使用自动加载。

```python
import pie

def extension() -> pie.Registry:
    registry = pie.Registry("memory")

    @registry.op(tool=True, command=True, mcp=True)
    async def remember(ctx: pie.Ctx, text: str):
        ctx.state["last"] = text
        return text

    return registry
```

每个文件提供同步入口 `extension()`，返回有名字的注册表。只合并明确注册的操作和监听器。加载失败或名字冲突会报告文件路径。需要手动选择时用 `registry.merge(pie.Registry.load(path))`。仅要内置工具时用 `pie.Registry.builtins(config)`。

`pie.Ctx` 可选，必须是第一个位置参数，不进入模型 Schema。同步和异步函数都可返回字符串、JSON 或结构化的工具输出。状态通过 `ctx.state` 按会话和扩展隔离。

自动加载 Python 源码的宿主是安装了绑定的 Python SDK。独立 Rust CLI 不内嵌 CPython，直接加载 BinTool 和启用对应 feature 的 WASM 组件。
