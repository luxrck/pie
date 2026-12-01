#!/usr/bin/env python3
"""`computer_use`：一个 **bin 工具（L1）**，执行 OSWorld 形状的动作列表，底层全部走 `onscreen`（设备侧 CLI）。

## 形状：一次给一串动作

工具只有一个参数 `actions`，每项用 `action_type` 判型（JSON Schema 的 `oneOf` + `const`），
**每个动作只声明自己用得到的参数**：

    {"actions": [
        {"action_type": "MOVE_TO", "x": 1200, "y": 900},
        {"action_type": "CLICK", "x": 1200, "y": 900, "num_clicks": 2},
        {"action_type": "PRESS", "key": "Enter"},
        {"action_type": "WAIT", "seconds": 1}
    ]}

一次多个动作在**同一次设备往返**里跑完（省掉每条命令一次 hdc 启动）；按顺序执行，
中途一个动作出错则整次调用失败（前面的动作已经发生 —— 想「停」就别把后半截放进 `actions`）。

## 动作集合 = OSWorld 的 16 个 + 4 个观察

    MOVE_TO / MOVE_REL / CLICK / DOUBLE_CLICK / RIGHT_CLICK / MOUSE_DOWN / MOUSE_UP /
    DRAG_TO / DRAG_REL / SCROLL / TYPING / PRESS / KEY_DOWN / KEY_UP / HOTKEY / WAIT
    SCREENSHOT / DUMP / WINDOWS / POSITION      （观察类）

字段名沿用 **pyautogui** 的习惯（`x` / `y` / `button` / `num_clicks` / `dx` / `dy` / `text` /
`key` / `keys`），动作名大小写不敏感（schema 里给的是大写常量，实现里 `.upper()` 兜底）。

## 观察原则（硬性）：控件树优先，截图只当兜底

定位任何元素都**先 `DUMP` 控件树**，按节点 `bounds` 算中心坐标（`x+w/2, y+h/2`）；
**只有**在控件树里确实找不到目标节点时，才回退 `SCREENSHOT`（自绘 / canvas / webview / 游戏）。
截图只用来判断大致几何位置与可视状态，**别拿它目测精细坐标**（3120x2080 缩过的小字读不准，
实测偏 1000+px）。一次看不全就再 `DUMP`（用 `filter=` 剪枝），不要为了「看得清楚」直接截屏。

## 装（这一整个文件就是工具）

    ln -s "$PWD/examples/computer_use.py" ~/.pie/extensions/computer_use

（`<数据根>/extensions/` 是按 artifact 自己声明的能力分派的：可执行文件 → bin 工具，
`.wasm` → wasm 工具 / 扩展；见 `src/extensions.rs`。）

## 协议（bin 工具 L1，`docs/tool-contract.md`）

    ./computer_use.py --schema            # → 一行 JSON manifest（确定性、无副作用）
    ./computer_use.py < payload.json      # 调一次；载荷见下

载荷（stdin，一行 JSON）：

    {"args": {"actions": [...]}, "config": {"hdc": "hdc", "target": "", ...}, "state": {}, "tool": "computer_use"}

出口：**stdout 一份 JSON**（`{"body": …, "meta": {…}, "attachments": […]}`，
见 `docs/tool-contract.md §8`），**exit code 定成败**（0 = ok / 非 0 = failed）。
`attachments` / `state` 是**宿主消费键**（模型看不到，但图会被送到它眼前）；
`meta` 里的键由宿主渲染进消息的头区 —— 渲染只有宿主一份，这里只交数据。

## 配置（`~/.pie/config.toml`，整张表原样进载荷的 `config`）

    [tools.computer_use]
    hdc = "hdc"                             # hdc 可执行文件（在 PATH 里就不用写）
    target = ""                             # 设备序列号；空 = hdc 的第一个设备
    onscreen = "/data/local/tmp/onscreen"   # onscreen 在设备上的路径
    timeout = 60                            # 单次 hdc 调用超时（秒）

    # 老配置里的 `_hdc` / `_target` / `_onscreen` / `_timeout` 也认（`_` 前缀是 argv 时代的写法）

截图不自己存：写 `$TMPDIR/pie-cu-shot-*`，路径放进头区的 `attachments` 交给 pie ——
会话副本（`<会话>/files/file-<hash>.<ext>`）、上传 / 内联都归它。

## 已知限制（设备侧踩出来的，别当 bug）

- **SCROLL 的方向对齐 pyautogui**：`dy` 正数 = **向上**（看更早的内容），负数 = 向下。
  滚动落在**当前光标位置**（先 `MOVE_TO` 再滚），单位是刻度。
- **没有横向滚动动作**：设备侧 `input hscroll` 走 HAP 的 `MouseController` 轴事件，效果没验证，
  所以不在工具里开放；`SCROLL` 给了非零 `dx` 会明确报错（不静默忽略）。
- **输入法会吃字符键**：焦点在文本框且中文输入法活跃时，`PRESS` / `KEY_DOWN` 的字母键会被 IME
  拿去做拼音。输入文字请一律用 `TYPING`（走 uitest 的提交通道，绕过 IME）。
- **`DUMP` 的树不进正文**：onscreen 的原始 JSON 全文写 `$TMPDIR/pie-cu-dump-*.json`，正文只给
  路径 + 行数；要看就 `read` 它（自带分页）。树是可再生的，所以不存会话存档。
- 熄屏时 `SCREENSHOT` 会失败 → 先 `bash` 跑 `hdc shell power-shell wakeup`。
- **相对动作（`MOVE_REL` / `DRAG_REL`）的起点要先读光标**：设备侧没有相对移动命令，
  `input move-rel` 内部用 `hidumper -s MultimodalInput -a -c` 读 `lastPhysicalX/Y` 再算绝对落点。
  落点为负会被夹到 0，所以实际位移可能小于 `dx`/`dy`（命令会把落点打印回来）。
  一次 `hdc shell` ≈ 1.6s，所以相对动作耗时与绝对动作一样，不要拆成 query + move 两条。
"""

