"""`computer_use`：一个工具执行 **OSWorld 形状的动作列表**，底层全部走 `onscreen`（设备侧 CLI）。

## 形状：一次给一串动作

和 HM_CUA_Harness 同构 —— 工具只有一个参数 `actions`，每项用 `action_type` 判型
（JSON Schema 的 `oneOf` + `const`），**每个动作只声明自己用得到的参数**：

    {"actions": [
        {"action_type": "MOVE_TO", "x": 1200, "y": 900},
        {"action_type": "CLICK", "x": 1200, "y": 900, "num_clicks": 2},
        {"action_type": "PRESS", "key": "Enter"},
        {"action_type": "WAIT", "seconds": 1}
    ]}

一次多个动作在**同一次设备往返**里跑完（省掉每条命令一次 hdc 启动）；按顺序执行，
中途一个动作出错则整次调用失败（前面的动作已经发生——想「停」就别把后半截放进 `actions`）。

## 动作集合 = OSWorld 的 16 个 + 4 个观察

    MOVE_TO / MOVE_REL / CLICK / DOUBLE_CLICK / RIGHT_CLICK / MOUSE_DOWN / MOUSE_UP /
    DRAG_TO / DRAG_REL / SCROLL / TYPING / PRESS / KEY_DOWN / KEY_UP / HOTKEY / WAIT
    SCREENSHOT / DUMP / WINDOWS / POSITION      （观察类；OSWorld 那套里没有）

    （没有 DONE / FAIL：任务终止不归工具管；真要表达「停」看头区的 `stop` 保留位。）

结构照 HM_CUA_Harness（`actions` 数组 + `action_type` 判型）；字段名沿用 **pyautogui** 的
习惯（`x` / `y` / `button` / `num_clicks` / `dx` / `dy` / `text` / `key` / `keys`），
动作名大小写不敏感（schema 里给的是大写常量，实现里 `.upper()` 兜底）。

## 观察原则（硬性）：控件树优先，截图只当兜底

定位任何元素都**先 `DUMP` 控件树**，按节点 `bounds` 算中心坐标（`x+w/2, y+h/2`）；
**只有**在控件树里确实找不到目标节点时，才回退 `SCREENSHOT`：

- **走控件树**：常规应用与系统 UI —— 树里有 `text` / `id` / `description` / `bundle` 能对上。
- **回退截图**：自绘 / canvas / webview / 游戏这类树里没有可用节点的场景。截图只用来判断
  大致几何位置与可视状态，**别拿它目测精细坐标**（3120x2080 缩过的小字读不准，实测偏 1000+px）。

一次看不全就再 `DUMP`（用 `filter=` 剪枝），不要为了「看得清楚」直接截屏。

## 底层映射

    MOVE_TO(x,y)      → onscreen input move-to x y
    MOVE_REL(dx,dy)   → input query 读光标 → move-to (x+dx, y+dy)   （设备侧没有相对移动）
    CLICK(x,y,b,n)    → onscreen input click x y --button b --times n
    DRAG_TO(x,y)      → onscreen input drag-to x y          （起点 = 当前光标位置）
    DRAG_REL(dx,dy)   → input query 读光标 → drag-to (x+dx, y+dy)
    SCROLL(dy)        → onscreen input scroll dy            （横向暂不支持）
    TYPING(text)      → onscreen input text '…'             （uitest 通道，支持中文）
    PRESS(key,n)      → onscreen input key <key> × n         （一次 hdc 里串 n 条）
    KEY_DOWN/UP(key)  → onscreen input keydown/keyup <key>  （HAP 的 inputEventClient）
    HOTKEY(keys)      → onscreen input combo k1+k2
    SCREENSHOT        → onscreen shot --stdout > 本地文件
    DUMP / WINDOWS / POSITION → onscreen dump（默认 JSON；全文写临时文件，只回路径）/ window list / input query

## 返回（`header!` 头区 + 正文）

    工具返回 `{"body", "header"}`（`pie` 负责把 `header` 渲染成 `header! { … }` 头区）：

    header! { "device": "default", "actions": 2, "took_ms": 812 }

    1. [move_to] (1200, 900)
    2. [click] (1200, 900) button=left times=1

头区是**调用级元数据**（TUI 展示时会被剥掉，模型看得到）：`device`（`_target`，空 = 默认设备）、
`actions`（实际执行了几个）、`took_ms`；`stop` 是保留位（现在没有终止动作，不会出现）。
截图走 `attachments`（宿主要的事件）：那是**给宿主消费的键**，模型看不到，内容却是送到它眼前的图。
正文只放逐动作的结果行。

## 已知限制（设备侧踩出来的，别当 bug）

- **SCROLL 只有纵向**：`uinput -M -s` 是单值刻度。给了非零 `dx` 会明确报错（不静默忽略）。
- **输入法会吃字符键**：焦点在文本框且中文输入法活跃时，`PRESS`/`KEY_DOWN` 的字母键会被 IME
  拿去做拼音。输入文字请一律用 `TYPING`（走 uitest 的提交通道，绕过 IME）。
- **坐标**取自 `DUMP` 返回 JSON 里节点的 `bounds`（中心 = `x+w/2, y+h/2`；0,0 = 左上角）。从截图目测会偏 ——
  3120x2080 的截图经服务端缩放后小字读不准，实测能偏 1000+px。
- **`DUMP` 的树不进正文**：onscreen 的原始 JSON 全文写 `$TMPDIR/pie-cu-dump-*.json`，正文只给路径 + 行数；
  要看就 `read` 它（`read` 自带分页）。树是可再生的，所以不存会话存档。
- 熄屏时 `SCREENSHOT` 会失败 → 先 `bash` 跑 `hdc shell power-shell wakeup`。

## 配置（`~/.pie/config.toml`，下划线开头的键由 pie 注入，不进 schema）

    [tools.computer_use]
    _hdc = "hdc"                            # hdc 可执行文件（在 PATH 里就不用写）
    _target = ""                            # 设备序列号；空 = hdc 的第一个设备
    _onscreen = "/data/local/tmp/onscreen"  # onscreen 在设备上的路径
    _timeout = 60                           # 单次 hdc 调用超时（秒）

截图不自己存：写 `$TMPDIR/pie-cu-shot-*`，路径放进头区的 `attachments` 键交给 pie ——
会话副本（`<会话>/files/file-<hash>.<ext>`）、上传 / 内联都归它（和 `*.sh` 插件同一个 `attachments` 约定）。
"""

