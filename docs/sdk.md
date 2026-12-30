# SDK（`Pie` / `Chat`）—— API 面与决策

> 2026-11-29 合并：原 `docs/sdk-design.md`（2026-11-24 的 API 面设计，已删）+ 另一台设备上的项目记忆
> `mem.md`（2026-11-19 ~ 11-24 的架构决策与踩坑，已删）。
> **同日删掉 `Llm` 句柄与 tape/cache**（见 §5）：无状态调用现在是 `Pie::llm(prompt, LlmOptions)`。
> **2026-12-11 删掉 `Batch` / `Sample` / `Stats` / `spawn` / 去重器**（见 §5）：扇出归调用方（tokio / asyncio）。
> **红线与当前状态**见 `MEMORY.md`；历史见 `docs/CHANGELOG.md`；Python 侧见
> `docs/python-bindings.md`；用法示例见 `README.md` / `examples/`。

## 0. 如何选入口

一个 `Pie` 独占一条会话。运行中要取消、投递后续消息或订阅事件，可以在启动前取出对应句柄。

| 目的 | 入口 |
| --- | --- |
| 执行一轮并检查状态和上下文 | `pie.turn(input, max_steps, parallel_tools, options).await?` |
| 获取一句任务的答案 | `pie.run(task).await?` |
| 编排多轮 | `pie.chat(prompt).then(policy).max_turns(4).await?` |
| 单次请求，不写会话历史 | `pie.llm(prompt, options).await?`、`json`、`choose`、`judge` |
| 并行任务 | 为每条任务创建独立的 `ephemeral()` 或 `fork(..)`，由调用方调度 |

## 1. API 面

### 1. 创建与配置

```rust
use pie::{Attach, Pie};
use std::path::Path;

let mut pie = Pie::open(Path::new("."), Attach::Latest)?;
pie.model("deepseek-flash");
pie.reasoning_effort("high");
pie.tools("read,bash");
let answer = pie.run("概括项目结构").await?;
pie.save()?;
```

- `Pie::open(dir, attach)` 从目标目录发现工作区，同时加载配置并确定数据根。`Pie::new(config, storage)?` 创建暂存会话，首次 `save()` 时转为持久会话。`attach` 沿用传入的数据根。
- `Attach::New` 创建新会话，`Latest` 选择当前工作区最近的会话，`Id(name)` 与 `Dir(path)` 分别按名字和路径定位。
- `Attach::Resume(path)` 沿用调用者的工作目录。`Attach::Saved(path)` 优先恢复日志中的工作目录，目录失效时沿用调用者的目录。两者都要求日志存在。
- 已备好客户端和工具的宿主通过 `attach.open(&config, &storage, client, registry)` 打开会话。直接构造新实例时用 `Pie::build(&config, &storage, dir, client, registry)`，`None` 表示暂存，`Some(path)` 指定新会话的目录。
- `pie.cwd(dir, SystemSync::Full)` 重读项目提示词。`SystemSync::Runtime` 保留项目规则，只在下一轮更新运行时目录，适合 TUI 的 `/cd`。
- `model`、`reasoning_effort`、`tools` 都原地修改。当前值从 `pie.config` 读取。用 `pie.llm.models().await?` 查询模型，用 `pie.llm.balance().await?` 查询余额。当前模型支持的档位由 `pie.reasoning_efforts()` 给出。
- `pie.tools(spec)` 更换整个工具集，`pie.tool(name)` 取得绑定当前会话的单个工具。
- `pie.session.context().clone()` 保留只读快照。用 `pie.session.context().needs_reply()` 判断是否还有待回复的输入，用 `pie.session.history()` 读取完整转录。
- `pie.session.context().system()` 返回可选的系统消息，`sections()` 返回分节。当前窗口占用读 `pie.session.usage.prompt_tokens`，`commands::status(&pie)` 生成状态文本。

### 指定数据目录

`Config` 管理模型、工具和提示词等配置。`Storage` 管理数据根与文件读写。应用启动时可以用 `let (config, storage) = Config::load(None, None)?;` 按 CLI 规则发现两者。两个参数分别指定配置路径和工作区。

```rust
use pie::{Attach, Config, Pie, Storage};
use std::path::Path;

let storage = Storage::at("/tmp/pie-data");
let config = Config::load_in(&storage)?;
let pie = Pie::new(config, storage)?.attach(Path::new("."), Attach::New)?;
assert_eq!(pie.ctx().storage, pie.storage);
```

`Storage::at_split(scope, global)` 分开指定项目根下的数据目录与全局数据目录。`Config::load_in` 依次读取全局配置和项目覆盖层。调用 `pie.config.save(&pie.storage)?` 写回配置。工具和扩展直接用 `ctx.storage`，切换工作目录不会搬动会话。