from __future__ import annotations

import json
import os
import shlex
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

DEFAULT_ONSCREEN = "/data/local/tmp/onscreen"
DEFAULT_TIMEOUT = 60
#: 鼠标键（onscreen `--button` 认的那几个）
BUTTONS = ("left", "right", "middle", "side", "extra", "forward", "back", "task")


# ---------------------------------------------------------------- JSON Schema


def _simple(
    action: str,
    desc: str,
    props: dict[str, Any] | None = None,
    required: tuple[str, ...] = (),
) -> dict[str, Any]:
    """造一个 oneOf 成员：`action_type` 的 const = action，其余属性可选。"""
    properties: dict[str, Any] = {"action_type": {"type": "string", "const": action}}
    properties.update(props or {})
    return {
        "type": "object",
        "description": desc,
        "properties": properties,
        "required": ["action_type", *required],
        "additionalProperties": False,
    }


def _actions_schema() -> list[dict[str, Any]]:
    button = {"type": "string", "enum": list(BUTTONS), "description": "鼠标键，默认 left。"}
    count = {"type": "integer", "minimum": 1, "description": "点击次数，2 = 双击。"}
    point_required = ("x", "y")
    return [
        _simple("MOVE_TO", "把光标移到屏幕坐标 (x, y)。",
                {"x": {"type": "integer"}, "y": {"type": "integer"}}, point_required),
        _simple("MOVE_REL", "从**当前光标位置**相对移动 (dx, dy)（正=右/下）。",
                {"dx": {"type": "integer"}, "dy": {"type": "integer"}}, ("dx", "dy")),
        _simple("CLICK", "在 (x, y) 点击。",
                {"x": {"type": "integer"}, "y": {"type": "integer"},
                 "button": button, "num_clicks": count}, point_required),
        _simple("DOUBLE_CLICK", "在 (x, y) 双击。",
                {"x": {"type": "integer"}, "y": {"type": "integer"}}, point_required),
        _simple("RIGHT_CLICK", "在 (x, y) 右键单击。",
                {"x": {"type": "integer"}, "y": {"type": "integer"}}, point_required),
        _simple("MOUSE_DOWN", "按下鼠标键并保持（配合 MOUSE_UP 做拖选/长按）。", {"button": button}),
        _simple("MOUSE_UP", "松开鼠标键。", {"button": button}),
        _simple("DRAG_TO", "从**当前光标位置**拖到 (x, y)。",
                {"x": {"type": "integer"}, "y": {"type": "integer"},
                 "duration": {"type": "number", "description": "拖拽时长（秒）。"}},
                point_required),
        _simple("DRAG_REL", "从**当前光标位置**相对拖动 (dx, dy)；给 duration 控制拖拽时长。",
                {"dx": {"type": "integer"}, "dy": {"type": "integer"},
                 "duration": {"type": "number", "description": "拖拽时长（秒）。"}},
                ("dx", "dy")),
        _simple("SCROLL", "滚轮滚动（对齐 pyautogui：dy 正数=向上、负数=向下；单位=刻度）。",
                {"dx": {"type": "integer", "description": "横向滚动（设备上不可靠，给了会报错）。"},
                 "dy": {"type": "integer", "description": "纵向刻度数，正=向上，负=向下。"}}),
        _simple("TYPING", "在当前焦点处输入文本（支持中文，绕过输入法）。",
                {"text": {"type": "string"}}, ("text",)),
        _simple("PRESS", "按键（按键名 Back/Home/Enter/Esc/Tab/ctrl/... 或 KeyCode 数字）；默认按一次。",
                {"key": {"type": "string"},
                 "num_presses": {"type": "integer", "minimum": 1,
                                 "description": "按几次（连按），默认 1。"}}, ("key",)),
        _simple("KEY_DOWN", "按住一个键不放（跨动作有效，记得配对 KEY_UP）。",
                {"key": {"type": "string"}}, ("key",)),
        _simple("KEY_UP", "松开 KEY_DOWN 按住的键。",
                {"key": {"type": "string"}}, ("key",)),
        _simple("HOTKEY", "组合键，如 [\"ctrl\", \"c\"]。",
                {"keys": {"type": "array", "items": {"type": "string"},
                          "description": "依次按下的键，如 [\"ctrl\", \"c\"]。"}}, ("keys",)),
        _simple("WAIT", "等待若干秒。",
                {"seconds": {"type": "number", "description": "等待时长（秒），默认 1。"}}),
        # ---- 观察（HM / OSWorld 那套里没有，但 GUI 任务需要）
        _simple("SCREENSHOT", "截整屏或指定窗口；图作为附件交给 pie（头区 `attachments`），"
                             "会话里会落一份副本。",
                {"window": {"type": "integer", "description": "窗口 id；省略 = 整屏。"}}),
        _simple("DUMP", "控件树——**onscreen 的原始 JSON**（`{source, window_id, bundle, node_count, root}`；"
                        "每个节点 `{index, type, text, id, description, bounds{x,y,w,h}, clickable, "
                        "scrollable, enabled, focused, selected, window_id, bundle, ability, children}`）。"
                        "**全文写临时文件**，这里只回路径与行数，用 read 看（可分页）。",
                {"window": {"type": "integer", "description": "窗口 id；省略 = 当前窗口。"},
                 "filter": {"type": "string",
                            "description": "服务端剪枝：保留**所有**命中的节点（各自整棵）以及通往它们的祖先链，"
                                           "没命中的分支被剪掉。语法 `key=值` 或 `key~正则`。"
                                           "key：`id` / `text`（子串）/ `type`（=kind）/ `index` / `desc` / "
                                           "`bundle` / `ability`（均子串）/ `clickable` / `scrollable` / "
                                           "`focused` / `enabled` / `selected` / `long-clickable`（`true`/`false`，"
                                           "也认 `1`/`0`、`yes`/`no`）/ `window` / `display`（整数）。"
                                           "字符串字段可用 `~`，例：`text~^(确定|取消)$`。"}}),
        _simple("WINDOWS", "窗口列表（displayId/windowId/showing/bundleName/app/label）。"),
        _simple("POSITION", "当前光标位置。"),
    ]


