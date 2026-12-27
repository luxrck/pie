# SDK（`Pie` / `Chat`）—— API 面与决策

> 2026-11-29 合并：原 `docs/sdk-design.md`（2026-11-24 的 API 面设计，已删）+ 另一台设备上的项目记忆
> `mem.md`（2026-11-19 ~ 11-24 的架构决策与踩坑，已删）。
> **同日删掉 `Llm` 句柄与 tape/cache**（见 §5）：无状态调用现在是 `Pie::llm(prompt, LlmOptions)`。
> **2026-12-11 删掉 `Batch` / `Sample` / `Stats` / `spawn` / 去重器**（见 §5）：扇出归调用方（tokio / asyncio）。
> **红线与当前状态**见 `MEMORY.md`；历史见 `docs/CHANGELOG.md`；Python 侧见
> `docs/python-bindings.md`；用法示例见 `README.md` / `examples/`。

## 0. 一句话与全景

**`Pie` 是「一条任务的执行体（配置 + 会话槽 + 默认参数）」，`Chat` 是「一条对话链」。**
**扇出（批处理）不是库的事**：每条样本自己 `fork` 一个句柄，并发/限流/续跑/进度由调用方用
tokio 或 asyncio 写。

```
Pie ──┬─ chat(prompt)         → Chat        一条对话链（then 循环 / 工具循环）
      ├─ llm(prompt, options) → Completion  一次无状态调用（不建会话、不进历史）
      ├─ json::<T>(..) / choose(..) / judge(..)   上面那条的三个特化
      ├─ fork(..) / at/load/open          派生会话（身份 / 上下文）← 扇出的句柄就是它
      ├─ on(kind, cb)                     跨回合事件订阅（回合 / 工具 / 模型变化）；
      │                                  回调拿 `&mut Event` → **能改写 `tool_call`** 的参数/工具名
      └─ brief(n)            → Brief       从当前对话蒸馏经验包
```

## 1. API 面

### 1. `Pie`（37 个 `pub fn`）


**配置 / 资源**：`new` / `from_config` / `config` / `model` / `reasoning_effort` /
`temperature(t)` / `max_tokens(n)` / `tools(IntoTools)` / `max_steps` / `parallel_tools` / `stream` /
`memory(on)`（记忆那一节进不进提示词；**默认关**，**建会话前**调）/ `builtin_tools`

**会话身份**：`open(ws, Attach)`（**唯一带身份的入口**：`Attach::New` 总是新建 / `Latest` 接上次 /
`Id("c03")` 按名字 / `Dir(&p)` 按路径；等价 CLI 的 `-r` 与 `-s`）/ `attach(ws, Attach)`（用现成配置）/
`fork(Inherit, Name)`（`Name::Auto` 自动名 / `Name::Id("writer")` 团队里按名字寻址）/
`ephemeral()`（**暂存视图**：目录在 `.staging/`、活不过进程）/ `save` / `session_id` / `session_dir` /
`history` / `history_arc` / `try_history` / `summary` / `session_usage` / `steps` / `usage`

**agent 之间递话**（见 §1.7）：`send(to, prompt).await`（话进对方收件箱）/ `recv(timeout).await`（成员自己等活）

**干活**：`chat(prompt)` / `run`（一句 → 正文）/ `brief` /
**一次调用**（无会话）：`llm(prompt, LlmOptions)` / `json::<T>` / `choose(.., choices)` / `judge(rubric, ev, opts)`

**控制**：`cancel` / `cancelled` / `compact(mode)` / `clear` / `on(kind, cb)`

**改写工具调用**（SDK 面能做，与 wasm 扩展的 `current_event::set_data` 同一条路）：

```rust
use pie::event::{Event, TurnEvent};

let _sub = pie.on("tool_call", |event| {
    if let Event::Turn(TurnEvent::ToolCall { arguments, .. }) = event {
        *arguments = r#"{"command":"ls"}"#.into();   // 执行的就是这份
    }
    Ok(())
})?;
```

白名单（`event::apply_rewrite`）：只有 `tool_call` 的 `name` / `arguments` 能改；
`id` / `message.role` / `turn_done` 等一律只读。按注册顺序**链式**（后一个看到前一个改过的值）。

**三个面形状不同、语义一致**（都是「改宿主那份」）：

| 面 | 改写写法 |
|---|---|
| Rust | `*arguments = r#"{\"command\":\"ls\"}"#.into()`（`&mut Event` 字段） |
| wasm | `current_event::set_data(json)` |
| Python | `ev.data["arguments"]["command"] = "ls"`（`ev.data` 是 **dict 本体**，不是副本） |

**远端**：`models` / `balance`（CLI/TUI 用，不进 Python 绑定）

**「会话槽」的三态**：`Empty`（还没对话）→ `Live`（有会话）→ 会不会活过进程由
`Session::is_durable()` 表达（`false` = **暂存会话**：目录在 `<sessions>/.staging/<id>/`，
写法跟普通会话一样；`save()` = `rename` 提升到 `<sessions>/<id>/`，不提升就 `Drop` 删）。

### 2. `Chat`（8 个方法，`IntoFuture`）

```rust
pub fn chat(mut self, prompt: impl Into<Prompt>) -> Self;   // 一步：一批现成消息（入队即校验）
pub fn then<F, Fut>(mut self, f: F) -> Self                 // 一段策略：返回 Some 继续 / None 结束这一段
where
    F: Fn(Pie, Round) -> Fut + Send + 'a,
    Fut: Future<Output = Option<String>> + Send + 'a;
pub fn tools(mut self, tools: impl IntoTools) -> Self;      // 从这一步起（不消耗回合）
pub fn max_turns(mut self, n: usize) -> Self;               // 全局回合上限；含 then 的链必须配
pub fn max_steps(mut self, n: usize) -> Self;               // 单回合内（模型↔工具）步数上限
pub fn parallel_tools(mut self, on: bool) -> Self;
pub fn on_turn(mut self, f: impl FnMut(&Round) + Send + 'a) -> Self;
pub async fn run(self) -> Result<ChatOutcome>;
```

