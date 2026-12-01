# pie：RPC（对外协议）—— 设计讨论稿

> **状态**：**只到讨论结论，未实现**。
> 目标场景：**多 UI 前端**（TUI / web / Android / iOS）—— 同一个 pie 会话能被不同前端驱动。
> 相关：`docs/wasm-extension.md`（扩展面 = WIT）、`docs/tool-contract.md`（工具面）、
> `docs/sdk.md`（进程内嵌入）、`MEMORY.md`（当前状态）。

---

## 0. 一句话

**RPC = 前端通道（别人驱动 pie），不是第二种扩展机制。**

| | 在 pie **内部**增加行为 | 在 pie **外部**驱动它 |
| --- | --- | --- |
| 谁 | wasm 扩展（工具 / 事件 / UI） | 前端（TUI / web / 手机 / 编辑器） |
| 用什么 | **WIT**（类型化 ABI，能拿 `resource session`、能同步回调） | **JSONL + JSON-RPC**（跨语言、跨进程、能被任何客户端接） |
| 为什么不同 | 要跨边界调内部对象，必须类型化 | 只要能发命令、收事件 |

两层都存在，**且不重叠**。让 RPC 承担扩展职责（注册工具、否决 `tool_call`、改消息流）= 复活 pyplugin。

---

## 1. 为什么要做（以及为什么现在不急）

### 1.1 每种前端只有一条可行架构

| 前端 | 可行架构 | 说明 |
| --- | --- | --- |
| **TUI** | 进程内（现状） | ratatui 直接画 |
| **web（浏览器）** | **只能协议** | 浏览器跑不了 pie（要 shell / 文件 / 子进程；编成 wasm 等于把这些全废）。必然「pie 在服务端 + 前端连上来」 |
| **Android / iOS** | ① FFI 嵌入（`uniffi`，像 `bindings/pie-py` 那样）<br>② 连你电脑上的 pie（daemon + 协议） | 个人助理场景②更自然：手机只是遥控器，shell / 文件 / key 都在电脑上 |
| 编辑器插件 | 协议（stdio） | 与 pi 同 |

**所以协议至少要为 web 存在**；移动端取决于选「App 内嵌」还是「远程连」。

### 1.2 诚实结论：现在没有一条「非做不可」

| 理由 | 成立吗 |
| --- | --- |
| web / 移动端前端 | ❓ 取决于是否真要做（做了才成立） |
| 多 TUI backend | ❌ 渲染层的事，进程内换实现即可，**不需要协议** |
| 脚本化 | 🟡 `-p` + `--mode json` 已覆盖一次性 |
| ~~第二停止通道~~ | ❌ **已被 `on-key` 护栏消解**（扩展吞不掉 `esc`/`ctrl-c` 了） |
| 无 TTY 的集成测试 | 🟡 已有 SDK 级 `Pie` 测试，边际收益小 |
| 当 MCP server 被别的 agent 驱动 | ❓ 那时应直接做 **MCP**，别自造 RPC |

**触发条件**（命中任一才启动）：

1. 真要做一个非 TUI 的前端（web / 编辑器面板 / 网页）；
2. 要让**别的 agent** 驱动 pie（→ 直接做 MCP server）；
3. 要在无 TTY 环境跑**交互式**会话（不是一次性）。

> 协议的价值随前端数量线性增长，成本从**第一个**消费者开始全额支付 —— pyplugin 就是「一个消费者的协议」的教训。

---

## 2. pyplugin 的教训与三条红线

### 2.1 它死于四件事（不是「有协议」）

| # | 错 | 后果 |
| --- | --- | --- |
| 1 | 协议是**唯一的扩展通道** | 一切能力都要在协议里复述：工具 schema、`S` 的每个方法、事件词表 |
| 2 | **三处手写**、没有一处会因为你漏改而报错 | `docs/extension.md §7.1` 自记「两边一定会漂」 |
| 3 | 宿主**进程级** vs 订阅/动作**会话级** | 逼出 `extensions` / `owners` / `actions` 三张旁表 + `session_id` 路由 |
| 4 | **跨边界同步回调**（`tool_call` 等回话） | 超时 / fail-open / 死锁一整套 |

### 2.2 RPC 会不会重演

| # | pyplugin 的错 | RPC |
| --- | --- | --- |
| 1 | 唯一扩展通道 | **不会**：RPC 是前端通道，扩展仍只有 WIT 一条路 |
| 2 | 三处手写 | **会，但可挡**：请求/响应/事件用**一个 serde 类型** + 一份 golden JSON 同时测两端；且客户端是**我们自己的**（不像 pyplugin 要服务任意插件作者） |
| 3 | 进程级 vs 会话级 | **不会**：RPC 天然「一个进程一个会话」，没有共享宿主 |
| 4 | 跨边界同步回调 | **会，但只有一处**：客户端要弹 `select`/`confirm` 就得「服务端发请求、等应答」。**而这套我们本来就要做**（`ask`：分片阻塞 + 超时 + fail-open）→ 是「同一套复杂度，两个前端共用」（这正是 `UiBackend` 的意义） |