#: `actions` 的字段 schema。**必须**是完整形状（`oneOf` + `const`）——
#: 这是 L1 的意义所在：help 里推不出这个，只能自带。
ACTIONS: dict[str, Any] = {
    "type": "array",
    "description": "按顺序执行的动作。",
    "items": {"oneOf": _actions_schema()},
}

DESCRIPTION = (
    "鸿蒙设备的 Computer-Use 工具。传入 `actions` 数组，每项用 `action_type` 区分，只给用得到的参数。\n"
    "\n"
    "动作：MOVE_TO / MOVE_REL / CLICK / DOUBLE_CLICK / RIGHT_CLICK / MOUSE_DOWN / MOUSE_UP /\n"
    "DRAG_TO / DRAG_REL / SCROLL / TYPING / PRESS / KEY_DOWN / KEY_UP / HOTKEY / WAIT\n"
    "观察：SCREENSHOT / DUMP / WINDOWS / POSITION\n"
    "\n"
    "先看控件树再动手：DUMP 找到目标的 bounds，按中心坐标点；树里对不上（自绘 / webview）才截图兜底，\n"
    "而且截图只看大致位置，别拿它量精细坐标。DUMP 全文写临时文件、只回路径，用 `read` 看。\n"
)

#: `--schema` 的输出（一次性算好，保证**确定性**：两次调用逐字相同）。
MANIFEST: dict[str, Any] = {
    "contract": 1,
    "name": "computer_use",
    "description": DESCRIPTION,
    "parameters": {
        "type": "object",
        "properties": {"actions": ACTIONS},
        "required": ["actions"],
        "additionalProperties": False,
    },
    # 一批动作里每条 hdc ≈ 1.6s；宿主这个上限是「整次调用」的，不是单条命令的。
    "timeout_seconds": 600,
}


