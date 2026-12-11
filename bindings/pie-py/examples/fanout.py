"""扇出示例：**批处理在调用方**（``asyncio``），库里只出「一条样本一个句柄」。

2026-12-11 起 `pie.Batch` / `pie.Sample` / `pie.Stats` / `pie.ProgressBar` / 去重器都删了：
它们是「tokio/asyncio 本来就该干的事」+ 一层只有 SDK 认识的契约。现在扇出就是四行：

    children = [p.fork(mode="none", name=s["id"]) for s in items]     # 句柄（名字即身份）
    sem = asyncio.Semaphore(8)                                        # 并发窗口
    with pie.suspend_progress():                                      # 别让每条子会话往 stderr 刷“✓ …”
        out = await asyncio.gather(*[one(c, s) for c, s in zip(children, items)], return_exceptions=True)

四段，从「只调模型」到「每条一个 agent + 断点续跑」：

    1. 纯变换（不碰模型）—— 离线可跑
    2. 一批 prompt → 模型打标 → 去重 → 写 jsonl
    3. 一批任务 → 每条一个 agent（工具 + 多步 + 落盘会话）→ 跑完能 ``pie -r`` 进去
    4. 断点续跑：跑一半断了，按产物里的 id 只补没跑的

跑法（先按 ``examples/quickstart.py`` 装好绑定）::

    cd bindings/pie-py
    .venv/bin/python examples/fanout.py            # 1 离线；2-4 要能连上模型
    .venv/bin/python examples/fanout.py --offline  # 只跑第 1 段

模型 / 地址 / key 走 ``~/.pie/config.toml``（``OPENAI_BASE_URL`` / ``OPENAI_API_KEY`` 也能覆盖）。
"""

from __future__ import annotations

import asyncio
import json
import os
import sys
import tempfile

import pie


# ---------------------------------------------------------------- 进度条（就这 6 行）

def _ticker(total: int):
    """返回 ``tick()``：只在 stderr 是终端时画一行（重定向到文件就安静）。

    要 ETA / 彩色条就换 `rich.progress` 或 `indicatif`——那属于调用方，不归库。
    """
    state = {"done": 0}

    def tick() -> None:
        state["done"] += 1
        if not sys.stderr.isatty():
            return
        bar = "#" * round(20 * state["done"] / max(1, total))
        print(f"\r[{bar:<20}] {state['done']}/{total}", end="", file=sys.stderr, flush=True)

    return tick


def _newline() -> None:
    if sys.stderr.isatty():
        print(file=sys.stderr)


# ---------------------------------------------------------------- 1. 纯变换（离线）

async def pure_transform() -> None:
    """纯数据变换**不需要 Pie**：`asyncio` 都不需要，列表表达式就够。"""
    rows = [s.strip() for s in ["  你好  ", "世界", "", "  你好  "] if s.strip()]
    seen, kept = set(), []
    for r in rows:                      # 去重（以前是 `.dedup(pie.ExactDeduper())`）
        if r not in seen:
            seen.add(r)
            kept.append(r)
    print("[1] 纯变换:", kept)


# ---------------------------------------------------------------- 2. 打标 + 去重 + 落盘

async def label_and_write(path: str) -> None:
    """一批 prompt → 模型打标（结构化输出）→ 按主题去重 → 写 jsonl。"""
    prompts = [
        "写个函数把列表去重并保持顺序",
        "解释一下 HTTP/2 的多路复用",
        "如何在 Rust 里把 &str 转 String",
        "帮我改一下这段 SQL，它很慢",
        "今天午饭吃什么好呢",
    ]
    p = pie.Pie()
    sem = asyncio.Semaphore(4)          # 以前是 `.concurrency(4)`
    tick = _ticker(len(prompts))

    async def label(text: str) -> dict:
        # `p.json(..)` = 要 json_object、解析失败重问一次（无会话、不跑工具循环）
        got = await p.json(
            "给这条打标，只回 JSON："
            '{"topic": 一句话主题, "is_code": 是否与编程相关}\n\n' + text
        )
        tick()
        return {
            "prompt": text,
            "topic": str(got.get("topic", "")),
            "is_code": bool(got.get("is_code")),
        }

    async def one(text: str) -> dict:
        async with sem:
            return await label(text)

    # 每条都会往 stderr 写一行收尾（“✓ 3 step(s)”）→ 扇出期间挂起来，把屏幕留给上面的条
    with pie.suspend_progress():
        results = await asyncio.gather(*(one(t) for t in prompts), return_exceptions=True)
    _newline()

    kept, failed, seen = [], 0, set()
    for got in results:                 # “keep” 语义：失败的不进结果，也不拖垮整批
        if isinstance(got, BaseException):
            failed += 1
            continue
        if got["topic"] in seen:        # 近似去重可以用 difflib / simhash，这里按主题精确去重
            continue
        seen.add(got["topic"])
        kept.append(got)

    with open(path, "w", encoding="utf-8") as fh:
        for i, row in enumerate(kept):
            fh.write(json.dumps({"id": f"p{i}", **row}, ensure_ascii=False) + "\n")
    print(f"[2] 打标: kept={len(kept)} failed={failed} dropped={len(prompts) - len(kept) - failed} -> {path}")