from __future__ import annotations

import os
import re
import shlex
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Any

from pie import tool

DEFAULT_ONSCREEN = "/data/local/tmp/onscreen"
DEFAULT_TIMEOUT = 60
#: 鼠标键（onscreen `--button` 认的那几个）
BUTTONS = ("left", "right", "middle", "side", "extra", "forward", "back", "task")


# ---------------------------------------------------------------- JSON Schema

def _simple(action: str, desc: str, props: dict[str, Any] | None = None,
            required: tuple[str, ...] = ()) -> dict[str, Any]:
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
        _simple("SCROLL", "滚轮滚动（只有纵向：dy 正数向后、负数向前）。",
                {"dx": {"type": "integer", "description": "横向滚动（设备不支持，给了会报错）。"},
                 "dy": {"type": "integer", "description": "纵向刻度，正=向后，负=向前。"}}),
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


#: `actions` 的字段 schema：`@tool` 从注解只能推出 `array<object>`，真正的形状（`oneOf` + `const`）
#: 在这一处覆盖（`@tool(parameters={"actions": ACTIONS})`）。
ACTIONS: dict[str, Any] = {
    "type": "array",
    "description": "按顺序执行的动作。",
    "items": {"oneOf": _actions_schema()},
}


DESCRIPTION = (
    "在鸿蒙设备（PC / 模拟器，经 hdc + onscreen）上执行 GUI 动作序列（结构同 HM_CUA_Harness 的\n"
    "`actions` 数组；字段名沿用 pyautogui 习惯，动作名大写）。\n"
    "传 `actions` 数组，每项用 `action_type` 区分，**只给自己用得到的参数**。\n"
    "\n"
    "动作：MOVE_TO(x,y) / MOVE_REL(dx,dy) / CLICK(x,y,button,num_clicks) / DOUBLE_CLICK(x,y) /\n"
    "RIGHT_CLICK(x,y) / MOUSE_DOWN(button) / MOUSE_UP(button) / DRAG_TO(x,y,duration) /\n"
    "DRAG_REL(dx,dy,duration) / SCROLL(dy) / TYPING(text) / PRESS(key,num_presses) /\n"
    "KEY_DOWN(key) / KEY_UP(key) / HOTKEY(keys[]) / WAIT(seconds)\n"
    "\n"
    "观察：SCREENSHOT(window?) / DUMP(window?) / WINDOWS / POSITION\n"
    "SCREENSHOT 截完的图会作为附件交给 pie（头区 `attachments`）：会话里落一份副本，能不能直接看到取决于\n"
    "`[files] api` / `image_fallback`。DUMP 的控件树**不进正文**：全文写临时文件，只回路径 + 行数，用 `read` 看。\n"
    "\n"
    "**观察原则：控件树优先，截图只当兜底。** 定位元素一律先 DUMP，按节点 bounds 算中心坐标；\n"
    "只有控件树里找不到目标节点（自绘 / canvas / webview，树里没有 text/id/desc 能对上）才回退 SCREENSHOT，\n"
    "且截图只用于判断大致几何位置，别拿它目测精细坐标（3120x2080 缩过的小字读不准，实测偏 1000+px）。\n"
    "节奏：DUMP → CLICK/MOVE_TO → DUMP 确认变化。DUMP 的树写在临时文件，用 read 看（自带分页）。\n"
    "输入文字一律用 TYPING（字母键会被中文输入法吃掉）。\n"
    "熄屏时 SCREENSHOT 会失败，先 bash 跑 `hdc shell power-shell wakeup`。"
)