# ---------------------------------------------------------------- 设备侧


def _stash_dump(body: str, suffix: str = ".json") -> str:
    """控件树全文写临时文件，只把路径 + 行数/字节数交回去。

    树动辄几百上千行（338KB 的 JSON 树）：直接放进正文 = 每一次 DUMP 都把全文灌进上下文。
    落成临时文件后模型用 `read` 按需看（`read` 自己分页）。**内容原样保留**，不二次加工。
    放**临时目录**而不是会话目录：这份树是可再生的，不该进会话存档。
    """
    text = body.rstrip("\n") + "\n"
    fd, path = tempfile.mkstemp(prefix="pie-cu-dump-", suffix=suffix)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            out.write(text)
    except BaseException:
        Path(path).unlink(missing_ok=True)
        raise
    return "[dump] %s（%d 行，%d 字节）→ 用 read 看（可按 offset/limit 分页）" % (
        path, text.count("\n"), len(text.encode("utf-8")))


def _stash_shot(device: "_Device", window: int | None) -> tuple[str, int, str]:
    """截图写临时文件 → `(路径, 字节数, mime)`。

    **只负责「拿到那一把字节」**：落会话副本、内容寻址命名、去重、上传 / 内联都由 pie 做
    （把路径放进头区的 `attachments` 键，`Session::settle_output` 接住）。
    """
    fd, path = tempfile.mkstemp(prefix="pie-cu-shot-", suffix=".jpg")
    os.close(fd)
    try:
        size = device.shot(Path(path), window)
        head = Path(path).read_bytes()[:8]
    except BaseException:
        # ⚠ `missing_ok`：`device.shot` 在「文件太小 = 不是图片」那一支**自己已经删了**
        # （原版这里会再删一次 → `FileNotFoundError` 把真正的错误盖掉）。
        Path(path).unlink(missing_ok=True)
        raise
    # onscreen 默认 JPEG（PNG 编码要 ~2s 且阻塞主线程）；按魔数认一下，别把 png 当 jpg
    mime = "image/png" if head.startswith(b"\x89PNG") else "image/jpeg"
    if mime == "image/png":
        final = path[:-4] + ".png"
        os.replace(path, final)
        path = final
    return path, size, mime


