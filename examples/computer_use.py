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

**定位**：任何元素都**先 `DUMP` 控件树**，按节点 `bounds` 算中心坐标（`x+w/2, y+h/2`）；
**只有**在控件树里确实找不到目标节点时，才回退 `SCREENSHOT`（自绘 / canvas / webview / 游戏）。
截图只用来判断大致几何位置与可视状态，**别拿它目测精细坐标**（3120x2080 缩过的小字读不准，
实测偏 1000+px）。一次看不全就再 `DUMP`（用 `filter=` 剪枝），不要为了「看得清楚」直接截屏。

**验证**：动作之后先在命令行这一侧核对完，截图**永远不是默认的下一步**：

| 要确认的 | 看哪里 |
| --- | --- |
| 控件在不在 / 文本对不对 / 能不能点 / 焦点在哪个 | `DUMP` 的 `text` / `enabled` / `focused` / `selected` / `bounds` |
| 前台应用 / 窗口切了没 | `WINDOWS` 的 `bundleName` / `app` / `label` / `showing` |
| 光标落点对不对（相对动作） | `POSITION` |
| 页面跳没跳 / 列表滚没滚 | 再 `DUMP` 一次比 `bounds` / 文本变化 |
| 颜色 / 进度条 / 动画 / 自绘内容（树里说不出来） | 这一档才 `SCREENSHOT` |

每张图都要过一遍视觉编码、按图计费、占上下文 → **一次调用尽量只截一张**。

## 装

同目录的 `setup.sh` 一把梭（`pie setup` + 设备侧 onscreen + 把这个文件装成工具）：

    ./setup.sh                      # 默认：数据根自动找（PIE_HOME / ./.pie / ~/.pie）
    ./setup.sh --help               # 所有开关（--serial / --abi / --skip-device / --dry-run …）

手工装就一条（**拷贝**，不用软链）：

    cp "$PWD/computer_use.py" ~/.pie/extensions/computer_use && chmod +x ~/.pie/extensions/computer_use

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

**hdc 在哪找**（优先级从高到低）：

1. 配置里的 `[tools.computer_use] hdc`（推荐：不用改这个文件，重装 / 换机也不丢）；
2. 本文件顶部的 [`DEFAULT_HDC`]（默认 `"hdc.exe"`；改那一行 = 换默认值，比如全路径
   `"D:/tools/hdc/hdc.exe"`——适合没把 hdc 放进 PATH 的机器）；
3. 都没有才用本文件顶部的 `DEFAULT_HDC`（**默认 `hdc.exe`**，不带全路径 —— 在 PATH 里就行）。

⚠ 两个 hdc 各有各的 server，设备只挂在其中一个上。**WSL 里经常是 Linux 版 `hdc` 才看得到设备**
（`hdc list targets` 有东西、`hdc.exe list targets` 是 `[Empty]`）—— 那种情况在配置里写
`hdc = "hdc"`。纯 Linux 机器同理（没有 `hdc.exe` 这个名字）。

截图先在设备侧落临时件、base64 取回，再搬进会话的 `cu/shot-<hash>.<ext>`（**正文不回这个路径**）；
同时把路径放进头区的 `attachments` 交给 pie —— 会话副本（`<会话>/files/file-<hash>.<ext>`）、
上传 / 内联都归它（两份是内容寻址的，不重复存）。

## 已知限制（设备侧踩出来的，别当 bug）

- **SCROLL 的方向对齐 pyautogui**：`dy` 正数 = **向上**（看更早的内容），负数 = 向下。
  滚动落在**当前光标位置**（先 `MOVE_TO` 再滚），单位是刻度。
- **没有横向滚动动作**：设备侧 `input hscroll` 走 HAP 的 `MouseController` 轴事件，效果没验证，
  所以不在工具里开放；`SCROLL` 给了非零 `dx` 会明确报错（不静默忽略）。
- **输入法会吃字符键**：焦点在文本框且中文输入法活跃时，`PRESS` / `KEY_DOWN` 的字母键会被 IME
  拿去做拼音。输入文字请一律用 `TYPING`（走 uitest 的提交通道，绕过 IME）。