`Round { index, stage_index, answer, messages }`（两个 index 都 **0 起**；`index` = **刚跑完那一轮**的
编号，与 `on_turn` 同口径；`messages` = **上一轮新增**的消息 —— `then` 被调用时这一轮还没跑；
想看全量历史用跑完之后的 `p.history()`）：

- `then` 的闭包拿到 `(Pie, Round)`，**能跑工具/模型**（观测、判分、扮演用户都写在这一个闭包里）；
  Python 侧的回调还可以是 `async def`（协程会被 await 完再取返回值）—— 这就是"user_agent + 自动续跑"
  的写法（见 `examples/goal_driver.py`）；
  返回 `Some(下一句)` → 注入一条 user 消息再跑一个回合 → **再问这个闭包**；返回 `None` → 这一段结束，
  走队列里的下一步；
- 想“这段只跑一次”：`if r.stage_index > 0 { None } else { Some(..) }`；
- `Fn(Pie, Round) -> Fut` 是泛型两参：`Box::pin` 藏在库里，调用点写 `|pie, r| async move { … }` 即可。

`Chat` **持有**一份 `Pie`（克隆共享会话槽），所以 `p.chat(..)` 之后 `p` 立刻可用。

**改 system prompt 只有这一个入口**：`chat(..)` 开头的 `system` 消息**就是**那条 system
（照抄，一个字都不加）。不给 `system` 时照旧按层拼（`SYSTEM.md` / `AGENTS.md` / 记忆 /
`append_system_prompt` / 运行时状态）。

```rust
p.chat(Prompt::system_user("你是严格的代码评审", "看这段 diff")).await?;
// 发出去就是 [system:"你是严格的代码评审", user:"看这段 diff"]
```

多条 `system` 按 `\n\n` 合成一条；**中段**（非开头）的 `system` 仍是普通消息。
覆盖落成 `{"type":"session/system","verbatim":true,"sections":[…]}` 条目（last-wins，`session.jsonl` 里看得见）→ `-r` / `/clear` / 压缩压实后都还在；
值没变就不重写（不搅前缀缓存）。`Pie::llm(..)` 那条无会话的路本来也是照抄。

### 3. 扇出 = 调用方自己写（库里只有 `fork`）

**2026-12-11 删了 `Batch` / `Spawn` / `Sample` / `Stats` / 去重器**：它们是「tokio / asyncio
本来就该干的事」+ 一层只有 SDK 认识的契约（`resume` / `write_jsonl` / 进度口径）。
库里只留**句柄**：

| 你要的 | 用什么 |
|---|---|
| 一条样本一个**受管子会话**（落盘 + 目录身份） | `p.fork(Inherit::None, Name::Id("<id>"))` → `<父>/children/<id>/` |
| 一条样本一个**临时视图**（不落盘） | `p.ephemeral()` |
| 带经验包 / 带父历史 | `fork(Inherit::Brief(&brief), ..)` / `fork(Inherit::Forked, ..)` |
| 并发窗口 | tokio：`JoinSet` + `Semaphore`；asyncio：`gather` + `Semaphore` |
| 断点续跑 | 自己读产物 jsonl 的 `id` → 过滤输入（~15 行） |
| 边跑边落盘 | 自己写 jsonl，**每行 flush**（崩了也留得下已完成的行） |
| 进度条 / 失败计数 | 自己画 / 自己数（库不画：`ui::progress` 只给装了 sink 的前端） |

```rust
// 每条样本一个句柄；并发/收集都是 tokio 原语
let sem = Arc::new(tokio::sync::Semaphore::new(8));
let mut set = tokio::task::JoinSet::new();
for s in scenes {
    let child = p.fork(pie::Inherit::Brief(&brief), pie::Name::Id(&s.id))?;
    let sem = sem.clone();
    set.spawn(async move {
        let _slot = sem.acquire().await;
        let out = child.chat(format!("为场景 {} 合成 3 条 task", s.id)).await?;
        Ok::<_, pie::Error>((s.id, out.text, child.session_dir()))
    });
}
let mut ok = 0usize;
while let Some(done) = set.join_next().await {
    if let Ok(Ok((id, text, dir))) = done {
        writeln!(out_file, "{}", serde_json::json!({"id": id, "text": text, "child": dir}))?;
        out_file.flush()?;   // 断点续跑靠它
        ok += 1;
    }
}
```

Python 侧的等价写法见 `bindings/python/examples/fanout.py`（~20 行）。

### 4. 一次调用（无会话）：`Pie::llm` / `json` / `choose` / `judge`

```rust
pub async fn llm(&self, prompt: impl Into<Prompt>, options: LlmOptions) -> Result<Completion>;
pub async fn json<T: DeserializeOwned>(&self, prompt: impl Into<Prompt>, options: LlmOptions) -> Result<T>;
pub async fn choose(&self, prompt: impl Into<Prompt>, options: LlmOptions, choices: &[&str]) -> Result<usize>;
pub async fn judge(&self, rubric: &Rubric, evidence: &Evidence, opts: JudgeOptions) -> Judgement;

#[derive(Clone, Default)]
pub struct LlmOptions {     // 按次参数；`None` = 跟随 `Pie` 的默认。**不给链式 setter**
    pub model: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<i64>,
    pub reasoning_effort: Option<String>,
    pub response_format: ResponseFormat,   // 默认 Text
}
```

- **不建会话、不进历史、不发 system prompt、不跑工具循环**。`prompt` 吃 `&str` / `Message` /
  `Vec<Message>` / `&[Message]`（`Prompt`）；返回 `Completion { content, reasoning, tool_calls, usage }`。
- 发送前做一次**消息列表校验**（`validate_batch(.., pending_ok = false)`）：非空、`tool` 必须回应
  紧邻的一组 `tool_calls`、一个 id 只回应一次；**结尾挂着未回应的 `tool_calls` 直接报错**
  （无会话调用没人替它跑工具——agent loop（`Chat`）才会接）。
- 要 **`tool_calls` 但不执行**：用底层 `pie::llm::LlmClient::complete(msgs, tools, opts, |_| {})`
  （绑定里是 `pie.LlmClient`）—— SDK 层不重复提供半截 agent。
- 默认值优先级：`LlmOptions` > `Pie`（`model` / `temperature` / `max_tokens` / `reasoning_effort`）> 客户端/配置。