# ---------------------------------------------------------------- 3. 每条一个 agent

async def agents_with_tools(p: pie.Pie, workdir: str) -> None:
    """每条任务一个 agent（= 一条会话，带工具循环），落盘后可以 ``pie -r`` 进去看。"""
    # ⚠ 相对路径是按**会话的 cwd** 解析的（`p.at(ws)` 后就是 `ws`）—— 这里直接给绝对路径。
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))  # bindings/pie-py
    targets = [here, os.path.join(here, "src")]
    sem = asyncio.Semaphore(2)
    tick = _ticker(len(targets))

    async def one(target: str, name: str) -> dict:
        # 句柄：`fork(name=…)` → 会话落到 `<父>/children/<name>/`（重名会报错，不悄悄覆盖）
        child = p.fork(mode="none", name=name).tools("read,bash").max_steps(6)
        async with sem:
            try:
                answer = await child.run(f"看一下 {target} 里有什么，用两句话总结")
                return {"dir": target, "summary": answer, "session": child.session_dir()}
            finally:
                tick()

    children = [f"dir-{i}" for i in range(len(targets))]
    with pie.suspend_progress():
        results = await asyncio.gather(
            *(one(t, n) for t, n in zip(targets, children)), return_exceptions=True
        )
    _newline()

    out = os.path.join(workdir, "agents.jsonl")
    rows = []
    for target, got in zip(targets, results):
        if isinstance(got, BaseException):
            print(f"[3] {target}: 失败 {got!r}")
            continue
        rows.append(got)
        print(f"[3] {got['dir']}: {got['summary'][:60]}…")
        print(f"    会话: {got['session']}   （继续看：pie -r {got['session']}）")
    with open(out, "w", encoding="utf-8") as fh:
        for r in rows:
            fh.write(json.dumps(r, ensure_ascii=False) + "\n")
    print(f"[3] 结果 -> {out}")


# ---------------------------------------------------------------- 4. 断点续跑

async def resumable(path: str) -> None:
    """第一次只跑 2 条（模拟中断），第二次按产物里的 id 只补剩下的，**追加**写。"""
    items = [{"id": f"t{i}", "text": f"第 {i} 条"} for i in range(1, 5)]
    src = os.path.join(os.path.dirname(path), "tasks.jsonl")
    with open(src, "w", encoding="utf-8") as fh:
        for it in items:
            fh.write(json.dumps(it, ensure_ascii=False) + "\n")

    def done_ids() -> set[str]:
        """产物里已经写好的 id（以前是 `.resume(path)`；`write_jsonl` 每行 flush，崩了也留得下）。"""
        if not os.path.exists(path):
            return set()
        got = set()
        with open(path, encoding="utf-8") as fh:
            for line in fh:
                line = line.strip()
                if line:
                    got.add(json.loads(line)["id"])
        return got

    async def run(limit: int | None = None) -> int:
        skip = done_ids()
        todo = [it for it in items if it["id"] not in skip]
        if limit is not None:
            todo = todo[:limit]
        p = pie.Pie()

        async def one(it: dict) -> dict:
            got = await p.llm(f"把下面这句话翻译成英文，只回译文：{it['text']}")
            return {"id": it["id"], "text": got.content}

        out = await asyncio.gather(*(one(it) for it in todo))
        with open(path, "a", encoding="utf-8") as fh:   # 追加
            for row in out:
                fh.write(json.dumps(row, ensure_ascii=False) + "\n")
                fh.flush()                              # 每行都落：断了也不丢已完成的
        return len(out)

    first = await run(limit=2)          # 模拟「跑到一半断了」
    second = await run()                # 只补剩下的（不调模型、不花钱）
    with open(path, encoding="utf-8") as fh:
        total = len([ln for ln in fh.read().splitlines() if ln.strip()])
    print(f"[4] 第一轮 {first} 条，续跑补了 {second} 条，文件里共 {total} 条")


async def main(offline: bool) -> None:
    await pure_transform()
    if offline:
        return

    workdir = tempfile.mkdtemp(prefix="pie-fanout-")
    # 一个根：模型 / 缓存 / 记账都从它派生。**要有落点**（`.at(..)`）——否则 fork 出来的子会话
    # 都是临时的（不落盘、也没目录可以 `pie -r` 进去）。
    p = pie.Pie().at(os.path.join(workdir, "ws"))
    await label_and_write(os.path.join(workdir, "labels.jsonl"))
    await agents_with_tools(p, workdir)
    await resumable(os.path.join(workdir, "translated.jsonl"))
    print(f"\n产物都在 {workdir}")


if __name__ == "__main__":
    try:
        asyncio.run(main(offline="--offline" in sys.argv))
    except pie.PieError as e:           # 模型/配置的问题（没 key、连不上…）
        print(f"出错了：{e}", file=sys.stderr)
        raise SystemExit(1)