class _Device:
    """`hdc` 的唯一出口：argv 怎么拼、超时多久、失败怎么报，都在这一处。"""

    def __init__(
        self,
        hdc: str = "hdc",
        target: str = "",
        onscreen: str = DEFAULT_ONSCREEN,
        timeout: int = DEFAULT_TIMEOUT,
    ) -> None:
        self.bin = hdc or "hdc"
        self.target = target or ""
        self.binary = onscreen or DEFAULT_ONSCREEN  # 别叫 self.onscreen，会遮掉方法
        self.timeout = max(1, int(timeout))

    def _argv(self, args: list[str]) -> list[str]:
        return [self.bin] + (["-t", self.target] if self.target else []) + args

    def shell(self, command: str) -> str:
        try:
            done = subprocess.run(
                self._argv(["shell", command]),
                capture_output=True,
                text=True,
                timeout=self.timeout,
                stdin=subprocess.DEVNULL,
            )
        except FileNotFoundError as error:
            raise RuntimeError("启动 %s 失败: %s（hdc 在 PATH 里吗？）" % (self.bin, error)) from error
        except subprocess.TimeoutExpired as error:
            raise RuntimeError("设备命令超过 %ds 没返回: %s" % (self.timeout, command)) from error
        text = (done.stdout or "") + (done.stderr or "")
        # hdc 对设备侧命令失败也常返回 0（只打一行 `[Fail]…`）→ 两条判据缺一不可
        if done.returncode != 0 or "[Fail]" in text:
            raise RuntimeError("设备命令失败: %s" % (text.strip() or command))
        return text

    def onscreen(self, *args: str) -> str:
        command = self.binary + " " + " ".join(shlex.quote(a) for a in args)
        return self.shell(command)

    def shot(self, local_path: Path, window: int | None) -> int:
        args = [self.binary, "shot", "--stdout"] + (["-w", str(window)] if window else [])
        command = " ".join(shlex.quote(a) for a in args)
        local_path.parent.mkdir(parents=True, exist_ok=True)
        try:
            with open(local_path, "wb") as out:
                done = subprocess.run(
                    self._argv(["shell", command]),
                    stdout=out,
                    stderr=subprocess.PIPE,
                    timeout=self.timeout,
                    stdin=subprocess.DEVNULL,
                )
        except subprocess.TimeoutExpired as error:
            raise RuntimeError("截图超过 %ds 没返回" % self.timeout) from error
        if done.returncode != 0:
            detail = (done.stderr or b"").decode("utf-8", "replace").strip()
            raise RuntimeError("截图失败: %s" % (detail or "退出码 %d" % done.returncode))
        size = local_path.stat().st_size
        if size < 1024:  # 拿到的多半是错误文本而不是图片
            detail = local_path.read_bytes().decode("utf-8", "replace").strip()
            local_path.unlink(missing_ok=True)
            raise RuntimeError("截图没拿到图片: %s" % (detail or "%d 字节" % size))
        return size


# ---------------------------------------------------------------- 动作执行


def _int(value: Any, name: str) -> int:
    try:
        return int(value)
    except (TypeError, ValueError):
        raise RuntimeError("%s 需要一个整数，收到 %r" % (name, value)) from None


def _button(raw: Any) -> str:
    value = str(raw or "left").strip().lower()
    if value not in BUTTONS:
        raise RuntimeError("未知鼠标键 %r（可用: %s）" % (raw, ", ".join(BUTTONS)))
    return value


def _hotkey(keys: Any) -> str:
    if isinstance(keys, (list, tuple)):
        parts = [str(k).strip() for k in keys]
    else:
        parts = [p.strip() for p in str(keys or "").replace(",", "+").split("+")]
    parts = [p for p in parts if p]
    if not parts:
        raise RuntimeError("HOTKEY 需要 keys，如 [\"ctrl\", \"c\"]")
    return "+".join(parts)