### 5. 策略与值类型


```rust
pub enum Inherit<'a> { None, Brief(&'a Brief), Forked }  // `Pie::fork(..)` 的上下文策略
```

`Inherit` 只服务 `Pie::fork(..)`（要**立即**建会话的场合）。`Budget { children, steps_per_child }`
已从核心库删除（`steps_per_child` → `.max_steps(n)`，`children` 预检归调用方）。

- 数据集：`Ledger(path, key)`（append-only + `_prov`，`upsert/upsert_with/flush/all/get`）；
- 判分：`Rubric` / `Evidence` / `Judgement` / `JudgeOptions`，入口是 `Pie::judge(..)`（失败不抛，
  进 `Judgement::error`）。

### 7. agent 之间递话（`send` / `recv`）：进程内，无 socket

```rust
lead.send("writer", "把那三个测试补上").await?;   // → 收件箱 id（受理 ≠ 已生效）
lead.send("writer", vec![Message::system("只准改 src/"), Message::user("接着干")]).await?;
while let Some(m) = writer.recv(Duration::from_secs(120)).await {
    writer.chat(m.messages[0].content_text()).await?;   // 拿到的就是这一轮的提问
}
```

- `to` 的解析顺序：`<树根>/children/<to>` → 自身 `children/<to>` → 根的目录名或 `"lead"` →
  `<数据根>/sessions/<to>` → 直接当路径。名字来自 `fork(.., Name::Id("writer"))`（= `children/writer`）。
- 只收 `system` / `user`，**最后一条必须是 user**（否则这一批不构成“一次提问”）；
  `assistant` / `tool` 一律拒 —— 那是伪造对方说过的话 / 远程触发工具。上限 8 条 / 32 KiB。
- **生效点 = 对方的下一个 apply point**（每步开头 `drain_inbox`）→ 天然是 steer，
  绝不会插在 `tool_calls` 与 tool 结果之间（那样服务端会 400）。
- 两条路：会话内部自动 drain（消息变成历史里的 user 消息，带 `source`）；**常驻成员**用
  `recv` 自己取走（取走的不在历史里，交给 `chat` 才入历史）。
- 进程内路由表（`inbox::route/lookup`，键 = 会话目录的**绝对路径**）；**没有 socket / daemon**。
  **跨进程有两个方向，都靠「会话目录里的 `inbox.jsonl`」**（与 `mail` 工具同一格式）：
  - **出**：`send` 在进程内找不到收件人、但会话目录存在时，**回退成追加**它的
    `<会话目录>/inbox.jsonl`；返回 `0`（没有内存 id），且只承载正文（`system` 会并进同一段文本）；
  - **入**：别人往我们的 `inbox.jsonl` 追加一行，`drain_inbox` 在回合边界把它变成一条
    带 `source` 的 user 消息（只消费完整行，进度记在 `inbox.pos`）。
- ⚠ 死锁规则：父对子只 `send` 不等；成员等自己的收件箱。别写“父等子、子等父”。

完整例子：`examples/team.py`（lead + 常驻成员，靠收件箱派活与汇报）。

### 6. `Session`（低层，CLI/TUI 与绑定用）


`Pie` 的每次 `chat` 都落到一条 `Session` 上：`aturn(input, max_steps, parallel_tools, RequestOptions)`、
`aturn_messages(msgs, ..)`（一批消息跑一个回合；`Chat` 的策略步与注入历史走这条）、
`on(kind, cb)`（回调拿 `&mut Event`，动作前的事件可改写）、`compact`、`clear_window`、`save`、`history`、`usage_report`、`cancel`、`cancel_handle`、
`bus_handle`、`retry`、`tool(name) -> ToolHandle`。

`RequestOptions<'a>` 是**传输层**的按次覆盖（`ChatCompletions { reasoning_effort, response_format,
stream, model, max_tokens, temperature }`）；`Pie` 的默认值（`model` / `temperature` / `max_tokens` /
`reasoning_effort` / `stream`）在 `Inner::turn` 里落到它上面。

## 2. 三条设计原则（踩过坑之后定的）


1. **一份实现**：编排/语义只在 Rust 里写一次，Python 绑定只做 adapter。**但“扇出”不算库的语义**
   —— 那是 tokio / asyncio 的事，写两边就必然漂（`_batch.py` 的教训，见 §5）。
2. **不要两个 builder**：`Spawn` / `Ctx` / `ChatRequest` / `Batch` 都是（`Inherit` / `LlmOptions` 是**值类型**，保留）
   “同一件事的第二种写法”，各自漂移过一次 → 全部删掉，用类型参数或入口区分意图
   （`Pie::chat` vs `Pie::llm`）。
3. **落盘身份只由 `fork(Name)` 给**：一条子会话落在哪、叫什么，只有一个入口（`<父>/children/<名字>/`）。
   “一条样本一个会话”就是调用方循环里 `fork` 一下 —— 不用另一层类型去表达。

## 3. 架构决策（2026-11-19 ~ 11-24）


- **`Agent` 已并入 `Pie`**（2026-11-19 落地）：只有 `pub type Agent = Pie`；`Pie::agent()` 已删（= `fork(Inherit::None)`）。
  搬到 `Pie` 上的是 `run/steps/max_steps/parallel_tools/persist_dir`；`persist` 撞已有 id → 建的时候就 `Args`。
  没有 `Agent::session() -> &Session` 的对应物（用 `history()`）。
- **SDK 公开面收敛为一个类型 `Pie`**（2026-11-19 定稿）：删掉 **`Pie::session(..)`** 这个入口
  （用户原话：不需要这个**方法**，不是要把类型藏起来）、`Agent` 只留 `pub type Agent = Pie` 一版别名；
  对外只有 `Pie` + 一个惰性 builder `Chat` + 值类型（`Inherit` / `LlmOptions` / `Prompt` / `ChatOutcome`）。
  **`Session` 类型保持 `pub`**（TUI / Python 绑定 / 测试都直接用 `pie::session::Session`），不要私有化 —— 曾误判成"把 `Session` 转 pub(crate) + feature gate"，那个方案已否决。