**直接调用工具**

Rust SDK 用 `pie.tool("read")` 取得句柄，再调用 `handle.call(args).await`。工具或扩展需要嵌套调用时用 `ctx.call("read", args).await`。这两条路径都发布只读的工具事件，嵌套事件用 `parent_call_id` 关联上层调用。

底层的 `Registry::dispatch` 统一补齐参数并调用工具。手动创建句柄时在 `Arc<Registry>` 上调用 `handle`。读取工作目录用 `pie.config.effective_cwd()`，获取收件箱用 `pie.inbox.clone()`。

**改写工具调用**

```rust
let _sub = pie.on("tool/requested", |event, _ctx| {
    if event.data["name"] == "bash" {
        event.data["arguments"] = serde_json::json!({"command": "ls"});
    }
    Ok(())
})?;
```

回调按注册顺序执行。`ctx.session` 提供会话快照，`ctx.submit(Op)` 提交操作。可写字段、否决、
临时消息与回执见[事件与操作](events.md)。

### 2. `Chat`（8 个方法，`IntoFuture`）

```rust
pub fn chat(mut self, prompt: impl Into<Prompt>) -> Self;   // 一步：一批现成消息（入队即校验）
pub fn then<F, Fut>(mut self, f: F) -> Self                 // 一段策略：返回 Some 继续 / None 结束这一段
where
    F: Fn(&Pie, Round) -> Fut + Send + 'a,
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

- `then` 的闭包拿到 `(&Pie, Round)`，**能跑工具/模型**（观测、判分、扮演用户都写在这一个闭包里）；
  Python 侧的回调还可以是 `async def`（协程会被 await 完再取返回值）—— 这就是"user_agent + 自动续跑"
  的写法（见 `examples/goal_driver.py`）；
  返回 `Some(下一句)` → 注入一条 user 消息再跑一个回合 → **再问这个闭包**；返回 `None` → 这一段结束，
  走队列里的下一步；
- 想“这段只跑一次”：`if r.stage_index > 0 { None } else { Some(..) }`；
- Rust 闭包同步读取 `&Pie`。若返回的 future 需要调用模型，先在闭包中取 `let helper = pie.ephemeral();`，再把 helper 移入 `async move`。

`Chat<'a>` 在构造和执行期间独占借用 `&'a mut Pie`，等待完成或丢弃后释放。保留 `on_turn`，因为回调还提供阶段索引和这一轮新增的消息，普通完成事件只提供运行结果。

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
| 从整段历史派生独立对话 | `p.fork(Inherit::Forked, Name::Chat)` |
| 从指定助手回复派生独立对话 | `p.fork(Inherit::Through(index), Name::Chat)` |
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
    let mut child = p.fork(pie::Inherit::Brief(&brief), pie::Name::Id(&s.id))?;
    let sem = sem.clone();
    set.spawn(async move {
        let _slot = sem.acquire().await;
        let out = child.chat(format!("为场景 {} 合成 3 条 task", s.id)).await?;
        Ok::<_, pie::Error>((s.id, out.text, child.session.dir()))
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
pub enum Inherit<'a> { None, Brief(&'a Brief), Forked, Through(usize) }  // `Pie::fork(..)` 的上下文策略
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

### 6. 单轮执行

CLI、TUI、Server、Dive 和 Python 都使用 [Pie::turn](../crates/core/src/pie.rs)。Python 的 `Session.turn` 和 `await Session.aturn` 仍返回字符串。

```rust
use pie::{event::TurnStatus, llm::RequestOptions};