def _one(device: _Device, item: dict[str, Any], shots: list[str]) -> str:
    """执行单个动作，返回一行结果。`shots` 是截图的本地路径筐（最后进头区的 `attachments`）。"""
    action = str(item.get("action_type") or "").strip().upper()
    if not action:
        raise RuntimeError("动作缺少 action_type: %r" % (item,))

    if action == "WAIT":
        pause = max(0.0, min(float(item.get("seconds") or 1.0), 600.0))
        time.sleep(pause)
        return "[wait] %.1fs" % pause

    if action == "POSITION":
        return "[position] " + device.onscreen("input", "query").strip().replace("\n", "; ")
    if action == "WINDOWS":
        return "[windows]\n" + device.onscreen("window", "list").strip()
    if action == "DUMP":
        # **不传 --format**：onscreen 默认回 `DumpResult` 的原始 JSON（pretty）。
        args = ["dump"]
        if item.get("window") is not None:
            args += ["-w", str(_int(item["window"], "window"))]
        if item.get("filter"):
            args += ["--filter", str(item["filter"]).strip()]
        raw = device.onscreen(*args)
        # onscreen 把提示写 stderr（"onscreen: 控件树来源=…"），hdc 把两股流合并了 → 剔掉
        body = "\n".join(line for line in raw.splitlines() if not line.startswith("onscreen: "))
        return _stash_dump(body, ".json")
    if action == "SCREENSHOT":
        window = int(item["window"]) if item.get("window") is not None else None
        path, size, _mime = _stash_shot(device, window)
        shots.append(path)
        kind = "窗口 %d" % window if window is not None else "整屏"
        return "[screenshot] %s（%d 字节，%s）" % (path, size, kind)

    def point() -> tuple[int, int]:
        if item.get("x") is None or item.get("y") is None:
            raise RuntimeError("%s 需要 x 和 y" % action)
        return _int(item["x"], "x"), _int(item["y"], "y")

    def offset() -> tuple[int, int]:
        if item.get("dx") is None or item.get("dy") is None:
            raise RuntimeError("%s 需要 dx 和 dy" % action)
        return _int(item["dx"], "dx"), _int(item["dy"], "dy")

    def duration_args() -> list[str]:
        """`duration`（秒，OSWorld 语义）→ `--duration <ms>`；不给就不传。"""
        seconds = item.get("duration")
        return ["--duration", str(int(float(seconds) * 1000))] if seconds else []

    if action == "MOVE_TO":
        x, y = point()
        device.onscreen("input", "move-to", str(x), str(y))
        return "[move_to] (%d, %d)" % (x, y)
    if action == "MOVE_REL":
        dx, dy = offset()
        # 起点由设备侧读（`input move-rel` 内部查光标），这里只把落点接回来
        landed = device.onscreen("input", "move-rel", str(dx), str(dy)).strip()
        return "[move_rel] dx=%+d dy=%+d → %s" % (dx, dy, landed or "?")
    if action in ("CLICK", "DOUBLE_CLICK", "RIGHT_CLICK"):
        x, y = point()
        button = _button("right" if action == "RIGHT_CLICK" else item.get("button"))
        times = 2 if action == "DOUBLE_CLICK" else max(1, _int(item.get("num_clicks") or 1, "num_clicks"))
        device.onscreen("input", "click", str(x), str(y), "--button", button, "--times", str(times))
        return "[%s] (%d, %d) button=%s times=%d" % (action.lower(), x, y, button, times)
    if action in ("MOUSE_DOWN", "MOUSE_UP"):
        button = _button(item.get("button"))
        sub = "mousedown" if action == "MOUSE_DOWN" else "mouseup"
        device.onscreen("input", sub, "--button", button)
        return "[%s] button=%s" % (sub, button)
    if action == "DRAG_TO":
        x, y = point()
        device.onscreen("input", "drag-to", str(x), str(y), *duration_args())
        return "[drag_to] → (%d, %d)" % (x, y)
    if action == "DRAG_REL":
        dx, dy = offset()
        landed = device.onscreen("input", "drag-rel", str(dx), str(dy), *duration_args()).strip()
        return "[drag_rel] dx=%+d dy=%+d → %s" % (dx, dy, landed or "?")
    if action == "SCROLL":
        if item.get("dx"):
            raise RuntimeError(
                "SCROLL 只支持纵向：uinput 的 `-s` 只有单值刻度（横向轴事件走 HAP 的 "
                "MouseController，效果未验证，不在工具里开放）。请改用 dy。"
            )
        amount = _int(item.get("dy") or 0, "dy")
        if amount == 0:
            raise RuntimeError("SCROLL 需要非零的 dy（正=向上，负=向下）")
        # CLI 的正号已经是"向上"（对齐 pyautogui），直接透传，不再取负
        device.onscreen("input", "scroll", str(amount))
        return "[scroll] dy=%+d（%s）" % (amount, "向上" if amount > 0 else "向下")
    if action == "TYPING":
        text = str(item.get("text") or "")
        if not text:
            raise RuntimeError("TYPING 需要 text")
        device.onscreen("input", "text", text)
        return "[typing] %d 字符" % len(text)
    if action in ("PRESS", "KEY_DOWN", "KEY_UP"):
        key = str(item.get("key") or "").strip()
        if not key:
            raise RuntimeError("%s 需要 key" % action)
        sub = {"PRESS": "key", "KEY_DOWN": "keydown", "KEY_UP": "keyup"}[action]
        times = 1
        if action == "PRESS":
            times = max(1, _int(item.get("num_presses") or 1, "num_presses"))
        if times == 1:
            device.onscreen("input", sub, key)
        else:
            # 一次 hdc 里串 n 条：设备侧的 `key` 没有「按 n 次」（`--repeat` 是长按重复间隔，不一样）
            one = "%s input %s %s" % (device.binary, sub, shlex.quote(key))
            device.shell("; ".join([one] * times))
        return "[%s] %s%s" % (sub, key, "" if times == 1 else " ×%d" % times)
    if action == "HOTKEY":
        combo = _hotkey(item.get("keys") or item.get("key"))
        device.onscreen("input", "combo", combo)
        return "[hotkey] %s" % combo
    raise RuntimeError("未知 action_type %r" % item.get("action_type"))