- **`DUMP` 的树自己落盘**：全文不预处理（onscreen 原始的 pretty JSON），写进
  `$PIE_SESSION_DIR/cu/dump-<sha256 前 16 位>.json`（内容寻址 → 多次 DUMP 各自一个文件、同内容不重复落；
  一次性模式没有会话目录时退到 `$TMPDIR/pie-cu/`）。正文只留一行摘要（路径 + 行数/字节），
  模型拿 `read` 分页看。**不走宿主 spill**：树是可再生的，不必占会话 `context/` 的原文记账
  （那条路只适合不可再生的输出）；也不靠 `DYNAMIC_LIMITS`（那只是 2000 行 / 128 KB 的兜底）。
  落盘文件跟会话目录共存亡（删会话 = 删全文）。
- **截图走 `attachments`，正文只给前置那一段**：宿主把这一批图拼成**一条** synthetic user
  消息（`[附件说明] + N 个 image 块`，`src/llm.rs::user_with_attachments`），顺序 = 动作顺序，
  所以位置就是对应关系（`file_id` 只是协议层引用，模型看不到也不需要）。
  正文那行是 `[screenshot] 第 k 张 · 整屏/窗口 N（M 字节）`，**不带本地路径**（路径对模型没用，
  只会每次白占一行上下文）。图片本身仍落在 `cu/shot-<hash>.<ext>`（随会话、内容寻址），
  想重看就重截一次。
  ⚠ 四处会**静默少一张**：文件没了 / 大小对不上（`size` 与文件不符）/ 上传失败且没开
  `image_fallback` / 内联超 8 MB —— 那时正文里编号的个数会多于实际图数
  （提示词里已写明“个数应当一致；少一张就是没送达”）。
  图片不占 20 个文档块的配额；同内容在本会话内按 `file-<hash>#purpose` 缓存，只传一次。
- **截图不能走 `onscreen shot --stdout`**（2026-12 实测）：`hdc shell` 的 stdout 是按**文本**处理的
  通道，原始二进制会被砸 —— 同一个画面 767 KB 的 JPEG 只回来 279~1243 字节乱码（0x00 直接截断、
  非 UTF-8 字节丢/重编码、`\n` 变 `\r\n`），而且**看着有 1000+ 字节就像图**，光看大小拦不住
  （曾经就这么把一张 1243 字节的乱码当截图发出去，服务端 400）。所以改成：设备侧落文件 →
  `base64 -w0`（ASCII，实测逐字节无损）→ 本地解码，再按魔数 + 结尾标记（JPEG `ffd9` / PNG `IEND`）
  验一遍才交给宿主。
  另一条路 `hdc file recv` **也能拿到正确字节**，但它要本地路径 → WSL + `hdc.exe` 下得先
  `wslpath -w`（绝对 `/tmp/x.jpg` 会被拼到 WSL 的 UNC 前缀后面 → 打不开；只有**相对路径**走得通），
  所以工具里不用它（`computer_use.py` 从不把本地路径交给 hdc）。
- 熄屏时 `SCREENSHOT` 会失败 → 先 `bash` 跑 `hdc shell power-shell wakeup`。
- **相对动作（`MOVE_REL` / `DRAG_REL`）的起点要先读光标**：设备侧没有相对移动命令，
  `input move-rel` 内部用 `hidumper -s MultimodalInput -a -c` 读 `lastPhysicalX/Y` 再算绝对落点。
  落点为负会被夹到 0，所以实际位移可能小于 `dx`/`dy`（命令会把落点打印回来）。
  一次 `hdc shell` ≈ 1.6s，所以相对动作耗时与绝对动作一样，不要拆成 query + move 两条。