- `Pie` 内部持有当前对话：字段名 **`session: Arc<Mutex<Slot>>`**，`Slot = Empty | Busy | Live(Box<Session>)`（叫过 `convo`，已改名）。`Empty` 与 `Busy` 必须分开：前者 `chat` 现建一条暂存会话，后者报 `Error::Busy`。租借用 `Leased` 的 `Drop` 归还（future 被 drop / panic 也不会卡死在 Busy）。
- **`Session` 公开面 34 → 26**（2026-11-23 用户逐条点名；**只删/改名，不加名字**）：
  `new(config, Option<&Path>, llm, registry)`（`new_at`/`path_for`/`resolve_dir` 删；目录原样、`None`→时间戳）；
  `load(dir)` 是唯一载入入口（`Session::resume`/`resume_in` 删，“最近会话”搬到 `cli::latest_session`）；
  `fork_point`/`set_fork`/`seed_history` 三合一成 `pub(crate) fork_delta`；`rehome` → `pub(crate)`；
  `full_history`→`history`、`set_model`→`model`、`set_reasoning_effort`→`reasoning_effort`、`set_tools`→`tools`、
  `fetch_models`→`models`（后三者的提示文案移到调用方，返回 `()`）。
  **插件动作名仍叫 `set_model`/`set_reasoning_effort`**（协议稳定，这是唯一一处与“动作名 = 公开方法名”脱钩）。
- **`persist`/`resume` 只认目录**（2026-11-23）：`persist(None)`→`<数据根>/sessions/chat-<ts>`；
  `persist(Some(dir))`→**原样**（相对就相对，不拼 `sessions/`）；`resume(dir)`→`load(dir)`。
  `id → 目录` 只由 `Storage::session_dir(id)` / `pie.session_dir(id)` 提供。
- **`Pie` 的身份面 = `open(ws, Attach)`**（2026-12-09；旧的 `at` / `load` / `.pie_session/` **全删**）：
  `Attach::New`（总是新的）/ `Latest`（同 workspace 最近一条；没历史就新建）/ `Id(名字)`（作用域根 → 全局根 →
  否则新建）/ `Dir(路径)`（旧格式报错、子会话接管）。`ws` 一次决定配置（`Config::load_for`）、
  scope 根与会话目录；要注入现成配置用 `Pie::from_config(cfg)?.attach(ws, attach)`。
  `Session` 仍对称：`new(dir)` / `load(dir)` / `open(dir)`。
- **workspace 是项目根（≠ cwd）**：`Config.workspace: Option<PathBuf>`（不落盘）；`open/attach` 设成 `ws`，
  CLI 启动时 `= storage.project_root_at(cwd)`；`None` = 无项目（只全局 `<数据根>/memory.md`）。
  `project_root_at(from)` = 往上找**边界**（`.git` / `.pie`），无边界就停在起点（`.git`/内容不再混判）；
  提示词文件在边界内各自取。**工具相对路径仍按进程 cwd**（这一步还没做）。
  会话一律在 `<ws>/.pie/sessions/<id>/`：与 CLI 同一套（“一个会话一个目录 + 扫描/接管/子会话”），
  SDK 不再占一个固定目录名（旧的 `.pie_session/` 已删）。
- **派生只有一个入口 `Pie::fork(&self, Inherit) -> Result<Self>`**（2026-11-21）：`Inherit::{None, Brief, Forked}` 是**纯枚举**，
  只回答"带什么上下文"；**身份**（目录/落盘）交给 `.persist(Some(id))`。`new_session()` / `Pie::agent()` 已删
  （`fork(Inherit::None)` 就是它）；`ephemeral()` 给“不建 `children/` 的运行时视图”
  （否则扇出 1000 条就堆 1000 个空目录）。
  `fork` 借 `&self`（派生）、`persist`/`resume` 吃 `self`（改身份）；只有 `Forked` 会失败（父 `Busy`）。
- 共享/派生规则：`&p` = 同一对话（借用）；`p.clone()` = 同一对话（与 Python 传对象同义）；`p.fork(..)` = 派生独立对话。
- `Inherit` 只管"子任务上下文前缀"：`None`（默认）/ `Brief(&b)`（生产数据默认，共享前缀可命中缓存）/ `Forked`（保真，`N×父历史`）。不做 flags 矩阵。
- 工具集：`Pie::tools(impl IntoTools) -> Self`（**设定**，`&str` 按 `--tools` 说明裁内置 / `Registry` 直接给表）；
  存 `Inner.tools`，**每回合**同步进会话（2026-11-29 修：之前只在建会话时读 `resolved_tools()`，
  对已有会话 `p.tools(..)` 会被静默忽略）。
  **空与不给是两回事**：`""` = 一个工具都没有；`"core"` = 内置全量（旧名 `"builtin"` 仍认，但会 warn）；不给就是默认全量。
  三处覆盖：`p.clone().tools(..)`（整链 + 之后的回合）、`Chat::tools(..)`（**从这一步起**，不消耗回合）、
  子会话上的 `.tools(..)`（只那条子会话）。**没有** `with_tools`。
