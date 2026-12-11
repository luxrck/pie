"""端到端脚手架：种子 → 场景扩充（收敛）→ 冻经验 → 扇出合成 task → 落库

```bash
python examples/scenes_workflow.py
```

要改的都写在文件开头那几个常量里（`ROOT` / `ROUNDS` / `CONCURRENCY`）。
产物都在 `runs/scenes-v3/`：
    seeds.jsonl      种子（首次运行从 `examples/seeds.jsonl` 拷一份）
    notes.md         模型自己维护的黑板
    scenes.jsonl     场景集合
    brief.md         经验包（建议人审一眼再扇出）
    tasks.jsonl      最终产物
    .pie/sessions/   主会话（workspace = `ROOT`：会话落这儿，`MEMORY.md` / `AGENTS.md` 也只看这一层）
回看主会话：`pie -r`（或 `pie -s runs/scenes-v3/.pie/sessions/<id>`）

三步为什么这么切：
1. 扩充只有**一条对话** —— 经验靠同一段历史 + 一个可写文件长出来，一并行就没了因果链；
2. 收敛看**数据**（`scenes.jsonl` 的行数增量），不看模型自述；
3. 扇出默认**不带**父历史（`Inherit::None`）；要共享经验包就先跑 ②（`p.brief(..)`），再 `.brief(brief)`
   —— 经验是结论级的，所有子任务前缀逐字节相同 → 缓存能命中。用 `forked` 则是"复制父的原话"，贵 N 倍。

子任务**不给工具、也不开长思考**（`tools(pie.Registry())` + `reasoning_effort("none")`）：
它们只是「照着经验包写 3 条 JSON」。给了工具它们会真的去 `ls` / `read` 整个仓库（实测一条子任务能跑
35 次 bash、73 条消息）——26 条扇出能磨掉二十分钟，看着就像卡死。

进度：主链每轮一行（`⠹ 把种子扩充成场景… · Thought for 3.4s` →
`⠹ 把种子扩充成场景… · • read(seeds.jsonl)` → 完了定格成
`✓ 把种子扩充成场景… · 70.8s · 11 step(s) · 未命中（判据 0.01s）`）。

**扇出由调用方自己做**（2026-12-11 工具库删掉了 `Batch` / `spawn`）：每个场景
`p.fork(mode="none", name=<id>)` 拿一个句柄，`asyncio.gather` 扇出，`Semaphore` 限并发，
进度条就是下面 8 行 `\r`。扇出期间挂上 `pie.suspend_progress()`：子会话逐回合的
`✓ … · 3 step(s)` 收尾行会往同一个 stderr 刷，条就没法看了。
"""

import asyncio
import json
import sys
import time
from pathlib import Path

import pie

ROOT = Path("runs/scenes-v3").resolve()
ROUNDS = 2  # 扩充最多几轮
CONCURRENCY = 32  # 同时跑几条子任务

EXPAND = """\
读 {root}/seeds.jsonl、{root}/scenes.jsonl 和 {root}/notes.md。
这一轮按 notes 里的规则生成 3~5 个**新场景**，写进 {root}/scenes.jsonl（一行一个 JSON：
{{id, title, desc, entry, failure_mode, tags}}）。写之前先读已有场景，语义重复的就合并而不是新增。
最后把这一轮学到的新规则 / 新坑追加进 {root}/notes.md；确实没有值得新增的就明确写一句"已无新增"。
"""

SYNTH = """\
为场景 {id}《{title}》合成 3 条 task，每条含 {{goal, steps[], checks[], difficulty}}。
约束与反例都在 system prompt 的经验包里，照着它自检一遍。直接把 JSON 数组作为答复返回。
"""


def read_scenes() -> list[dict]:
    """现读 `scenes.jsonl`（模型是用工具写的盘，只能读完再看；空行/坏行跳过）。"""
    path = ROOT / "scenes.jsonl"
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


