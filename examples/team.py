"""`team` —— 一个 lead + 几个**常驻成员**的团队，靠收件箱互相递话。

跑法（真跑要花钱；先用 `--dry-run` 看编排）：

    python examples/team.py --ws runs/team --tasks "写 README 的开头" "审一遍错别字"

它演示的是 `Pie::send` / `Pie::wait_input` 这一对：

    lead.send("writer", "…")        # 父 → 子：话进收件箱
    await writer.wait_input(120)    # 子自己等活（取走一条）
    writer.send("lead", "…")        # 子 → 父：汇报
    await lead.wait_input(120)

要点（也是这套机制的全部边界）：

1. **受理 ≠ 生效**：`send` 只保证进了收件箱；目标在它**下一个 apply point**
   （每步开头）才看到 —— 所以它天然是 "steer"（下一步生效），绝不会插在
   `tool_calls` 与 tool 结果之间（那样服务端会 400）。
2. **成员是子会话**（`children/<name>`），各有自己的历史 / 用量 / 压缩；关掉脚本
   再 `pie -s <那个目录>` 就能接管它。
3. **没有 socket、没有 daemon、没有文件信箱**：全在同一个进程里，跨进程那层还没做。
4. **成员之间也能直接说**：`writer.send("reviewer", "…")` —— 同一棵树里按名字寻址。

⚠ 别在成员里 `send` 给自己（会拒），也别指望"父等子、子等父"能通 —— 那就是死锁。
父对子只 `send` 不等；成员等的是自己的收件箱。
"""

from __future__ import annotations

import argparse
import asyncio
from pathlib import Path

import pie

LEAD = "lead"  # 根会话的别名（`send` 里 `"lead"` 解析成树根）
QUIT = "__quit__"


def say(text: str) -> dict:
    """一条 user 消息（`send` 只收 system / user，末尾必须是 user）。"""
    return {"role": "user", "content": text}


def text_of(msg: dict) -> str:
    """把收到的一批消息拍平成一段文本（团队里我们用 `"角色: 内容"` 约定）。"""
    parts = []
    for m in msg.get("messages") or []:
        content = m.get("content")
        if isinstance(content, str) and content.strip():
            parts.append(content.strip())
    return "\n".join(parts)


async def serve_member(me: pie.Pie, name: str, reports: list[tuple[str, str]], idle_timeout: float) -> None:
    """成员的主循环：等活 → 干 → 汇报。`wait_input` 超时 = 没人再派活，退出。"""
    while True:
        got = await me.wait_input(timeout=idle_timeout)
        if got is None:
            return  # 空闲超时：散会
        task = text_of(got)
        if task.strip() == QUIT:
            return
        try:
            out = await me.chat(task)
        except Exception as exc:  # 单条任务失败不该带走整个团队
            reports.append((name, f"[失败] {exc}"))
            continue
        me.save()
        reports.append((name, out["text"]))
        # 汇报给 lead：`send` 是同步的（只入队），不需要 to_thread
        me.send(LEAD, [say(f"[{name}] 完成：\n{out['text']}")])


async def run(args: argparse.Namespace) -> int:
    ws = Path(args.ws)
    lead = pie.Pie().open(ws)
    print(f"会话：{lead.session_dir()}")

    names = args.members.split(",") if args.members else ["writer", "reviewer", "runner"]
    members: dict[str, pie.Pie] = {}
    for name in names:
        try:
            members[name] = lead.fork(name=name)  # 有名字 → children/<name>，可按名字寻址
        except pie.PieError as exc:
            # 名字已被占用（上一轮跑过）→ 直接接管它，记忆延续
            print(f"（{name} 已存在：{exc}）")
            raise SystemExit(
                f"  换个名字，或先 `pie -s {ws}/.pie_session/children/{name}` 看看它上次干了什么"
            ) from None
        print(f"成员 {name:<9} → {members[name].session_dir()}")

    if args.dry_run:
        for name in members:
            print(f"[dry-run] lead.send({name!r}, …)")
        return 0

    reports: list[tuple[str, str]] = []
    member_jobs = [
        asyncio.create_task(serve_member(members[name], name, reports, args.idle))
        for name in members
    ]

    # 派活：一次性把任务分给成员（父对子只 send、不等）
    for i, task in enumerate(args.tasks):
        who = names[i % len(names)]
        lead.send(who, [say(task)])
        print(f"→ {who}: {task}")

    # lead 自己的收件箱：等汇报（成员可能中途 `send` 过来）
    pending = len(args.tasks)
    while pending > 0:
        got = await lead.wait_input(timeout=args.idle)
        if got is None:
            print("（没人再汇报了，散会）")
            break
        sender = (got.get("from") or {}).get("session") or "?"
        print(f"← {sender}: {text_of(got)[:200]}")
        pending -= 1

    # 收工：让成员自己退出（`QUIT` 是一条普通消息，走同一条路）
    for name in names:
        lead.send(name, [say(QUIT)])
    await asyncio.gather(*member_jobs, return_exceptions=True)
    lead.save()

    print("\n== 汇报 ==")
    for name, text in reports:
        print(f"[{name}] {text.strip().splitlines()[0][:120]}")
    print(f"\nlead 调模型 {lead.steps()} 次；成员会话在 {lead.session_dir()}/children/")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="lead + 常驻成员的团队（收件箱递话）")
    ap.add_argument("--ws", default="runs/team", help="workspace（会话落 <ws>/.pie_session）")
    ap.add_argument("--tasks", nargs="+", default=["写一段 README 开头", "审一遍错别字"])
    ap.add_argument("--members", default="writer,reviewer,runner", help="逗号分隔的成员名字")
    ap.add_argument("--idle", type=float, default=120.0, help="收件箱空闲超时（秒）")
    ap.add_argument("--dry-run", action="store_true", help="只打印编排，不调模型")
    args = ap.parse_args()
    return asyncio.run(run(args))


if __name__ == "__main__":
    raise SystemExit(main())