# ---------------------------------------------------------------- 设备侧


def _stash_dump(body: str, suffix: str = ".json") -> str:
    """控件树全文写临时文件，只把路径 + 行数/字节数交回去。

    树动辄几百上千行（338KB 的 JSON 树）：直接放进正文 = 每一次 DUMP 都把全文灌进上下文。
    落成临时文件后模型用 `read` 按需看（`read` 自己分页，带 `lines/total/next` 头区），
    不看就不花 token。

    **内容原样保留**：onscreen 给什么就写什么（默认是 `DumpResult` 的 JSON），不二次加工 ——
    模型在公开数据上见过这种形状，比我们压过的文本更好用。

    放**临时目录**而不是会话目录：这份树是可再生的（再 DUMP 一次就有），不该进会话存档；
    清理靠系统的 `/tmp` 回收。
    """
    text = body.rstrip("\n") + "\n"
    fd, path = tempfile.mkstemp(prefix="pie-cu-dump-", suffix=suffix)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            out.write(text)
    except BaseException:
        os.unlink(path)
        raise
    return "[dump] %s（%d 行，%d 字节）→ 用 read 看（可按 offset/limit 分页）" % (
        path, text.count("\n"), len(text.encode("utf-8")))


def _stash_shot(device: "_Device", window: int | None) -> tuple[str, int, str]:
    """截图写临时文件 → `(路径, 字节数, mime)`。

    **只负责“拿到那一把字节”**：落会话副本、内容寻址命名、0o600、去重、上传 / 内联都由 pie 做
    （把路径放进头区的 `attachments` 键，`Session::settle_output` 接住）。

    放临时目录：图一进 `settle_output` 就会被读走并落成 `<会话>/files/` 的副本，
    这份原件不靠它存档。
    """
    fd, path = tempfile.mkstemp(prefix="pie-cu-shot-", suffix=".jpg")
    os.close(fd)
    try:
        size = device.shot(Path(path), window)
        head = Path(path).read_bytes()[:8]
    except BaseException:
        os.unlink(path)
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

    def __init__(self, hdc: str = "hdc", target: str = "",
                 onscreen: str = DEFAULT_ONSCREEN, timeout: int = DEFAULT_TIMEOUT) -> None:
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
                capture_output=True, text=True, timeout=self.timeout,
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
                    self._argv(["shell", command]), stdout=out,
                    stderr=subprocess.PIPE, timeout=self.timeout,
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
        # **不传 --format**：onscreen 默认回 `DumpResult` 的原始 JSON（pretty）——
        # `{source, window_id, bundle, node_count, root: Node}`，Node 带
        # `index / type / text / id / description / bounds{x,y,w,h} / clickable / long_clickable /
        #  scrollable / enabled / focused / selected / window_id / display_id / bundle / ability / children`。
        # 模型在公开数据上见过这种形状，比我们二次加工的文本更好用；中心 = bounds.x + w/2。
        args = ["dump"]
        if item.get("window") is not None:
            args += ["-w", str(_int(item["window"], "window"))]
        if item.get("filter"):
            # 可选：服务端只回命中节点及其子树
            args += ["--filter", str(item["filter"]).strip()]
        raw = device.onscreen(*args)
        # onscreen 把提示写 stderr（"onscreen: 控件树来源=…"），hdc 把两股流合并了 → 剔掉
        body = "\n".join(l for l in raw.splitlines() if not l.startswith("onscreen: "))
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

    def cursor() -> tuple[int, int]:
        """当前光标位置：设备侧只有绝对坐标命令，相对动作靠它换算成终点。"""
        text = device.onscreen("input", "query")
        found = re.search(r"position:\s*\((-?\d+),\s*(-?\d+)\)", text)
        if not found:
            raise RuntimeError("读不到光标位置: %r" % text.strip())
        return int(found.group(1)), int(found.group(2))

    def drag_to(x: int, y: int) -> None:
        args = ["input", "drag-to", str(x), str(y)]
        seconds = item.get("duration")
        if seconds:
            args += ["--duration", str(int(float(seconds) * 1000))]
        device.onscreen(*args)

    if action == "MOVE_TO":
        x, y = point()
        device.onscreen("input", "move-to", str(x), str(y))
        return "[move_to] (%d, %d)" % (x, y)
    if action == "MOVE_REL":
        dx, dy = offset()
        x, y = cursor()
        device.onscreen("input", "move-to", str(x + dx), str(y + dy))
        return "[move_rel] (%d, %d) + (%d, %d) → (%d, %d)" % (x, y, dx, dy, x + dx, y + dy)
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
        drag_to(x, y)
        return "[drag_to] → (%d, %d)" % (x, y)
    if action == "DRAG_REL":
        dx, dy = offset()
        x, y = cursor()
        drag_to(x + dx, y + dy)
        return "[drag_rel] (%d, %d) + (%d, %d) → (%d, %d)" % (x, y, dx, dy, x + dx, y + dy)
    if action == "SCROLL":
        if item.get("dx"):
            raise RuntimeError(
                "SCROLL 只支持纵向：设备的 uinput 只有单值滚轮刻度（横向轴事件需要 HAP 的 "
                "MouseController，暂未实现）。请改用 dy。"
            )
        amount = _int(item.get("dy") or 0, "dy")
        if amount == 0:
            raise RuntimeError("SCROLL 需要非零的 dy（正=向后，负=向前）")
        device.onscreen("input", "scroll", str(amount))
        return "[scroll] dy=%d" % amount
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