let before = pie.session.context().clone();
let output = pie.turn("检查改动", Some(8), None, RequestOptions::default()).await?;
if output.status == TurnStatus::Completed {
    println!("{}", output.answer);
}
let after = output.context;
```

输入支持字符串、`Vec<Message>` 和 `TurnInput`。带附件用 `TurnInput::User(text, files)`，排队用 `TurnInput::Queued(item)`，续跑用 `TurnInput::Retry`。重试沿用已有提问，并按调用 ID 补齐未写回的工具结果。

`TurnOutput.status` 区分正常完成、取消与步数上限。请求失败返回 `Err`，已开始的回合仍报告 `turn/completed`。`steps` 统计已启动的逻辑模型步骤，`usage` 为本轮最后一次成功的用量。恢复工具批次消耗循环预算，不增加 `steps`。

## 2. 执行与保存

- 使用 `pie.on(pattern, callback)` 并保留返回的订阅。启动前可取 `pie.cancel.clone()`、`pie.follow_up.clone()` 和 `pie.bus.clone()`，避免在回调里重新锁定会话。
- `pie.session` 维护文件游标、租约和 [V4 日志](session-state.md)。普通会话逐条追加消息，在回合收尾时提交状态。暂存会话的日志在首次保存时写入。
- Rust SDK 和 Python 调用相同的多轮调度和单轮逻辑。子会话继承创建时的配置和工具，各自维护历史。父取消会传给运行中的子会话，子取消不会影响父或兄弟。

## 3. 会话与派生

- `Name::Chat` 在会话根目录创建独立对话，沿用来源会话的模型和工作目录，复制所选历史及附件。取消或删除来源会话不会影响新对话。
- `Inherit::Through(index)` 按 `session/history` 中的可见消息从零计数，包含选中的助手回复。隐藏消息不占索引。位置无效时不会创建目录或发布派生事件。
- `pie.fork(Inherit::Forked, Name::Auto)` 在创建持久子目录前先提交并固定父日志位置。具名子会话使用 `Name::Id("writer")`，重名时报错。
- `pie.ephemeral()` 创建独立的空上下文。临时更换工具可以先派生再调用 `tools`，避免改变原会话。
- `pie.session.usage` 保存本会话最近一次普通回复或上下文测量的用量。子会话各自维护用量，无状态调用直接读取 `Completion.usage`。压缩后若测量失败，窗口占用为空，直到下次模型上报。
- `ChatOutcome.steps` 为各轮逻辑步骤之和。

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
- 扩展状态用 `ctx.extension_state(owner)` 和 `ctx.set_extension_state(owner, data)` 读写。
  V4 会话仍用 `session/state` 下的 `data.tools` 和 `data.hooks` 分开保存工具与扩展状态。

## 4. 附件与 Files API

`Message::user` 接受纯文本或有序的 `Vec<ContentPart>`。内容可以交错，文件名可以重复。调用方需要编号时自行添加文字。

```rust
use pie_core::llm::{Attachment, ContentPart, Message};