### 2.3 三条红线

1. **RPC 客户端不许当「扩展」**：不能注册工具、不能订阅/否决 `tool_call`、不能往消息流里插内容。那些只属于 wasm 扩展。
2. **方法集不做 `Session` 方法的一一映射**：只放「用户能做的事」，分组：
   会话生命周期（`new` / `switch` / `get_state`）· 回合（`prompt` / `steer` / `abort` / `clear_queue`）·
   配置（`set_model` / `set_thinking_level` / `compact`）· 观察（事件流）。
   每加一条都要问：**前端真的需要，还是我在暴露实现细节？**
3. **只投影已有抽象**：事件名直接用 `Event::name()`，递话用 `inbox`，控制用 `Actions`。不新造平行抽象。

> ⚠ 现实风险：pi 的 `rpc-commands.md` 有 25+ 个方法，其中 `set_model` / `cycle_model` / `get_available_models` /
> `set_steering_mode` / `set_follow_up_mode` … **已经是在复述 Config/Session 的面**。GUI 需求一上来，
> 「窄接口」很容易长成第二套 API —— 只能靠红线 2 顶住。

---

## 3. pi 是怎么做的（2026-12 查证）

**它自己造的协议，没有 `jsonrpc` 字段**（`grep -rc jsonrpc docs/*.md` 全 0），用 `type` 判别：

```jsonc
// 命令（stdin）
{"id": "req-1", "type": "prompt", "message": "Hello"}
// 应答（stdout）
{"id": "req-1", "type": "response", "command": "prompt", "success": true,
 "data": {"disposition": "started"}}        // handled | queued | started
// 事件（stdout，无 id）
{"type": "agent_start"} / {"type": "message_start", "message": {…}}
// 扩展 UI 子协议（服务端 → 客户端 → 回话）
{"type": "extension_ui_request", "id": "uuid-1", "method": "select", …}
{"type": "extension_ui_response", "id": "uuid-1", "value": …}
```

- **framing 是严格 JSONL**，它的文档有两条值得照抄的告诫：
  - 只按 LF 切、剥可选 CR；**U+2028/U+2029 在 JSON 字符串里是合法内容、不是记录边界** → 不能用 Node `readline`；
  - **stdout 只放 JSONL，诊断一律走 stderr**。
- **方法集是领域自造的**（25+）：`prompt` / `steer` / `follow_up` / `abort` / `clear_queue` /
  `new_session` / `get_state` / `get_messages` / `set_model` / `compact` / `bash` / `switch_session` …
  语义很细：`streamingBehavior: steer|followUp`、`disposition`、`abort` = **等服务真正空闲**。
- **一个必须照抄的细节**：要实现交互式 Esc，客户端先 `clear_queue`（拿到被清掉的待发文本）再 `abort`，
  再把文本还原进编辑器。**pie 现在没有「取回待发消息」的接口**（`inbox` 只有 drain）—— 做 RPC 要补。

---

## 4. 我们的选型：**信封别自造，方法集只能自造**

| 层 | pi | pie 建议 | 理由 |
| --- | --- | --- | --- |
| **framing** | 严格 JSONL | 照抄（Rust `BufRead::lines()` 天然按 `\n` 切、剥 `\r`） | 标准、无歧义 |
| **信封** | 自造 `type` 判别（≈ 省了版本头的 JSON-RPC） | **JSON-RPC 2.0**（`jsonrpc`/`id`/`method`/`params`/`error`） | ① 现成标准、客户端库遍地；② 错误语义现成；③ **MCP 的 wire 就是 JSON-RPC 2.0 + JSONL** → 将来接 MCP 复用同一层 |
| **方法集** | 自造 25+ | **必须自造**，命名照 MCP：`session/prompt`、`session/cancel`、`session/state`、`ui/request` | 领域特有，通用框架表达不了 |
| **传输** | 只有 stdio | **传输无关**：stdio（LF 分帧）/ unix socket（LF）/ **WebSocket（一条消息一帧）** | web 必须 WS |
| **能力协商** | `mode: "tui" \| "rpc" \| "json" \| "print"` | `ui/hello { capabilities: ["notify","status","ask","tab"] }` | 粗粒度枚举不够：web 可能不支持 tab |
| **事件降采样** | 扩展默认不收 token 增量 | `event/subscribe { kinds, coalesceMs }` | 跨网络收 `content_delta` 会痛；客户端自己决定增量与合并 |

---

## 5. 架构：会话归谁

