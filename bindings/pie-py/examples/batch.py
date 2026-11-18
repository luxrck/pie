"""Batch SDK 示例：``pie.batch(...)`` —— 一批样本流过若干阶段，终端才开跑。

四段，从「只调模型」到「每条一个 agent + 断点续跑」：

    1. 纯变换（不碰模型）—— 离线可跑，先看形状
    2. 一批 prompt → 模型打标 → 去重 → 写 jsonl
    3. 一批任务 → 每条一个 agent（工具 + 多步 + 落盘会话）→ 跑完能 ``pie -r`` 进去
    4. 断点续跑：跑一半断了，``.resume(path)`` 只补没跑的

跑法（先按 ``examples/quickstart.py`` 装好绑定）::

    cd bindings/pie-py
    .venv/bin/python examples/batch.py            # 1 离线；2-4 要能连上模型
    .venv/bin/python examples/batch.py --offline   # 只跑第 1 段

模型 / 地址 / key 走 ``~/.pie/config.toml``（``OPENAI_BASE_URL`` / ``OPENAI_API_KEY`` 也能覆盖）。
"""

from __future__ import annotations

import asyncio
import json
import os
import sys
import tempfile

import pie

# ---------------------------------------------------------------- 1. 纯变换（离线）

async def pure_pipeline() -> None:
    """没有任何模型调用：``map`` 只做纯变换时，整条链离线可跑。"""
    rows = await (
        pie.batch(["  你好  ", "世界", "", "  你好  "])   # 源：放在内存里的几条
        .map(lambda llm, it: it.data.strip())            # 一条进一条出（同步闭包也行）
        .filter(lambda llm, it: bool(it.data))           # 空串丢掉
        .dedup(pie.ExactDeduper())                       # 默认按「整条值」比？——字符串源就是它自己
        .collect()
    )
    print("[1] 纯变换:", [(i.id, i.data) for i in rows])


# ---------------------------------------------------------------- 2. 打标 + 去重 + 落盘

async def label_and_write(path: str) -> None:
    """一批 prompt → 模型打标（结构化输出）→ 去重 → 写 jsonl + 进度条。"""
    prompts = [
        "写个函数把列表去重并保持顺序",
        "解释一下 HTTP/2 的多路复用",
        "如何在 Rust 里把 &str 转 String",
        "帮我改一下这段 SQL，它很慢",
        "今天午饭吃什么好呢",
    ]

    async def label(cx, it):
        # 闭包第一个参数是 Ctx：属性转发给 llm，所以直接当 llm 用；也能 cx.llm.xxx
        got = await cx.llm.json(
            "给这条打标，只回 JSON："
            '{"topic": 一句话主题, "is_code": 是否与编程相关}\n\n' + it.data
        )
        return {
            "prompt": it.data,
            "topic": str(got.get("topic", "")),
            "is_code": bool(got.get("is_code")),
        }

    stats = await (
        pie.batch(prompts)
        .concurrency(4)                                   # 同时在飞 4 条
        .progress(pie.ProgressBar.basic())                # stderr 一行；管道里自动不画
        .map(label)
        .dedup(pie.MinhashDeduper(jaccard=0.85, key="topic"))   # 主题近似就算重复
        .write_jsonl(path)
    )
    print(f"[2] 打标: kept={stats.kept} dropped={stats.dropped} failed={stats.failed} -> {path}")


# ---------------------------------------------------------------- 3. 每条一个 agent

async def agents_with_tools(p: pie.Pie, workdir: str) -> None:
    """每条任务一个 agent（= 一条会话，带工具循环），落盘后可以 ``pie -r`` 进去看。"""
    tasks = ["..", "src"]        # 两条小任务：列目录并总结

    async def one(cx, item):
        agent = cx.agent()                     # 这条 item 的 agent（一条只能取一次）
        answer = await agent.run(f"看一下 {item.data} 里有什么，用两句话总结")
        return {"dir": item.data, "summary": answer, "steps": agent.steps()}

    out = os.path.join(workdir, "agents.jsonl")
    rows = await (
        pie.batch(tasks)
        .concurrency(2)
        .agents(lambda it: p.agent(                         # 每条怎么造：落盘 + 步数上限 + 工具
            persist=f"runs/{it.id}",
            max_steps=6,
            tools=p.tools("read,bash"),                     # read + 只允许 read/bash 的 shell
        ))
        .map(one)
        .collect()
    )
    for r in rows:
        print(f"[3] {r.data['dir']}: {r.data['steps']} 步 · {r.data['summary'][:60]}…")
        if r.meta.get("session"):
            print(f"    会话: {r.meta['session']}   （继续看：pie -r {r.meta['session']}）")
    with open(out, "w", encoding="utf-8") as fh:
        for r in rows:
            fh.write(json.dumps({"id": r.id, "data": r.data}, ensure_ascii=False) + "\n")
    print(f"[3] 结果 -> {out}")


# ---------------------------------------------------------------- 4. 断点续跑

async def resumable(path: str) -> None:
    """第一次只跑 2 条（模拟中断），第二次 ``.resume`` 只补剩下的，产物**追加**。"""
    items = [{"id": f"t{i}", "text": f"第 {i} 条"} for i in range(1, 5)]
    src = os.path.join(os.path.dirname(path), "tasks.jsonl")
    with open(src, "w", encoding="utf-8") as fh:
        for it in items:
            fh.write(json.dumps(it, ensure_ascii=False) + "\n")

    def translate(llm, it):
        return llm.text(f"把下面这句话翻译成英文，只回译文：{it.data['text']}")

    first = await (
        pie.batch(src, id="id")
        .take(2)                                   # 模拟「跑到一半断了」
        .map(translate)
        .write_jsonl(path)
    )
    second = await (
        pie.batch(src, id="id")
        .resume(path)                              # 已有的 id 跳过（不调模型、不花钱）
        .map(translate)
        .write_jsonl(path)                         # 同路径 → 追加
    )
    with open(path, encoding="utf-8") as fh:
        total = len(fh.read().strip().split("\n"))
    print(f"[4] 第一轮 {first.kept} 条，续跑补了 {second.kept} 条，文件里共 {total} 条")


async def main(offline: bool) -> None:
    await pure_pipeline()
    if offline:
        return

    workdir = tempfile.mkdtemp(prefix="pie-batch-")
    p = pie.Pie()                       # 一个根：模型 / 缓存 / 记账都从它派生
    await label_and_write(os.path.join(workdir, "labels.jsonl"))
    await agents_with_tools(p, workdir)
    await resumable(os.path.join(workdir, "translated.jsonl"))
    print(f"\n产物都在 {workdir}")


if __name__ == "__main__":
    try:
        asyncio.run(main(offline="--offline" in sys.argv))
    except pie.PieError as e:      # 模型/配置的问题（没 key、连不上…）
        print(f"出错了：{e}", file=sys.stderr)
        raise SystemExit(1)