async def main() -> None:
    ROOT.mkdir(parents=True, exist_ok=True)
    if not (ROOT / "seeds.jsonl").exists():  # 只在第一次拷（之后以 run 目录里那份为准）
        seeds_src = Path(__file__).parent / "seeds.jsonl"
        (ROOT / "seeds.jsonl").write_text(seeds_src.read_text(encoding="utf-8"), encoding="utf-8")
    (ROOT / "notes.md").touch(exist_ok=True)

    tasks = pie.Ledger(ROOT / "tasks.jsonl", key="key")

    # 重跑幂等：场景都合成过了就直接收工（否则会为一次空扇出再花一轮扩充 + 一次蒸馏的钱）
    scenes = read_scenes()
    if scenes and all(s["id"] in tasks for s in scenes):
        print(f"场景都已合成（{len(tasks)} 条）→ 跳过扩充和扇出")
        return

    # 主会话：workspace = ROOT（会话落 `ROOT/.pie/sessions/`）。
    # 链式设定：工具集先定下来（主链要 read/edit/writ 写 scenes.jsonl；扇出那边会用空表盖掉）。
    p = pie.Pie().tools("read,edit,writ,bash").open(ROOT)

    # ① 一条对话把「种子 → 场景」推到收敛：`then` 是一段策略（返回 str 就再跑一轮，None = 收工）
    base = len(read_scenes())

    async def next_round(index: int, stage_index: int, answer: str, messages):
        if len(read_scenes()) - base >= 3 or "已无新增" in answer:
            return None
        return EXPAND.format(root=ROOT)

    out = await p.chat(EXPAND.format(root=ROOT)).then(next_round).max_turns(ROUNDS)
    p.save()  # `chat()` 不自动落盘：存一份才能回看（`pie -r` 或 `pie -s <会话目录>`）
    print(f"场景 {len(read_scenes())} 个（扩充 {len(out['texts'])} 轮）")

    # ② 冻经验（建议人审一眼再扇出 —— 经验是资产，不是每次现生成的 blackbox）
    # brief = await p.brief(3000)
    # (ROOT / "brief.md").write_text(brief, encoding="utf-8")
    # print(f"经验包 {len(brief)} 字 → {ROOT / 'brief.md'}")

    # ③ 扇出：每个场景一条子任务 —— **批处理归调用方**（`fork` 拿句柄 + `asyncio` 管并发/进度）。
    #    `Inherit::None`（`mode="none"`）= 只带自己的 prompt；要用经验包就 `mode="brief", brief=brief`。
    owner = p.reasoning_effort("none")  # 只是写 JSON，用不着长思考（high 的思考会把静默超时撞满）
    started = time.time()
    pending = [s for s in read_scenes() if s["id"] not in tasks]  # 扩充后重新读：已合成过的跳过

    sem = asyncio.Semaphore(CONCURRENCY)
    shown = 0
    lock = asyncio.Lock()

    def tick() -> None:
        """一行进度（只在 stderr 是终端时画；重定向到文件就安安静静）。"""
        if not sys.stderr.isatty():
            return
        total = max(1, len(pending))
        bar = "#" * round(20 * shown / total)
        tty = sys.stderr
        print(f"\r[{bar:<20}] {shown}/{len(pending)}", end="", file=tty, flush=True)

    async def synth(scene: dict) -> tuple[str, str | None, str]:
        nonlocal shown
        # 句柄 = `fork(name=…)`：会话落到 `<父>/children/<id>/`（名字即身份，重名会报错）
        child = owner.fork(mode="none", name=scene["id"]).tools(pie.Registry())
        try:
            async with sem:  # 并发窗口（以前是 `Batch.concurrency(n)`）
                got = await child.chat(SYNTH.format(id=scene["id"], title=scene.get("title", "")))
                return scene["id"], child.session_dir(), got["text"]
        finally:
            async with lock:
                shown += 1
                tick()

    # 扇出期间把逐回合的“✓ …”收尾行挂掉（否则每条都往 stderr 刷一行，进度就花了）
    with pie.suspend_progress():
        results = await asyncio.gather(*(synth(s) for s in pending), return_exceptions=True)
    if sys.stderr.isatty():
        print(file=sys.stderr)  # 收尾换行，不然提示符粘在条尾

    # ④ 收口交给纯代码：一条子任务的产物落一行（`_prov` 记哪条子会话）
    ok = 0
    for got in results:
        if isinstance(got, BaseException):  # “keep” 语义：失败的那条不进结果，不拖垮整批
            print(f"✗ 一条子任务失败：{got!r}", file=sys.stderr)
            continue
        key, child_dir, text = got
        tasks.upsert({"key": key, "text": text}, prov={"child": child_dir})
        ok += 1
    tasks.flush()
    print(
        f"task {len(tasks)} 条 → {ROOT / 'tasks.jsonl'}"
        f"（{ok}/{len(pending)} 条子任务成功，{time.time() - started:.0f}s）"
    )


if __name__ == "__main__":
    asyncio.run(main())