let msg = Message::user(vec![
    ContentPart::Text("原图".into()),
    ContentPart::Attachment(Attachment::from("before.png")?),
    ContentPart::Text("修改稿".into()),
    ContentPart::Attachment(Attachment::from("after.png")?),
    ContentPart::Text("比较两张图".into()),
]);
```

`Pie::turn` 接收 `vec![msg]` 时会保存会话副本。直接调用 `LlmClient::complete` 时由调用方保证文件可读。`Message::to_api()` 只生成请求骨架，本地附件在 `complete` 内转换。外部 JSON 中的 `file`、`image_url` 和供应商扩展可以透传，`type: "attachment"` 不能授权读取本机路径。Python 的 `list_models()` 和 `fetch_balance()` 保留原签名，Python JSON 消息沿用上述限制。`messages` 和 `history` 保留会话相对引用，`api_messages` 仅返回带占位文本的请求骨架，读取属性不会触发上传。

### 传输规则

| 类型 | 开启 `files.api` | 关闭或上传失败 |
| --- | --- | --- |
| 图片 | `user_data` | `image_fallback = true` 且单张不超过 8 MiB 时内联 |
| 文本、代码、CSV、Markdown、JSON | `user_data`，文件块前带原名 | UTF-8 内联，保留原名 |
| PDF、Word、PowerPoint | 保存提交时的 `text_recognition` 或 `rich_layout_recognition` | 无法内联 |
| Excel、EPUB、MOBI | `user_data` | 无法内联 |

默认关闭自动上传，开启图片内联。文本单件最多 256 KiB，拒绝 NUL 和无效 UTF-8。工作区引用只传相对路径，`read` 仍直接读取项目文本。`files.purpose = "off"` 关闭文档投递，包括旧会话的自动重传。文档解析可能收费，解析请求超时或返回 504 时不自动重试。

`ToolOutput.attachments` 参与模型投递，`previews` 仅供显示。插件可通过 `header.attachments` 声明图片或文档。每条工具结果保留自己的预览，整批结束后用一条合成的 user 消息投递，避免把文档放进 tool 消息。REPL 关闭 `send_images` 后只生成预览。

### 客户端与恢复

- Rust 通过 `client.models()` 取得模型元数据，`client.balance()` 查询余额。`client.files.upload(&file)`、`list(purpose)` 和 `delete(id)` 操作远端文件。`upload_bytes` 允许指定文件名、MIME、用途和有效期，供 `pie files upload` 使用。显式上传不会写入会话。
- 上传缓存归客户端所有，克隆共享。同内容、同用途的并发上传合并。首次使用时尝试从 `GET /files` 恢复有效的 `file-` 和 `img-` 记录。删除成功后清除相应缓存。`ttl_days` 默认为 30，0 表示不设置过期时间，`image_ttl_days` 默认沿用它。
- 请求最多带 20 个文档块，重复引用也计数。上传前优先省略最早的历史文档。当前用户明确提交的文件无法送达时返回错误，历史或工具附件不可用时保留缺失提示。
- 遇到失效 ID 时仅恢复对应文件。错误未指明 ID 时先核对远端清单。请求内容改变后才额外重试一次。所有替换只作用于本次请求，[会话记录](session-state.md)保留原引用。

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
- **测试里别拿相对路径当会话目录**：`Pie::build(&config, &storage, Some(Path::new("x.jsonl")), client, tools)` 会在**跑测试的 cwd**
  （仓库根）建出 `x.jsonl/session.jsonl` —— `act` / `hookstem` / `queue` / `veto.jsonl` 那四个垃圾目录
  就是这么被误提交进 git 的（2026-11-24 已 `git rm -r --cached` 清掉；4 处改成 `fixture.dir.join("session")`，
  跑完全量测试确认不再生成）。任何要落盘的路径都走 `Fixture` / `tmp` 的临时目录。

### 铁律

- **绝对不许 push**（2026-11-22 用户强调）：本仓 `origin` = github.com/luxrck/pie，本地提交/tag 都不外发；
  只有用户当次明确说「push」才推他指定的那一个引用。远端只能 `ls-remote` / `remote -v`。
- **不许跑会真上传 / 真花钱的测试**（2026-11-24 用户强调：「可以写这种测试，但绝对不准跑」）：
  Files API 测试仅使用本机模拟端点或禁用上传，禁止连接真实服务上传或触发计费。

### 明确 hold / 不做

- `note` 工具（结构化经验板）：hold；"跨 agent 广播经验"一并 hold。
- Python 侧 `Pie.on(..)` 事件订阅、`Pie.stream(on)`、`Pie.save/compact/clear/summary`：暂不做。
- SDK 侧插件加载（`web_search` 只有 CLI 装得上）：不做。
- `Session` 私有化：不做（保持 pub）。

### 行为约定（别当 bug 报）

- 持久会话在运行时自动追加消息。暂存会话要保留到下次启动，需要调用 `p.save()`。
- **子会话默认跟随父的工具集**（`fork(..)` 不设 `.tools(..)` 就跟随）：拿它写数据/合成文本时要
  `.tools(pie.Registry())`（空表 = 零工具），否则模型会去 `ls`/`read` 整个仓库（实测一条 35 次 bash）。
- **`timeout_seconds` 只有一个口径：静默期**（2026-11-22 统一）。流式 = 两个数据块之间（`stream.next()`
  一块一计时）；非流式 = `send_json` 用 `bytes_stream()` 逐块读 body、每块重置。**判据：只要还在进
  字节就不算超时**（分批推的 reasoning / 正文增量都算重置点）。**排队（spawn 等并发槽）、工具执行、重试退避、别的回合都不算**；
  计时器在请求**第一次被 poll**（= 真发出去）时才创建。重试是**每次尝试各自计时**（`max_retries=5`
  最坏 ≈ 6 分钟）。文档解析同样使用静默期超时，超时和 504 不重试。
- **SDK 默认 `stream = true`**。`Pie::chat` 走流式
  → `timeout_seconds` 按“等不到数据”计，每块重置；要回非流式 `p.stream(false)`（Python 已绑 `p.stream(False)`）。
  **`Pie::llm` 那条路（`llm/json/choose`、`brief()`、`judge()`）显式 `with_stream(Some(false))`**，不受影响。
- **非流式救不了“服务端算完才发”**：真非流式后端中途没有字节，高思考/长输出照样撞满；这就是默认开流式
  的原因。撞了又被 `on_error="keep"` 静默丢掉 → “看起来没结果”。
- **Files API（`client.files.upload` / `list` / `delete`）也走 `send`/`send_json`**（2026-11-22 补）：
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
  各轮答案和步骤数在 `ChatOutcome`（`texts` / `steps`），耗时在 `turn/completed`，要看“现在在干什么”就订阅事件
  （`Pie::on("tool/*", ...)`，每个调用按 `call_id` 关联）。
  想给 CLI 加一行“正在干什么”，那是前端自己的事，不要塞回 `Chat`。
- **叙事（进度 / 流式 / 重试）只由工具层发**：`exec` 的进度与 `stream`、`llm` 的重试帧
  由前端选择如何展示。会话工具的流式输出走 `tool/delta`，独立工具仍可用 `ui::stream`。
  库不往调用方的终端上画东西。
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
- `pie.compact().await` 调用模型生成语义摘要并返回折叠的消息数。`pie.clear().await` 归档较早的消息，返回归档块总数。两者在上下文变化后都会额外请求一次模型测量用量，输出上限为 1 个 token。两者共用 `compaction.keep_last_turns`，默认保留最近一轮。