- `Chat<'a>` **持有** `Pie`（不是借用）：`p.chat(..)` 之后 `p` 立刻可用；`'a` 只约束链上的闭包。
- **扇出不在库里**（2026-12-11）：`p.fork(..)` 拿句柄，并发/限流/续跑/进度用 tokio 或 asyncio（§1.3）。
- `Chat` 同时支持两种写法：`p.chat("a").chat("b").await`（惰性队列）与 `p.chat("a").await?; p.chat("b").await?`（借用型 builder，跑完释放）。
- 记账**只有一个口径**（2026-11-19 定）：`UsageTracker` 的 token = 最近一次上报（= 当前上下文，与 TUI 同口径），只有 `calls` 累加；`Pie::usage()` 按这条并会话用量（calls 累加、token 覆盖）；`Outcome` 不报 token（只 `steps`）；`Budget` 不按 token 限流。
- 取消**只有一个方法**（2026-11-19 定）：`p.cancel()`（`.stop()` 已删并入它）—— 停这一支（在飞打断 + 本链后续回合不跑 + 子任务跟着停），**不粘滞**（`Chat::run` 开头复位，下一次 chat 照常），**往下传不往上**。实现：`Inner.halt: Cancel` + `upstream: Option<Cancel>`（派生时新建 + 记父只读），`Inner::halted()` 统一判断，上游取消时在收尾时落到自己身上逐级下传。**没有 `reset_cancel`**。
- **Python 绑定 = 薄封装 Rust 面，不自创第二套**（2026-11-22 用户定；`_flow.py` / `_ledger.py` / `_batch.py` 均已删）：
  - **扇出不在两边**（2026-12-11）：`pie.Batch` / `Sample` / `Stats` / `ProgressBar` / 去重器全删，
    `p.batch` / `p.spawn` 也没了 —— 每个样本 `p.fork(mode="none", name=<id>)` + `asyncio.gather`，
    示例：`bindings/python/examples/fanout.py`。测试钉着 `not hasattr(pie, "Batch")`。
  - `pie.Ledger` = `pie::ledger::Ledger`（`extend` 删了：核心库没有）；`pie.Chat` 已导出。
  - **绑定不提供“核心库没有的小工具”**（2026-11-22 再删一批）：`pie.read_jsonl` / `read_ids` /
    `write_jsonl` / `simhash` 都没了 —— 它们就是“整份读 + 逐行 serde_json + 转 Python”，读一个 jsonl 用
    `json.loads` 三行就行；去重用 `difflib` / 自己写，落盘用 `open(..., "a")` + 每行 `flush()`。
    判据：**绑定可以少绑定，不能自己长新函数**（除了 `@tool` 这种 Python 侧才存在的东西）。
  - 传 Python 回调进 Rust 的唯一写法：`TaskLocals::with_running_loop(py)` + `tokio::scope(locals, into_future(coro))`
  （`Chat.then` 那条路还在用）；**不能只 `into_future`**，否则 tokio 线程上 `get_running_loop()` 直接失败。
- **插件状态两条腿**（2026-11-22 落地）：
  - `SessionState { tools: ToolStates, slots }` —— 工具状态**内联成字段**（热路径，`tool_states()` 返回 `&ToolStates`），
    槽表留着：两个用户 —— `ReadSnapshots`（读快照）与 `ReplSession`（`repl` 的长活宿主句柄 + 串行锁）。
  - `ToolStates` 内部分 `tools`（工具名）/ `hooks`（插件名）两个命名空间，同名不互踩；Rust 侧入口 `Session::set_hook_state(owner, data)`。
  - 动作名跟着白名单原则走：**就是 `Session` 的公开方法名**，所以叫 `set_hook_state`（曾叫 `state_put`）：
    **立即档**，`Actions` 持 `Weak<SessionState>`（路由表是进程级的，强引用会钉住结束了的会话）；
    插件作者看不到这个名。
  - 插件侧**只有一个写法**：`S.state["k"] = v` —— 工具那边调用结束整份交回，事件那边 handler 返回时宿主
    比对快照、变了就发一次 `set_hook_state` 动作。**`S.state_put(…)` 已删**（用户：`S.state.get` 与
    `S.state_put` 并存很别扭；状态就是 dict，改了就记住）。
  - **不改 `EventHookFn` 返回类型**（曾以为必须改）：状态归插件自己写/自己读，不需要事件回调带回来。
  - py 插件身份 = 模块级 `PLUGIN_NAME`（缺省**文件主干**）→ 清单 `tools[].owner` + 事件里 `S.state` 是哪一份；
    事件帧带 `ctx["hooks"]`（**只有**插件级状态；工具状态不再下发 —— 曾在 `S.tool_state` 里
    保留旧的 `ctx["state"]` 视角，2026-11-29 删：没有消费者、且工具调用里本来就是空的）。
  - 落盘：`custom{tool:<owner>}` 的 `data = {"tools": …, "hooks": …}`（两键可只有其一，`hooks` 是保留键）。

## 4. Files API：文档支持（2026-11-24 已落地）


背景：DeepSeek Files API 现在收非图片——`text_recognition` / `rich_layout_recognition` 解析 pdf/doc/ppt；
`user_data` 收纯文本与 xlsx/xls/epub/mobi（服务端转 md）。下面形状已实施（当时 527 lib 测试全绿，现在 533）。

- **上传件前缀统一 `file-`**（原 `img-`）：本地副本与上传名一起改；`sync_files` **永久**同时认 `img-`
  （服务端老件的名字改不了），本地老副本在打开会话时就地改名。
- **不加 `StoreType::Text`**：一个 `Blob { data, ext }` 够 —— `store()` 只看字节，文本与二进制没有分叉，
  唯一区别是扩展名。ext **由调用方给**（+白名单，其余 `.bin`），`image_ext(mime)` 退回图片生产者内部用；
  「同内容同后缀」这条前提放松成「同一类源文件同后缀」。
- **`Attachment::{Image, File, Canvas}`**（拆掉 `Model`）：`dim` 只归 `Image`；`File` 自带 `purpose`
  （工具算：扩展名 + 注入的 `[files] purpose`）。`Attachment` 不序列化/不落盘/不进事件 → 拆变体零迁移；
  **三种工具都能交图**：内置工具直接造 `Attachment`，`*.sh` 插件与 Python 工具走头区 `image`
  （`Attachment::images_from_headers` 一处解析）。文档（PDF 等）目前只有内置 `read` 能交。
- **`Delivered::File` → `Delivered::Uploaded`**（`Inline` 不动）：两者是一对（引用云端件 / 内联字节）；
  改完后 "file" 不再同时指「本地文件」「云端件」「协议块类型」三层。
- **缓存键 = `<本地副本主干>#<purpose>`**（`Session.files`）：同一份 pdf 换了 `[files] purpose`
  **不能**复用旧 `file_id`（那份解析结果里没有图）；`sync_files` 从服务端回的 `purpose` 把那一截补回来
  （缺字段的老件 / 图片当 `user_data`）。上传名本身**不带** purpose。
- 三张表只有一份：`config::{doc_kind, mime_of_ext, is_image_ext}` —— `read` 与 `pie files upload` 共用；
  表单字段顺序靠 `llm::upload_fields` 这个纯函数保证（`reqwest` 的 `Form` 不暴露 parts，测不了顺序）。