@tool(description=DESCRIPTION, parameters={"actions": ACTIONS})
def computer_use(
    actions: list[dict[str, Any]],
    _hdc: str = "hdc",
    _target: str = "",
    _onscreen: str = DEFAULT_ONSCREEN,
    _timeout: int = DEFAULT_TIMEOUT,
) -> dict[str, Any]:
    """按顺序执行 `actions`；每个动作一行结果。

    返回 `{"body", "header"}`：`header` 是这次调用的元数据（`device` / `actions` / `took_ms`，
    有截图再加 `attachments`）—— 由 pie 渲染成 `header! { … }` 头区；`body` 是逐动作的结果行。

    截图不自己落盘：写临时文件，把路径放进头区的 `attachments` 键交给 pie（会话副本 / 上传 / 内联都归它）。
    `_hdc` / `_target` / `_onscreen` / `_timeout` 是注入参数（`_` 开头 → 不进 schema，由配置给）。
    """
    if not actions:
        raise RuntimeError("actions 是空的")
    device = _Device(_hdc, _target, _onscreen, _timeout)
    started = time.perf_counter()
    lines: list[str] = []
    shots: list[str] = []   # 截图的临时文件（最后进头区的 `attachments`）
    ran = 0          # 实际执行了几个
    for index, item in enumerate(actions, 1):
        if not isinstance(item, dict):
            raise RuntimeError("第 %d 个动作不是对象: %r" % (index, item))
        line = _one(device, item, shots)
        lines.append("%d. %s" % (index, line))
        ran = index
    header: dict[str, Any] = {
        "device": _target or "default",
        "actions": ran,
        "took_ms": int((time.perf_counter() - started) * 1000),
    }
    if shots:
        # `attachments` 是宿主消费的键（与 `*.sh` 插件同一个）：单张给字符串，多张给数组
        header["attachments"] = shots[0] if len(shots) == 1 else shots
    return {"body": "\n".join(lines), "header": header}


def _selftest() -> None:
    """本地冒烟：`python examples/computer_use.py`（需要 hdc + 设备 + 已部署 onscreen）。"""
    run = computer_use.handler  # 未装宿主直接调：`_hdc` 等全用默认值
    for out in (
        run(actions=[{"action_type": "POSITION"}]),
        run(actions=[
            {"action_type": "MOVE_TO", "x": 300, "y": 300},
            {"action_type": "SCROLL", "dy": -1},
            {"action_type": "WAIT", "seconds": 0.2},
        ]),
        run(actions=[{"action_type": "SCREENSHOT"}]),
    ):
        print(out["header"])
        print(out["body"])


if __name__ == "__main__":
    _selftest()