| | **A：daemon 独占**（pi 的做法） | **A′：broker 在 TUI 进程里** | **B：serve 独立（不共享）** |
| --- | --- | --- | --- |
| 形态 | `pie serve` 持有会话，所有前端（含 TUI）都连它 | TUI 照旧持有 `Session`，另开 socket 给远程前端 | TUI 内嵌；另起 `serve` 服务**别的**会话 |
| 同一会话在多设备接续 | ✅ | ✅（**前提：TUI 开着**） | ❌ |
| TUI 改动 | ~450–550 行（见 §6） | **~150 行**（加一个 server 任务 + 7 个写操作经队列） | 0 |
| 新代码 | ~900–1250 行 | ~500–700 行 | ~700 行 |
| 两份实现风险 | 有（除非砍掉内嵌） | **无**（只有一条路） | 无 |
| 升级到 A | — | 协议/客户端已有，只搬 `Session` | — |

**建议**：先做 **A′** 验证手机/web 体验（成本 1/3），验证过了再决定是否升到 A。若升级，**不要保留「无 daemon 时内嵌」的 fallback** —— 那等于两份实现，长期负担远大于省的启动逻辑。

⚠ **会话锁**：现在**没有**跨进程锁，两个进程同时写会把 `session.jsonl` 写坏。daemon 化之后 `pie -s <同一个会话>` 必须**拒绝或排队** —— 这是必然要做的（不管选 A 还是 A′）。

---

## 6. TUI 侧改动量（实测，2026-12）

`App` 对 `Session` 的耦合**已收在两个 helper 里**，全清单 17 个点：

| 位置 | 现在 | 模式 A | 行数 |
| --- | --- | --- | --- |
| `with_session`（**3 个调用点**） | `try_lock` 同步读 | 读**本地缓存**（daemon 推 `session/state`） | ~60 |
| `with_session_mut`（**7 个调用点**） | `try_lock` 同步写 + 重生 `Snapshot` | 发请求，**回执里带新 state** | ~120 |
| `self.session.clone()` + `spawn` 跑 `aturn`（2 处） | TUI 里跑回合 | 发 `prompt` + 等 `turn/done` | **−40** |
| `self.session.lock().await.llm.clone()`（1 处） | 直接拿 `LlmClient`（模型列表 / 余额） | daemon 提供 `llm/models` / `llm/balance` | ~30 |
| `session_dir` 直读（1 处） | 从 `Session` 拿 | 从缓存 `SessionView.path` 拿 | ~10 |
| `Snapshot::capture(&Session)`（4 处） | 从 `Session` 构造 | 从缓存构造 | ~40 |
| **新增 `SessionClient`** | 无 | 请求/响应/事件 → 本地缓存 | ~250–350 |
| **渲染**（pane / status / input / palette / tabs / 画布） | — | **零改动** | **0** |

**TUI 合计：~450–550 行改写（净 +350~450）≈ `app.rs` 的 10%。** 比例上 **TUI : TUI 外 ≈ 1 : 2.5**。

### 6.1 三个不是行数的问题

1. **缓存一致性**：写操作现在是「改完立刻读到新值」，跨进程后是「等回执」。**做法：新 state 塞进每个回执**，客户端不额外请求 —— 漏一个就会出现「界面显示旧模型」这类 bug。
2. **别留内嵌 fallback**（见 §5）。
3. **事件量大**：TUI 现在订阅 `*`（含 delta）。跨边界必须能降采样，否则流式体验被协议拖慢。

---

## 7. 安全：**监听端口 = 按设计就是远程执行**

pie 是 YOLO（无沙箱、`bash` 全权）。一旦监听 TCP/WebSocket，能连上的人就能用你的机器和 API key。

- 默认**只绑 localhost**；
- 非 localhost 必须显式开 + **token**（或强制 SSH 隧道）；
- 移动端更现实的是**反向连接**（pie 主动连中继），不给电脑开入站端口。

这条是「能不能做成 daemon」的前置条件，不是以后再说。

---

## 8. 落地顺序（等触发条件命中后）

| 步 | 内容 | 为什么这个次序 |
| --- | --- | --- |
| 1 | **`UiBackend` 收敛**：把 `log` 里那几个 UI 语义 + 结构化 UI 合成**一条**通道，并给 `ask` 留位置 | 多前端的唯一接缝是「谁显示 UI」 |
| 2 | **协议骨架**：JSON-RPC 2.0 类型 + 传输无关 + `ui/hello` 能力协商 + `event/subscribe` 降采样 | 先把契约形状定死，再写实现 |
| 3 | **A′**（broker 在 TUI）+ 一个 web 极简页 | 最便宜的第一个非 TUI 客户端 |
| 4 | 评估是否升到 A | 那时只需把 `Session` 搬进独立 daemon |

---

## 9. 待定

1. **模式 A vs A′** —— 需求是「同一会话在多设备间接续」还是「手机/网页开自己的会话」？
2. 是否保留「无 daemon 时内嵌」（**建议不**）。
3. 方法集清单（先按 §2.3 的四组给，逐条过红线 2）。
4. 事件降采样的默认粒度（`coalesceMs` 默认值 / 哪些事件默认不推）。
5. `clear_queue` 需要先给 `inbox` 加「取回待发消息」的能力（见 §3）。