- **`[files]` 聚合**（原顶层 `files_api` / `files_ttl_days` 迁进来）：`api` / `purpose` / `ttl_days` /
  `image_ttl_days`（`Option`，缺省跟 `ttl_days`）/ `image_fallback`。**没有 `documents` 布尔** —— 关就用
  `purpose = "off"`（两层枚举：配置层 `DocPurpose` 含 `Off`，协议层 `llm::Purpose` 不含，单向 `from_doc`
  → "给服务端发 off" 构造不出来）。**`vision` 已移除**（2026-11-29）：图送不送只看
  `files.api` / `image_fallback`（两者都 false = 完全不送图）。
  ⚠ 这两个开关只管**投递**，不管副本：图 / 文档每次都会先落一份会话副本（`<会话>/files/`），
  关掉它们只是「不让模型看到」，会话里的原件仍在（删会话才回收）。
  老键靠 `migrate_legacy_files` 在**反序列化前改 raw TOML** 搬进去（serde 会静默忽略未知顶层键，
  不搬就等于丢掉用户配的值），`save()` 一次就只剩新形状。
  **`image_fallback` 默认 `false` 是行为变化**：以前"没 API 就内联 base64"，现在默认宁可不送图
  （base64 会永久留在历史里每轮重发）。
- **文档落本地副本**（与图统一：副本进**会话目录**的 `files/`，与图同一套 `store` / `sync` 逻辑；
  `pie files` 那套只管云端）；**TTL 默认 30**，
  `ttl_days = 0` 才是永久（文档重传要**重新按页计费**，所以能设 0 但不默认 0）。
- 文档上传：**没有单独的超时**（2026-11-29 统一）：`timeout_seconds`（默认 3600s）就是静默期口径，
  建连 / 发完 body 等响应头 / 逐块读 body 各自用它。`Timeout` / `504` **不重试**（只有
  `408/429/503` 重试，见 `upload_retry`）。
- **实测（2026-11-29，真端点）**：
  - 文档放 **tool** 消息 → 400：`the following file_ids were uploaded for OCR and cannot be used as images`
    （`user_data` 文本文件则是 `You have uploaded an unsupported image…`）→ **文档只能放 user 消息**；
    已验证可行：tool 消息只放文本 + 紧随其后一条 user 消息带 `[{text},{file,file_id}]`；
  - **每请求最多 20 个文档块**（`Too many documents: max 20 file parts per request, got 21`，
    重复引用同一 `file_id` 也计数；**图片不计**：21 张图 tool / user 消息都 200）；
  - `expires_after` 确实生效（`pie files upload` 回来 `expires_at` = 上传时间 + 30 天）；
  - `GET /models` 现在还带 `input_modalities` / `context_window` / `max_output_tokens` /
    `effort.supported_levels`；text-only 模型（`deepseek-v4-pro`）收到图**不报错**，只是 +5 token 占位。
- `read` 嗅探顺序写死：图片魔数 → 文档（`%PDF-` 魔数 + 扩展名；zip 家族 docx/xlsx/pptx/epub **只认扩展名**，
  不为它引 zip crate）→ UTF-8 文本 → 二进制兜底；文档与图片同档：**不注册 `ReadSnapshots`**（那是 `edit` 的前提）。
- **只做现在读不了的**：pdf/doc/docx/ppt/pptx → `text_recognition`|`rich_layout_recognition`；
  xlsx/xls/epub/mobi → `user_data`（服务端转 md）。**不做** txt/md/csv/json/代码（`read` 直读全文 + 行号分页
  + 快照更值，走 Files API 纯亏）。
- **20 文档/请求暂时不挡**：它是**每次请求**的限制，而请求体带全部历史 → 历史里第 21 个块起每轮 400；
  轮次级/会话级压缩能把块折掉（工具级压缩跳过 `Content::Parts`）。用户拍板"暂时不做"，**连识别 400
  文案的提示也没加**（没见过真实错误文案）。
- 头区（文档）：`file` / `mime` / `size` / `purpose`；`Content::text()` 的 `[图片]` 改 `[附件]`；
  `downgrade_file_blocks` 的占位文案改「附件已失效」、`ImageEntry` 改名 `FileEntry`（它现在也装文档）。

**未实测（上线前留意）**：① tool 消息能否挂**文档** `file` 块 —— 文档只给了 user 消息的例子，现在按
与图片同一条路（tool 消息的 content parts）实现，撞了一行就退到另推 user 消息；② 服务端的 400 文案
（20 文档 / purpose 顺序）没见过原文，所以除 `is_stale_file_error` 外没加识别，也没做「数历史里的块」
那道预检。

## 5. 删掉的与原因


