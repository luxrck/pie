"""goal + round-driver：`chat.then` + **异步 user_agent** 自动续跑到目标达成。

```bash
python examples/goal_driver.py "让 cargo test 全绿（不许改 tests/）" \
    --ws runs/goal --check "cargo test" --max-rounds 8
python examples/goal_driver.py ... --resume      # 接着上次的 state.json（不清零轮次）
```

和 dsh 的 `goal` + `goal-round-driver` 对照：

| dsh | 这里 |
| --- | --- |
| `GoalSnapshot{objective, phase, maxGoalRounds}` | `<ws>/goal.json`（objective / phase / rounds / max_rounds） |
| `roundsStarted`（只算**真跑过**的轮） | 每轮 `chat` 返回后 `rounds += 1` |
| `armed` / `disarmed`（重启不自动跑） | `--resume` 才接着跑；不写这个参数则从第 0 轮开始 |
| `blocked{code, message}` | `phase = "blocked"` + `reason` |
| `goal-round-driver` | `Chat.then(async user_agent)`（策略是**循环体**，`max_turns` 兜底） |
| 外部判据 | `--check` 那条命令（退出码）；也可以换成 `await p.judge(...)` |

`user_agent` 就是那个 `async def`：它**观察**（跑 `--check`）、**判断**（目标达没达成 / 预算还有没有）、
**合成下一句用户的话**（可以让模型扮演挑剔的用户），然后返回那句话让链继续跑。
"""

from __future__ import annotations

import argparse
import asyncio
import json
import subprocess
from pathlib import Path

import pie


# ---------------------------------------------------------------- goal 状态


def load_goal(path: Path, objective: str | None, max_rounds: int, resume: bool) -> dict:
    if resume and path.exists():
        return json.loads(path.read_text(encoding="utf-8"))
    return {
        "objective": objective or "",
        "phase": "active",
        "rounds": 0,
        "max_rounds": max_rounds,
    }


def save_goal(path: Path, goal: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(goal, ensure_ascii=False, indent=1), encoding="utf-8")


# ---------------------------------------------------------------- 判据


def run_check(command: str, timeout: int) -> tuple[bool, str]:
    """跑外部判据，返回 `(过了没, 摘要)`。判据在**模型能力之外** —— 这是 RSI 的底线。"""
    try:
        done = subprocess.run(
            command,
            shell=True,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return False, f"检查超时（>{timeout}s）：{command}"
    output = (done.stdout + done.stderr).strip()
    tail = "\n".join(output.splitlines()[-30:])  # 只把尾巴交给模型（不喂整份日志）
    return done.returncode == 0, tail


# ---------------------------------------------------------------- 策略（user_agent）


def make_user_agent(p: pie.Pie, goal: dict, path: Path, check: str | None, timeout: int):
    """返回一个 `async def (index, stage_index, answer, messages) -> str | None` 策略。

    - 返回 `str` → 注入成下一条 user 消息，继续跑；
    - 返回 `None` → 这一段结束（目标达成 / 预算耗尽 / 已被停）。
    """

    async def user_agent(index: int, stage_index: int, answer: str, messages) -> str | None:
        # ① 观察：外部判据（模型看不到整份日志，只看到我们挑出来的尾巴）
        if check:
            passed, digest = await asyncio.to_thread(run_check, check, timeout)
        else:
            passed, digest = "全部完成" in answer, answer

        # ② 判断：达成 / 预算 / 取消
        if passed:
            goal.update(phase="complete", reason="external check passed")
            save_goal(path, goal)
            print(f"[goal] 第 {goal['rounds']} 轮后达成")
            return None

        if goal["rounds"] >= goal["max_rounds"]:
            goal.update(phase="blocked", reason=f"budget exhausted ({goal['max_rounds']} rounds)")
            save_goal(path, goal)
            print(f"[goal] 预算用尽（{goal['max_rounds']} 轮），标记 blocked")
            return None

        if p.is_cancelled():  # 用户按了 Esc / 调了 p.cancel()
            goal.update(phase="paused", reason="cancelled")
            save_goal(path, goal)
            return None

        # ③ 合成"用户下一句"：这里让模型扮演挑剔的用户（它**只产出输入、不判优劣**，
        #    好坏由 ② 的外部判据决定）。
        goal["rounds"] += 1
        save_goal(path, goal)  # 每轮落盘：中途崩了也丢不了进度

        complaint = await p.llm(
            "你是这个项目的用户，语气挑剔但具体。\n"
            f"目标：{goal['objective']}\n"
            f"agent 的上一轮答复：{answer[:1500]}\n"
            f"外部检查（{check}）的结果：\n{digest[:3000]}\n\n"
            "用一句话告诉 agent 现在要做什么（别复述检查结果，只说要改什么）。",
            pie.LlmOptions(temperature=0.7),
        )
        next_line = complaint.content.strip() or f"继续：{goal['objective']}"
        print(f"[goal] 第 {goal['rounds']}/{goal['max_rounds']} 轮 → {next_line[:80]}")
        return next_line

    return user_agent


# ---------------------------------------------------------------- 主流程


async def main() -> int:
    ap = argparse.ArgumentParser(description="goal + round-driver（chat.then + 异步 user_agent）")
    ap.add_argument("objective", nargs="?", default=None, help="目标（--resume 时可省略）")
    ap.add_argument("--ws", default="runs/goal", help="workspace（会话落 <ws>/.pie/sessions/）")
    ap.add_argument("--check", default=None, help="外部判据命令（退出码 0 = 达成）")
    ap.add_argument("--check-timeout", type=int, default=600)
    ap.add_argument("--max-rounds", type=int, default=8)
    ap.add_argument("--resume", action="store_true", help="接着上次的 goal.json（不清零轮次）")
    args = ap.parse_args()

    ws = Path(args.ws)
    ws.mkdir(parents=True, exist_ok=True)
    path = ws / "goal.json"
    goal = load_goal(path, args.objective, args.max_rounds, args.resume)
    if not goal["objective"]:
        ap.error("没有目标：第一次跑要给一个 objective（或 --resume 一个已有 goal.json）")
    if goal["phase"] != "active":
        print(f"[goal] phase={goal['phase']}（{goal.get('reason', '')}），没有可跑的回合")
        return 0

    save_goal(path, goal)
    print(f"[goal] 目标：{goal['objective']}（最多 {goal['max_rounds']} 轮，判据 {args.check}）")

    p = pie.Pie().open(ws)
    out = await (
        # 第一条就是目标本身；之后每一轮由 user_agent 合成
        p.chat(f"目标：{goal['objective']}\n先看现状，再动手。")
        .then(make_user_agent(p, goal, path, args.check, args.check_timeout))
        .max_turns(goal["max_rounds"] + 1)  # 第一条 + 最多 N 轮
    )
    p.save()

    print(f"[goal] 结束：{len(out['texts'])} 条答复 / {out['steps']} 步 / phase={goal['phase']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