# ---------------------------------------------------------------- 协议


def _cfg(config: dict[str, Any], key: str, default: Any) -> Any:
    """配置取值：`key` 优先，老写法 `_key` 兜底（`_` 前缀是 argv 时代留下的）。"""
    value = config.get(key)
    if value is None:
        value = config.get("_" + key)
    if value is None or value == "":
        return default
    return value


def run(args: dict[str, Any], config: dict[str, Any]) -> dict[str, Any]:
    """执行一批动作 → **出参 dict**（`body` / `meta` / `attachments`）。

    出错时抛 `RuntimeError`（外层负责 exit code 与 JSON）。
    """
    actions = args.get("actions") or []
    if not actions:
        raise RuntimeError("actions 是空的")
    device = _Device(
        _cfg(config, "hdc", "hdc"),
        _cfg(config, "target", ""),
        _cfg(config, "onscreen", DEFAULT_ONSCREEN),
        _cfg(config, "timeout", DEFAULT_TIMEOUT),
    )
    started = time.perf_counter()
    lines: list[str] = []
    shots: list[str] = []  # 截图的临时文件（最后进头区的 `attachments`）
    done = 0  # 实际执行了几个
    for index, item in enumerate(actions, 1):
        if not isinstance(item, dict):
            raise RuntimeError("第 %d 个动作不是对象: %r" % (index, item))
        try:
            line = _one(device, item, shots)
        except RuntimeError as error:
            # 前面的动作**已经发生**了：把已做的行一起交回去，模型才知道现场是什么样。
            raise RuntimeError(
                "第 %d 个动作失败：%s\n已执行：\n%s" % (index, error, "\n".join(lines) or "（无）")
            ) from error
        lines.append("%d. %s" % (index, line))
        done = index
    reply: dict[str, Any] = {
        "body": "\n".join(lines),
        # 自定义元数据 → 宿主渲染进头区（`device` / `actions` / `took_ms` 模型读得到）
        "meta": {
            "device": _cfg(config, "target", "default"),
            "actions": done,
            "took_ms": int((time.perf_counter() - started) * 1000),
        },
    }
    if shots:
        # `attachments` 是宿主消费的键：单张给字符串，多张给数组
        reply["attachments"] = shots[0] if len(shots) == 1 else shots
    return reply


def main(argv: list[str]) -> int:
    if "--schema" in argv:
        # 一行 JSON（与 `src/bintool.rs` 的探针约定一致：stdout 一行、exit 0、无副作用）
        print(json.dumps(MANIFEST, ensure_ascii=False, separators=(",", ":")))
        return 0

    if "--selftest" in argv:
        # 本地冒烟：手跑 `./computer_use.py --selftest`（需要 hdc + 设备 + 已部署 onscreen）
        for payload in (
            {"actions": [{"action_type": "POSITION"}]},
            {"actions": [
                {"action_type": "MOVE_TO", "x": 300, "y": 300},
                {"action_type": "SCROLL", "dy": -1},
                {"action_type": "WAIT", "seconds": 0.2},
            ]},
        ):
            print(json.dumps(run(payload, {}), ensure_ascii=False, indent=2))
        return 0

    raw = sys.stdin.read().strip()
    try:
        payload = json.loads(raw) if raw else {}
    except json.JSONDecodeError as error:
        sys.stderr.write("载荷不是合法 JSON: %s\n" % error)
        return 2
    args = payload.get("args") or {}
    config = payload.get("config") or {}
    try:
        reply = run(args, config)
    except RuntimeError as error:
        # 失败也走 stdout：正文就是模型要读的理由；exit code 让宿主标 `failed`。
        print(json.dumps({"body": str(error)}, ensure_ascii=False))
        return 1
    print(json.dumps(reply, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