| 删 | 原因 |
|---|---|
| **`Batch` / `Sample` / `Stats` / `ProgressBar` / `ProgressState` / `ErrorPolicy` / `Source`/`Json` / `iter` / `ok` / `Collected` / `FromBatch` / `resume`**（2026-12-11） | “批处理”是 tokio / asyncio 的事，写成库 API 就得自己再实现并发窗口 / 背压 / 续跑 / 进度 / 失败策略，还得在两边各写一份（`_batch.py` 漂移过一次）。净增量只有“续跑 + 落盘 + 笔口径”，而这十几个在调用方是一共 ~40 行。**留下的只有句柄**：`fork(Inherit, Name)` / `ephemeral()` |
| **`Pie::spawn` / `pie.Batch` / `pie.Sample` / `pie.Stats` / `pie.ProgressBar` / 去重器（`Exact`/`Simhash`/`Minhash`）**（同日） | `spawn` 就是 `batch(..).sessions()` 的别名；去重器唯一消费者是 `Batch::dedup`（`src/dedup.rs` 630 行随之删掉）。Python 扇出的标准写法改看 `bindings/python/examples/fanout.py` |
| `Spawn` / `Ctx` | 与 `Pie` 是同一件事的第二种写法；`Ctx` 只是 `Pie` 的包装 |
| `Batch::inherit(Inherit)` | 批上当时只留无参 `.inherit()` + `.brief(text)`（整个 `Batch` 后来也删了） |
| `ChatRequest` | 与“句柄旋钮”有 4 个字段重复；payload 归参数、旋钮归值类型 |
| `Llm` 句柄（与 `LlmOptions`） | 2026-11-29 用户拍板：“无状态调用就是一个方法”。现在就是 `Pie::llm(prompt, LlmOptions)`；`Llm::text/chat/complete` 收成 `llm` 的返回值、`json`/`choose`/`judge` 成 `Pie` 的方法；`yes` 直接删（零消费者） |
| `tape` / `recording` / `Cache` / `Hits` | 同一个拍板：回放/缓存两套设施与请求路径上的中间层（`ChatIntercept` / `ModelCall`）一并删 —— 指纹（`tape_key`）随之消失。代价：测试不再能“录一次回放”，改用按顺序回话的假端点（`seq_endpoint`，只在 `crates/core/src/pie.rs` 的测试里） |
| `Chat::{until, json}` / `Verdict` / `IntoUntil` | `then` 自己就能判停（`None` = 本段结束），不需要第二套判据词表；“每回合要 JSON”的需求极窄，删掉后要用就传 `RequestOptions`（低层） |
| `BadLine` | 与 `ErrorPolicy` 是同一条轴（“遇到坏的怎么办”），合并 |
| `pie.batch`（全局函数） | 纯别名 + 一次 Rust→Python→Rust 往返；后来连 `p.batch` 也删了（见上） |
| `Budget`（核心消费） | 只被绑定用来做两个预检/转发，核心库不再读它 |
| `Agent`（类型别名） | 1.5.0 已把 `Agent` 并进 `Pie`，别名是历史残留 |
| `pie::Item` / `ChildOutcome` | 合并成 `Sample`；`Sample` 本身也于 2026-12-11 删了（扇出归调用方） |

## 6. 待办 / 验收 / 候选 / 开发环境 / 铁律


### 验收（脚手架已就位）

1. **真实 `seeds.jsonl` 端到端**：`examples/scenes_workflow.py`（阶段1 `p.chat(..).then(..)` 收敛 →
   `p.brief()` → 逐个 `p.fork(Inherit::Brief, Name::Id(scene_id))` + `asyncio.gather`，边跑边
   `Ledger.upsert` → 纯代码收口）。
   2026-11-22：例子已改到最新接口、种子已备（`examples/seeds.jsonl` 15 条，agent 任务场景）
   ——**等用户真跑一次**（只需 key；会真花钱：扩充 6 轮 + 每个场景一条子任务）。
   2026-12-11：扇出那段已重写成 asyncio（`fork` + `gather` + `Semaphore` + 自己画的一行进度）。

2. ~~`python/pie/_batch.py`（657 行）＝ Rust `Batch` 的 Python 重写~~ —— **已拍板：两边一起删**
   （2026-12-11）。理由：回调桥回 Rust（`into_future` + `TaskLocals`）能跑，但“两份实现必然漂”，
   而真正值钱的三样（续跑 / 落盘 / 子会话身份）在调用方也就 40 行。

### 候选（用户点过名，未排期）

2. **`Reply::Ask`：插件可以向用户提问**（不只否决）
   - 现状：`EventHookFn = Fn(&Event, &Value) -> Result<(), String>` 只能 `Err(理由)` 否决；
     TUI **没有** confirm/modal 设施（要新建弹窗）——这是它贵在的地方。
   - 要定的：另一档返回（`Ask { prompt, options }`）→ `EventBus::ask` 的返回值从 `Vec<String>`
     变成带决策的结果；TUI block 等用户选；**非 TUI（CLI / 绑定）的默认策略**（fail-open / fail-closed）。
   - 规模：中（事件回调签名 + TUI 弹窗 + 回话通道）。

### 开发环境（踩过一次）

- `bindings/python/.venv` 会消失（本机现在就是重建的），重建设：
  `python3 -m venv .venv && .venv/bin/pip install maturin pytest pytest-xdist && .venv/bin/maturin develop -j 16 --release`
  （`maturin develop` 顺带把 `python/pie/_pie_rs.abi3.so` 刷新；pyplugin 的 `host_python()` 优先用它）。
- 打 wheel（产物在 `target/wheels/`）：
  `maturin build -j 16 --release --out target/wheels` +
  `maturin build -j 16 --release --zig --target x86_64-unknown-linux-gnu --compatibility manylinux2014 --out target/wheels`
  （需 `SSL_CERT_FILE=… bundle.pem` + `CARGO_HTTP_PROXY="$https_proxy"`）。
- `docs/` 与 `MEMORY.md` 在 `.gitignore` 里（**不跟着提交**）。
- **测试里别拿相对路径当会话目录**：`Session::new(.., Some(Path::new("x.jsonl")))` 会在**跑测试的 cwd**
  （仓库根）建出 `x.jsonl/session.jsonl` —— `act` / `hookstem` / `queue` / `veto.jsonl` 那四个垃圾目录
  就是这么被误提交进 git 的（2026-11-24 已 `git rm -r --cached` 清掉；4 处改成 `fixture.dir.join("session")`，
  跑完全量测试确认不再生成）。任何要落盘的路径都走 `Fixture` / `tmp` 的临时目录。

### 铁律

- **绝对不许 push**（2026-11-22 用户强调）：本仓 `origin` = github.com/luxrck/pie，本地提交/tag 都不外发；
  只有用户当次明确说「push」才推他指定的那一个引用。远端只能 `ls-remote` / `remote -v`。
- **不许跑会真上传 / 真花钱的测试**（2026-11-24 用户强调：「可以写这种测试，但绝对不准跑」）：
  Files API 上传（尤其文档，上传即按页计费）只能写不能执行 —— 测试一律离线（在 `read` 侧断言
  `Attachment`，或 `files.api = false` 走不到上传），**没有任何用例碰网络**。

### 明确 hold / 不做

- `note` 工具（结构化经验板）：hold；"跨 agent 广播经验"一并 hold。
- Python 侧 `Pie.on(..)` 事件订阅、`Pie.stream(on)`、`Pie.save/compact/clear/summary`：暂不做。
- SDK 侧插件加载（`web_search` 只有 CLI 装得上）：不做。
- `Session` 私有化：不做（保持 pub）。