"""

from __future__ import annotations

import base64
import hashlib
import json
import os
import shlex
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

#: 默认的 hdc 可执行文件（`[tools.computer_use] hdc` 不给时用它）：**`hdc.exe`**。
#: 不给全路径（在 PATH 里就行）；不在 PATH 里就写全路径，如 `D:/tools/hdc/hdc.exe`。
#: ⚠ 想用 Linux 版（纯 Linux 机器，或 WSL 里设备挂在 Linux 的 hdc server 上）：
#:   配置里写 `[tools.computer_use] hdc = "hdc"`（优先，见下面的优先级），或改这一行。
DEFAULT_HDC = "hdc.exe"
DEFAULT_ONSCREEN = "/data/local/tmp/onscreen"
DEFAULT_TIMEOUT = 60
#: 控件树的落盘目录（会话目录下）：`<会话>/cu/dump-<hash>.json`
TREE_DIRNAME = "cu"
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
        _simple("SCREENSHOT", "截图——**兜底手段（定位与验证都是）**：先用 `DUMP` / `WINDOWS` / `POSITION` "
                             "拿准确值；只有控件树确实说不出结论（自绘 / canvas / webview / 游戏，或只看"
                             "颜色 / 进度 / 动画这类视觉状态）才看一眼。图会作为附件随结果送到你眼前"
                             "（正文里那行写的是「第 k 张」，与图片出现顺序一一对应）；"
                             "**一次调用尽量只截一张**（每张图都要过一遍视觉编码，按图计费、还占上下文）。",
                {"window": {"type": "integer", "description": "窗口 id；省略 = 整屏。"}}),
        _simple("DUMP", "控件树——**onscreen 的原始 JSON**（`{source, window_id, bundle, node_count, root}`；"
                        "每个节点 `{index, type, text, id, description, bounds{x,y,w,h}, clickable, "
                        "scrollable, enabled, focused, selected, window_id, bundle, ability, children}`）。"
                        "**树大，先用 `filter=` 剪枝**（只看一个区域就别拉整棵）。**整棵**树落盘"
                        "（`<会话>/cu/dump-<sha256 前 16 位>.json`；一次性模式退到 `$TMPDIR/pie-cu/`），"
                        "正文回一行 `[dump] N 行，M 字节 → 绝对路径`，用 `read` 看（可按 offset/limit 分页）。",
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
    "观察：DUMP / WINDOWS / POSITION / SCREENSHOT\n"
    "\n"
    "观察一律优先走控件树 / 系统状态（就是上面那几个观察动作），**截图只当兜底**：\n"
    "\n"
    "定位：`DUMP` 拿节点 `bounds`，按中心坐标点（`x+w/2, y+h/2`）。树里对不上（自绘 / canvas /\n"
    "webview / 游戏）才截图看位置，而且别拿截图量精细坐标（缩过的小字读不准，实测偏 1000+px）。\n"
    "一次看不全就 `DUMP` 加 `filter=` 剪枝，不要为了“看得清楚”直接截屏。\n"
    "\n"
    "验证：动作之后先在命令行这一侧核对——`DUMP` 的 `text` / `enabled` / `focused` / `selected` /\n"
    "`bounds` 看控件在不在、能不能点、焦点在哪；`WINDOWS` 的 `bundleName` / `app` / `label` /\n"
    "`showing` 看前台窗口切没切；`POSITION` 看光标坐标（相对动作的落点对不对）；再 `DUMP` 一次比\n"
    "`bounds` / 文本变化就知道页面跳没跳、列表滚没滚。这些是准确值，不需要花一张图。\n"
    "**实在验证不了**（自绘 / canvas / webview / 游戏，或只看颜色、进度条、动画这类视觉状态）才\n"
    "`SCREENSHOT` 兜底看一眼。\n"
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


def _stash_tree(text: str) -> str:
    """控件树全文落盘，返回路径（正文只给一行摘要）。

    落点：`$PIE_SESSION_DIR/cu/dump-<sha256 前 16 位>.json`（有会话时）—— 跟会话目录共存亡、
    内容寻址（同内容只落一份、多次 DUMP 各自一个文件不混）。一次性模式（没
    `PIE_SESSION_DIR`）退回 `$TMPDIR/pie-cu/`。原子写（临时件 + rename），
    `parallel_tools` 并行时不会读到写了一半的文件。

    **不报 `body.spill`**（那是宿主的 `context/` 下、带压缩流水记账）：控件树是可再生的，
    没必要占压缩记账与 `saved` 头区；也不进正文（几千行一棵树，灌进去等于一次吃掉上下文）。
    """
    data = text.encode("utf-8")
    name = "dump-%s.json" % hashlib.sha256(data).hexdigest()[:16]
    base = os.environ.get("PIE_SESSION_DIR")
    path = (Path(base) / TREE_DIRNAME if base else Path(tempfile.gettempdir()) / "pie-cu") / name
    tmp = path.with_name(path.name + ".tmp-%d" % os.getpid())
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp.write_bytes(data)
    os.replace(tmp, path)
    return str(path)


def _stash_shot(device: "_Device", window: int | None) -> tuple[str, int, str]:
    """截图 → `(稳定路径, 字节数, mime)`。

    先落临时件（字节由 `device.shot` 写进去），认完魔数再搬进**会话的 `cu/shot-<hash>.<ext>`**（有会话时）——
    路径只用来交给宿主的 `attachments`（正文不回它；`$TMPDIR` 会被系统清，会话目录不会），
    内容寻址，静止画面连拍只会存一份。没有会话目录（一次性模式）就留在临时目录。

    **只负责「拿到那一把字节」**：会话副本（`<会话>/files/file-<hash>`）、上传 / 内联都由 pie 做
    （把路径放进头区的 `attachments` 键，`Session::settle_output` 接住）。
    """
    fd, tmp = tempfile.mkstemp(prefix="pie-cu-shot-", suffix=".jpg")
    os.close(fd)
    try:
        size = device.shot(Path(tmp), window)
        head = Path(tmp).read_bytes()[:8]
    except BaseException:
        # `device.shot` 失败时**不往 `local_path` 写东西**（校验不过就不落盘）——
        # 这里只是把 `mkstemp` 建出来的空文件删掉（`missing_ok`：别让删除失败盖掉真正的错误）。
        Path(tmp).unlink(missing_ok=True)
        raise
    # onscreen 默认 JPEG（PNG 编码要 ~2s 且阻塞主线程）；按魔数认一下，别把 png 当 jpg
    mime = "image/png" if head.startswith(b"\x89PNG") else "image/jpeg"
    ext = ".png" if mime == "image/png" else ".jpg"
    base = os.environ.get("PIE_SESSION_DIR")
    if not base:
        final = Path(tmp).with_suffix(ext)
        os.replace(tmp, final)
        return str(final), size, mime
    data = Path(tmp).read_bytes()
    path = Path(base) / TREE_DIRNAME / (
        "shot-%s%s" % (hashlib.sha256(data).hexdigest()[:16], ext))
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.replace(tmp, path)  # 同内容同名 → 字节一模一样，直接替换无害
    except OSError:
        # 跨文件系统（`$TMPDIR` 常在别的盘）：换成写 + 删临时件
        path.write_bytes(data)
        Path(tmp).unlink(missing_ok=True)
    return str(path), size, mime


class _Device:
    """`hdc` 的唯一出口：argv 怎么拼、超时多久、失败怎么报，都在这一处。"""

    def __init__(
        self,
        hdc: str = DEFAULT_HDC,
        target: str = "",
        onscreen: str = DEFAULT_ONSCREEN,
        timeout: int = DEFAULT_TIMEOUT,
    ) -> None:
        self.bin = hdc or DEFAULT_HDC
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
        """截图 → 一份字节写进 `local_path`，返回字节数。

        ⚠ **不走 `onscreen shot --stdout`**：`hdc shell` 的 stdout 是按文本处理的通道，原始二进制
        会被砸（实测 767 KB 的 JPEG 只回来几百字节乱码）。改走「设备侧落文件 → `base64 -w0` →
        本地解码」：base64 是 ASCII，这条路逐字节无损，而且**不把本地路径交给 hdc**
        （WSL + `hdc.exe` 下 `file recv` 的本地路径要 `wslpath` 转换）。
        """
        remote = "/data/local/tmp/pie-cu-shot-%d-%s.jpeg" % (os.getpid(), os.urandom(4).hex())
        # `--format jpeg` 显式给：不给时 onscreen 按 `-o` 后缀推断（默认 png，编码要 ~2s 且阻塞主线程）
        args = [self.binary, "shot", "--format", "jpeg", "-o", remote]
        command = " ".join(shlex.quote(a) for a in args + (["-w", str(window)] if window else []))
        try:
            # ① 截到设备上的临时件（onscreen 把结果 / 失败理由写在输出里：成功是
            #    `已写入 …（N 字节）`，失败（如 `window not found`）也是 exit 0 —— 别信 exit code）
            shot_text = self.shell(command).strip()
            # ② 取回 + 删设备件：一条命令里跑完，base64 落在 stdout
            text = self.shell(
                "base64 -w0 %s; rm -f %s" % (shlex.quote(remote), shlex.quote(remote)))
        except BaseException:
            # 设备命令失败也别留垃圾（删不掉不影响真正的错误）
            try:
                self.shell("rm -f " + shlex.quote(remote))
            except RuntimeError:
                pass
            raise
        try:
            data = base64.b64decode(text.strip(), validate=True)
        except Exception:
            # 拿回来的不是 base64：多半是设备上没这个文件（截图失败）——把**两段输出**都带上，
            # 真正的原因（`window not found` / 熄屏 …）在截图那一段里。
            raise RuntimeError(
                "截图没取回字节：截图命令说「%s」，取回的是「%s」"
                % (shot_text[:120], text.strip()[:120])
            ) from None
        # 完整性的唯一判据（当初只看 `size < 1024`，才把 1243 字节的乱码放了过去）：
        # 头是魔数、尾是结尾标记。PNG 留一条退路，虽然现在只截 jpeg。
        if not ((data.startswith(b"\xff\xd8\xff") and data.endswith(b"\xff\xd9"))
                or (data.startswith(b"\x89PNG") and b"IEND" in data[-16:])):
            raise RuntimeError(
                "截图不是一张完整的图片（%d 字节，头 %s，尾 %s）"
                % (len(data), data[:4].hex(), data[-2:].hex()))
        local_path.parent.mkdir(parents=True, exist_ok=True)
        local_path.write_bytes(data)
        return len(data)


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
        body = body.strip() + "\n"
        path = _stash_tree(body)
        return "[dump] %d 行，%d 字节 → %s（用 read 看，可按 offset/limit 分页）" % (
            body.count("\n"), len(body.encode("utf-8")), path)
    if action == "SCREENSHOT":
        window = int(item["window"]) if item.get("window") is not None else None
        path, size, _mime = _stash_shot(device, window)
        shots.append(path)
        kind = "窗口 %d" % window if window is not None else "整屏"
        # 编号数的是「本次调用里的第几张图」，不是动作序号：附件是按出现顺序排的，
        # 模型靠这个号把图与正文行对上。**只给前面这一段**（张号 + 范围 + 字节数）：
        # 本地路径不进正文（路径对模型没用，只会每次白占一行上下文；图已经作为附件送到了）。
        return "[screenshot] 第 %d 张 · %s（%d 字节）" % (len(shots), kind, size)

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
        _cfg(config, "hdc", DEFAULT_HDC),
        _cfg(config, "target", ""),
        _cfg(config, "onscreen", DEFAULT_ONSCREEN),
        _cfg(config, "timeout", DEFAULT_TIMEOUT),
    )
    lines: list[str] = []
    shots: list[str] = []  # 截图的临时文件（最后进头区的 `attachments`）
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
    # 不塞自定义头区：正文里已经有一行一个动作的结果（`saved` / `status` / `attachments`
    # 这些**宿主自己会加**的键才算信息，见 `docs/tool-contract.md §8.2`）。
    reply: dict[str, Any] = {"body": "\n".join(lines)}
    if shots:
        # `attachments` 是宿主消费的键：单张给字符串，多张给数组
        reply["attachments"] = shots[0] if len(shots) == 1 else shots
    return reply


def main(argv: list[str]) -> int:
    if "--schema" in argv:
        # 一行 JSON（与 `src/tools/bintool.rs` 的探针约定一致：stdout 一行、exit 0、无副作用）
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