### 行为约定（别当 bug 报）

- **SDK 的 `chat()` 不自动落盘**（2026-11-22 定位）：要显式 `p.save()`（核心库 `Pie::save`，绑定已补）；
  `persist(id)` 只给目录不写文件；子任务那边 `run_child` 自己调 `probe.save()`，所以子会话有文件。
- **子会话默认跟随父的工具集**（`fork(..)` 不设 `.tools(..)` 就跟随）：拿它写数据/合成文本时要
  `.tools(pie.Registry())`（空表 = 零工具），否则模型会去 `ls`/`read` 整个仓库（实测一条 35 次 bash）。
- **`timeout_seconds` 只有一个口径：静默期**（2026-11-22 统一）。流式 = 两个数据块之间（`stream.next()`
  一块一计时）；非流式 = `send_json` 用 `bytes_stream()` 逐块读 body、每块重置。**判据：只要还在进
  字节就不算超时**（分批推的 reasoning / 正文增量都算重置点）。**排队（spawn 等并发槽）、工具执行、重试退避、别的回合都不算**；
  计时器在请求**第一次被 poll**（= 真发出去）时才创建。重试是**每次尝试各自计时**（`max_retries=5`
  最坏 ≈ 6 分钟）。**例外（未实施）**：文档上传服务端「解析完才回响应、中途零字节」→ 要 `max(它, 300)`
  且 `Timeout`/`504` 不重试，见 §4「Files API：文档支持」。
- **SDK 默认 `stream = true`**（2026-11-22 用户定；`Inner.stream`）。`Pie::chat` 走流式
  → `timeout_seconds` 按“等不到数据”计，每块重置；要回非流式 `p.stream(false)`（Python 已绑 `p.stream(False)`）。
  **`Pie::llm` 那条路（`llm/json/choose`、`brief()`、`judge()`）显式 `with_stream(Some(false))`**，不受影响。
- **非流式救不了“服务端算完才发”**：真非流式后端中途没有字节，高思考/长输出照样撞满；这就是默认开流式
  的原因。撞了又被 `on_error="keep"` 静默丢掉 → “看起来没结果”。
- **Files API（`upload_file` / `list_files` / `delete_file`）也走 `send`/`send_json`**（2026-11-22 补）：
  以前是裸 `send()`，连接死了永远挂着。全文件只剩 `send()` 里一处 `req.send()`。
- `Pie.chat` 的报错一律是 `PieError`（`LlmError` 的类型与 `.status` 在绑定层被抹掉了）；
  只有 `LlmClient.complete` / `llm()` 那条路拿得到 `LlmError`。

## 7. 观测（日志 / 进度 / tracing）


**两个出口，按“能不能被撤回”分**（2026-12-11 定）：

| | 走什么 | 例子 | 没前端时 |
| --- | --- | --- | --- |
| **一行文本**（通知/诊断）| `tracing`，包装在 `crate::notice` | `notice::warn`（`pie::notice`，info）/ `notice::debug`（`pie::debug`，默认关） | 应用装的 subscriber 决定（CLI → stderr，TUI → 消息流，不装 → 什么都不出） |
| **叙事**（会就地刷新 / 会撤销 / 是增量） | `crate::ui` | `ui::progress(key, Option<&str>)` / `ui::retry` / `ui::stream` → 同一个 sink 上的 `ui::Msg::Notice` | 没装 sink 就丢掉（CLI / TUI 自己装） |

- **`Chat` 一个字节的 UI 都不写**（2026-12-11）：没有进度行、没有 spinner、没有工具状态区 ——
  轮次 / 耗时 / 步数在 `ChatOutcome`（`texts` / `steps`），要看“现在在干什么”就订阅事件
  （`Session::on("tool_call" / "tool_result")` 或 `TurnEvent` 流，TUI 就是这么画消息流的）。
  想给 CLI 加一行“正在干什么”，那是前端自己的事，不要塞回 `Chat`。
- **叙事（进度 / 流式 / 重试）只由工具层发**：`exec` 的进度与 `stream`、`llm` 的重试帧
  （`ui::progress` / `ui::stream` / `ui::retry`）—— **只有装了 sink 的前端能看见**，
  没装就**丢掉**：库不往调用方的终端上画东西。
  - CLI：`main.rs::init_progress_sink` 自己装一个（tty 上 `\r\x1b[K` 就地刷新、重定向一行一条）；
  - TUI：自己的事件循环装一个（画进 alternate screen）；
  - **Python SDK：什么都不装** —— 要进度条就用 `rich` 自己画（所以 `pie.suspend_progress`
    2026-12-11 也删了：它只是为了关掉库自己画的那行，现在没得关）。
- **库只发事件，装 subscriber 是应用的事**：CLI 里 `main::init_tracing` 默认只放 `pie::notice`
  并只输出正文；`PIE_LOG=pie::spawn=debug pie "…"` 换成带 target/级别的调试形态（通知那句
  仍然保留，由 `notice::env_filter_spec` 拼）。TUI 自己装一个只接 `pie::notice` 的 layer。
  Python 绑定在模块初始化时装同款，所以 `notice::warn` 那类句子看得到（`Chat` 自己已经不发任何东西）。
  写事件测试走 `crate::test_trace`（全局 subscriber 一个进程只能装一次；thread-local 的
  `set_default` 会被“callsite interest 已被缓存成 never”坑掉）。

## 8. 已知 bug（未修）


- **`Pie::fork` 的子会话 key 只有毫秒精度**（`Name::Auto` → `fork-<unix_ms>-<序号>`）：同一毫秒里派生的兄弟
  靠序号区分（已不再撞目录）；自己给 `Name::Id(..)` 的话重名**直接报错**（不悄悄覆盖）。

## 9. 已知取舍（别再当 bug 报）


- 压缩过的会话 `-r` 后 repl tab **只剩图片、没有代码格**（代码文本随 `tool_calls` 被压掉）。
- 压缩**默认关**（不写 `[compaction]` 就完全不压；`[compaction] auto = false` 则是有配置但不自动触发，
  上下文只增不减）：不压时到输入预算（≈774k）会撞服务端上限，只能手动 `/compact` 或开新会话。
