"""pie `repl` 工具的驱动：一个**长活**的 IPython，用「一行一条 JSON」跟 Rust 侧说话。

由 `host.rs` 以 `python -X utf8 -u -c <本文件内容>` 启动；协议（与 `host.rs` 对齐）：

    发（首行）: {"ready": true}                       ← 清单（告诉对端「驱动起来了」，还能顺便报版本）
    收      : {"id": N, "code": "…"}
    发      : {"id": N, "stdout":…, "stderr":…, "error":…, "images":[…]}

宿主可选传入 result_var，单元格完成后从命名空间取走对应的 JSON 值，通过 result 返回。

**帧里的 `id` 原样回写**（对端靠它对上请求）；JSON 自己会把换行转义掉，所以「一行一帧」安全。

parent 一死，stdin 就 EOF → 本进程自杀（孤儿进程防护）。
"""

import glob
import hashlib
import io
import json
import os
import sys
import tempfile
import time
import traceback

# 协议走真 stdin/stdout 的 **fd 副本**；把 sys.stdin 换成空的，让用户代码里的 input()
# 得到 EOF，而不是把协议字节吃掉。
proto_in = os.fdopen(os.dup(sys.stdin.fileno()), "r", encoding="utf-8", buffering=1)
proto_out = os.fdopen(os.dup(sys.stdout.fileno()), "w", encoding="utf-8", buffering=1)
# 原生扩展和子进程直接读写 fd 0/1，不能让它们抢读请求或把输出混进 JSON 帧。
with open(os.devnull, "rb") as _null:
    os.dup2(_null.fileno(), 0)
os.dup2(2, 1)
sys.stdin = io.StringIO("")


def _no_input(*_args, **_kwargs):
    raise RuntimeError("本 REPL 没有终端，不支持交互式 input()；请把输入写死在代码里")


import builtins

builtins.input = _no_input

from IPython.core.interactiveshell import InteractiveShell
from IPython.utils.capture import capture_output

shell = InteractiveShell.instance()
try:
    shell.history_manager.enabled = False  # 不往 ~/.ipython 写历史
except Exception:
    pass
# 末表达式的展示：去掉 "Out[n]: " 前缀（正文 repr 仍会写进 stdout）——模型读起来干净。
shell.displayhook.write_output_prompt = lambda: None
# 关掉 IPython 自带的带色 traceback 打印：异常由我们统一成一份纯文本（见下）。
shell.showtraceback = lambda *_args, **_kwargs: None

# ---------------------------------------------------------------- 图像捕获（matplotlib）
#
# 图落到哪个目录：Rust 侧用 `PIE_REPL_IMAGE_DIR` 指定（缺省用系统临时目录）。
_IMAGE_DIR = os.environ.get("PIE_REPL_IMAGE_DIR") or os.path.join(
    tempfile.gettempdir(), "pie-repl-images"
)
try:
    os.makedirs(_IMAGE_DIR, exist_ok=True)
    # 顺手清掉一小时之前的旧图：会话一多，这里就是个垃圾场。
    _cutoff = time.time() - 3600
    for _f in glob.glob(os.path.join(_IMAGE_DIR, "*")):
        if not _f.endswith((".png", ".jpg")):
            continue
        try:
            if os.path.getmtime(_f) < _cutoff:
                os.remove(_f)
        except OSError:
            pass
except OSError:
    _IMAGE_DIR = None

# 本次执行产出的图（每轮开始清空；帧里带给 Rust 侧）。
_images = []
# 每个 figure 上一次上报时的内容指纹：替「抓完就 close」做去重（见 `_capture_figures`）。
_last_png_hash = {}


def _capture_figures():
    """把**内容变了的** matplotlib figure 存成 PNG。

    为什么在 `post_execute` 扫、而不去 patch `plt.show`：无显示后端下 `show()` 是 no-op，
    而用户往往在**同一个 cell** 里 `import` + `plot` + `show` —— 执行前 patch 来不及。
    执行后扫「还没关掉的 figure」则一定抓得到（`show()` 在 Agg 下不会关它们）。

    去重靠内容 hash，**不**用 `plt.close("all")`：close 会把 figure 从 pyplot 注销
    （对象还在用户命名空间里，所以照常能改），于是**跨 cell 增量改同一个 `fig`**
    （`fig, ax = plt.subplots()` 之后几个 cell 慢慢加图层）就再也不会被 `get_fignums()`
    看到 —— 图变了却不上报，画布一直显示旧图。
    代价：figure 不再自动关闭（长会话里画很多张会堆着，matplotlib 到 20 张时自己会警告）。
    """
    if _IMAGE_DIR is None:
        return
    plt = sys.modules.get("matplotlib.pyplot")
    if plt is None:
        return
    try:
        nums = plt.get_fignums()
    except Exception:
        return
    for n in nums:
        try:
            fig = plt.figure(n)
            buf = io.BytesIO()
            fig.savefig(buf, format="png", dpi=110)
            data = buf.getvalue()
            digest = hashlib.sha256(data).hexdigest()
            if _last_png_hash.get(n) == digest:
                continue  # 这个 figure 自上次上报后没变 → 不重复上报
            path = os.path.join(_IMAGE_DIR, f"fig-{int(time.time() * 1000)}-{n}.png")
            with open(path, "wb") as fh:
                fh.write(data)
            _images.append(path)
            _last_png_hash[n] = digest
        except Exception:
            pass


try:
    shell.events.register("post_execute", _capture_figures)
except Exception:
    pass  # 老版本 IPython 没有 events 就放弃（图就看不到，但工具照常工作）


# ---------------------------------------------------------------- 历史即数据
#
# `history()`：把**本会话的转录**变成解释器里的一份数据。路径走 `PIE_TRANSCRIPT`，
# 指向**活的 `session.jsonl`**（2026-11-24 起每事件落盘）—— 临时会话没有它，那就读不到（空列表）。
# 压缩指针默认展开：那正是它存在的理由（压缩之后模型的历史里已经没有那些代码块了）。
_TRANSCRIPT = os.environ.get("PIE_TRANSCRIPT") or ""


def _read_records(path, expand=True):
    """V4 日志按父链回放。快照和归档存的是裸消息。"""
    with open(path, "rb") as fh:
        text = fh.read()
    if text.lstrip().startswith(b"["):
        return json.loads(text)
    rows = []
    for line in text.split(b"\n"):
        if not line.strip():
            continue
        try:
            rows.append(json.loads(line))
        except ValueError:
            if text.endswith(line):
                break  # 活日志尚未写完的尾行
            raise
    if not rows or "role" in rows[0]:
        return rows
    if rows[0].get("type") != "session/header" or rows[0].get("format") != 4:
        raise ValueError("需要 v4 session.jsonl")
    by_id = {e["id"]: e for e in rows[1:]}
    chain = []
    leaf = rows[-1]["id"] if by_id else None
    while leaf is not None:
        entry = by_id.pop(leaf)
        chain.append(entry)
        leaf = entry.get("parent_id")
    messages = {}
    for entry in reversed(chain):
        kind = entry["type"]
        if kind == "message/drop":
            del messages[entry["target"]]
        elif kind.startswith("message/"):
            msg = {k: v for k, v in entry.items() if k not in ("id", "parent_id", "timestamp", "type")}
            role = kind.split("/")[1]
            if role == "context":
                msg = dict(role="user", synthetic=True, hidden=not msg["display"],
                           source={"session": "context:" + msg["source"]}, content=msg["text"])
            else:
                msg["role"] = role
                if role == "tool":
                    msg["tool_name"] = msg.pop("name")
                    msg["tool_call_id"] = msg.pop("call_id")
            messages[entry["id"]] = msg
        elif not expand and kind in ("compaction/summary", "compaction/session"):
            keys = list(messages)
            first, last = map(keys.index, entry["range"])
            comp = {k: entry[k] for k in ("path", "folded", "tokens_before") if k in entry}
            comp["kind"] = kind.split("/")[1]
            msg = dict(role="assistant" if comp["kind"] == "summary" else "system",
                       content=entry["text"], compaction=comp)
            items = list(messages.items())
            items[first:last + 1] = [(entry["id"], msg)]
            messages = dict(items)
    return list(messages.values())


def _annotate(msg, turn):
    """每条消息额外带两个东西：`turn`（第几轮）与漏盘全文的路径。"""
    entry = {**msg, "turn": turn}
    if msg.get("spill"):
        entry["full_output_path"] = msg["spill"]
    return entry


def history(expand=True, turn=None):
    """本会话的转录（从快照读，不是解释器里的变量）→ 按原顺序的 list[dict]。

    每条就是会话文件里那条消息（字段名一致，**只在适用的字段才出现**），另加：
      - `turn`：属于第几个用户回合（0 起）
      - `full_output_path`：工具输出被截断/落盘时**全文**的路径（`open(path).read()` 取）
    默认把压缩指针**展开**（`summary` / `session` 归档整段插回来）→ 拿到的是没被压过的完整对话；
    `expand=False` 看原始（压缩后）形态，`turn=2` 只看第 2 轮。
    快照每轮开头重写：含当前这轮的用户输入，不含本轮尚未落盘的消息。没有快照 → 空列表。
    """
    if not _TRANSCRIPT or not os.path.isfile(_TRANSCRIPT):
        return []
    try:
        records = _read_records(_TRANSCRIPT, expand)
    except Exception:
        return []
    out = []
    current = -1
    for msg in records:
        if not isinstance(msg, dict):
            continue
        if msg.get("role") == "user" and not msg.get("synthetic"):
            current += 1
        comp = msg.get("compaction") or {}
        kind, path = comp.get("kind"), comp.get("path")
        if expand and kind in ("summary", "session") and path:
            try:
                archived = _read_records(path)
            except Exception:
                archived = []
            if archived:
                for raw in archived:
                    if isinstance(raw, dict):
                        if raw.get("role") == "user" and not raw.get("synthetic"):
                            current += 1
                        out.append(_annotate(raw, current))
                continue
        out.append(_annotate(msg, current))
    return out if turn is None else [e for e in out if e["turn"] == turn]


shell.user_ns["history"] = history
# 同时同步进 `user_ns_hidden`（IPython 自己的惯例：`exit` / `quit` / `open` 就是这么藏的，
# 好让 `%who` 看不见）—— 它是我们预置的**库函数**，不该跟用户自己的名字混在一起；
# 它仍然可用，发现渠道是工具描述（每次请求都在）。
# ⚠ 只管**显示**：用户写 `history = 5` 照样会盖掉它。
shell.user_ns_hidden["history"] = history


def _send(payload):
    proto_out.write(json.dumps(payload, ensure_ascii=False) + "\n")
    proto_out.flush()


# ---------------------------------------------------------------- 事件（进度 / 流式输出）
#
# 与应答分开：事件帧是 `{"event": …}`，**不带 `id`**（任意多条，不需要谁来等）。
# Rust 侧 `host.rs` 的读线程认出来就转给工具（进度 → 就地刷新的块；流 → 工具行正文）。
def _emit(event, **fields):
    payload = {"event": event}
    payload.update(fields)
    _send(payload)


# ---------------------------------------------------------------- 每格落一条账
#
# 与 `session/state (runtime)` 同一档：**不进 messages**（不会被发给模型），只是“这台解释器跑过
# 什么”的流水 —— `/tab exec` 读它（`Tab::read_new` 认 `owner == "exec"`），`-r` 复盘
# 也能看。写失败就当没写（tab 少几行而已，不该影响执行）。
_last_entry = None


def _append_state(run_dir, record):
    global _last_entry
    path = os.path.join(run_dir, "session.jsonl")
    with open(path, "a+", encoding="utf-8") as fh:
        if not fh.tell():
            header = dict(type="session/header", format=4, id=os.path.basename(run_dir),
                          timestamp=record["timestamp"], cwd=os.getcwd())
            if os.environ.get("PIE_PARENT"):
                header["parent"] = {"session": os.environ["PIE_PARENT"]}
            fh.write(json.dumps(header, ensure_ascii=False) + "\n")
        elif _last_entry is None:
            fh.seek(0)
            header = json.loads(next(fh))
            if header.get("type") != "session/header" or header.get("format") != 4:
                raise ValueError("需要 v4 session.jsonl")
            for line in fh:
                _last_entry = json.loads(line)["id"]
        if _last_entry is not None:
            record["parent_id"] = _last_entry
        fh.write(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n")
    _last_entry = record["id"]


def _log_cell(code, stdout, error, ms):
    run_dir = os.environ.get("PIE_RUN_DIR")
    if not run_dir:
        return
    try:
        os.makedirs(run_dir, exist_ok=True)
        record = {
            "type": "session/state",
            "id": f"{_tool_name}-{time.time_ns()}-{os.getpid()}",
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S"),
            "owner": "exec",
            "data": {
                # 给 `/tab exec` 的渲染留够：200 行代码（含长行）/ 尾巴 50 行输出
                "code": code[:20000],
                "stdout": stdout[-20000:],
                "status": "error" if error else "ok",
                "error": (error or "")[-2000:],
                "ms": ms,
            },
        }
        _append_state(run_dir, record)
    except Exception:
        pass

# 流式输出：把 cell 期间的 stdout/stderr **边跑边**发（节流：>=80ms 或 >=4KB 才发一帧）。
# `capture_output()` 已经把 `sys.stdout` 换成它自己的 StringIO；我们把那层再包一个 tee：
#   写的时候既转给原来的捕获器（最终 payload 仍然是完整文本），又发一帧增量给界面。
_STREAM_EVERY = 0.08
_STREAM_CHUNK = 4096


class _Tee:
    def __init__(self, inner, stream):
        self._inner = inner
        self._stream = stream          # "stdout" / "stderr"
        self._buf = []
        self._size = 0
        self._at = time.monotonic()

    def write(self, s):
        self._inner.write(s)
        self._buf.append(s)
        self._size += len(s)
        now = time.monotonic()
        if self._size >= _STREAM_CHUNK or now - self._at >= _STREAM_EVERY:
            self._flush()
        return len(s)

    def _flush(self):
        if not self._buf:
            return
        chunk = "".join(self._buf)
        self._buf.clear()
        self._size = 0
        self._at = time.monotonic()
        try:
            _emit("stream", stream=self._stream, chunk=chunk)
        except Exception:
            pass  # 管子断了（父退出）→ 静默；真正收尾时会发现 EOF

    def flush(self):
        self._flush()
        try:
            self._inner.flush()
        except Exception:
            pass

    def __getattr__(self, name):
        return getattr(self._inner, name)


# ---------------------------------------------------------------- 账本里的这个节点
#
# 这里**不注入 `p`**（不预建 `pie.Pie`）：要写编排就自己 `import pie`，那是标准 Python SDK。
# 但 `<宿主会话>/children/exec` 仍要能被 `/tab exec`、`/info`、`/task` 认出来 —— 那棵树看的是
# `session/state (runtime)` 记录（见 `crate::tree::runtime`），所以由驱动自己写一条（不依赖 pie 绑定）：
#   - `pid` = 本驱动进程；`inline: true` = 不是能用 `killpg` 调度的 task（`signal()` 会拒）；
#   - `parent` = 宿主会话的逻辑全名（Rust 侧用 `PIE_PARENT` 传进来，树靠它拼层级）。
def _announce():
    run_dir = os.environ.get("PIE_RUN_DIR")
    if not run_dir:
        return
    try:
        os.makedirs(run_dir, exist_ok=True)
        now = int(time.time() * 1000)
        data = {
            "pid": os.getpid(),
            "started": now,
            "mode": "once",
            "prompt": f"{_tool_name}（Python REPL）",
            "inline": True,
        }
        parent = os.environ.get("PIE_PARENT")
        if parent:
            data["parent"] = parent
        record = {
            "type": "session/state",
            "id": f"{_tool_name}-rt-{os.getpid()}-{now}",
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S"),
            "owner": "runtime",
            "data": data,
        }
        _append_state(run_dir, record)
    except Exception:
        pass


_tool_name = os.path.basename(os.environ.get("PIE_RUN_DIR", "")) or "exec"


def emit_image(data):
    """Attach PNG or JPEG bytes to this cell's result."""
    if data.startswith(b"\x89PNG\r\n\x1a\n"):
        suffix = ".png"
    elif data.startswith(b"\xff\xd8\xff"):
        suffix = ".jpg"
    else:
        raise ValueError("expected PNG or JPEG bytes")
    with tempfile.NamedTemporaryFile(dir=_IMAGE_DIR, suffix=suffix, delete=False) as f:
        f.write(data)
    _images.append(f.name)


shell.user_ns["emit_image"] = emit_image

def _host_call(method):
    # The driver runs a single cell at a time. Only that thread owns proto_in.
    proto_out.write(json.dumps({"call": 1, "method": method}) + "\n")
    proto_out.flush()
    reply = json.loads(proto_in.readline())
    if reply.get("call_reply") != 1:
        raise RuntimeError("unexpected host response")
    return reply["result"]


shell.user_ns["_host_call"] = _host_call
# PIE_INIT
_announce()

# CREATE_NO_WINDOW 没有共享控制台。让主线程在下一个 Python 检查点抛出
# KeyboardInterrupt，卡在原生调用时由宿主在宽限期后终止整个 Job。
if os.name == "nt":
    import _thread
    import ctypes
    import threading

    def _listen_for_interrupt():
        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel.CreateEventW.restype = ctypes.c_void_p
        event = kernel.CreateEventW(None, False, False, rf"Local\Pie.Interrupt.{os.getpid()}")
        if not event:
            raise ctypes.WinError(ctypes.get_last_error())

        def listen():
            while kernel.WaitForSingleObject(ctypes.c_void_p(event), -1) == 0:
                _thread.interrupt_main()

        threading.Thread(target=listen, name="pie-interrupt", daemon=True).start()

    _listen_for_interrupt()

# 首行清单放在**准备工作全做完之后**：对端在启动期等它，等不到就把「驱动起不来」
# （缺 IPython / import 报错）当成启动失败 —— 比「起来了但一调就死」清楚得多
# （所以这一行不能摆在文件开头）。
_send({"ready": True, "interrupt_pid": os.getpid()} if os.name == "nt" else {"ready": True})


def _format_exc(exc):
    return "".join(traceback.format_exception(type(exc), exc, exc.__traceback__)).rstrip("\n")


while True:
    line = proto_in.readline()
    if not line:
        break  # 父进程没了 → 退出
    line = line.strip()
    if not line:
        continue
    try:
        request = json.loads(line)
    except Exception:
        continue  # 不是给我们的行（理论上不会发生）
    rid = request.get("id")
    if "transcript" in request:
        _TRANSCRIPT = request["transcript"] or ""
    if "run_dir" in request:
        os.environ["PIE_RUN_DIR"] = request["run_dir"] or ""
    code = request.get("code", "")
    if not isinstance(code, str):
        code = str(code)

    _images.clear()
    _at = time.monotonic()
    try:
        with capture_output() as cap:
            # 把捕获器再包一层：边写边把增量发给界面（最终全文仍来自 cap.*）
            orig_out, orig_err = sys.stdout, sys.stderr
            tee_out, tee_err = _Tee(orig_out, "stdout"), _Tee(orig_err, "stderr")
            sys.stdout, sys.stderr = tee_out, tee_err
            try:
                result = shell.run_cell(code, store_history=not request.get("result_var"))
            finally:
                tee_out._flush()
                tee_err._flush()
                sys.stdout, sys.stderr = orig_out, orig_err
        stdout = cap.stdout
        # display() 的富文本里能取 text/plain 的，也算作输出（图像之类取不到就跳过）。
        for output in getattr(cap, "outputs", []):
            data = output.get("data", {}) if isinstance(output, dict) else {}
            text = data.get("text/plain")
            if text:
                stdout += text if text.endswith("\n") else text + "\n"
        error = None
        for exc in (result.error_before_exec, result.error_in_exec):
            if exc is not None:
                error = _format_exc(exc)
                break
        payload = {
            "stdout": stdout,
            "stderr": cap.stderr,
            "error": error,
            "images": list(_images),
        }
        # 宿主控制单元格可单独取回结构化结果，避免大图混入 stdout 或流式输出。
        if request.get("result_var") and error is None:
            payload["result"] = shell.user_ns.pop(request["result_var"])
    except BaseException as exc:  # KeyboardInterrupt / 驱动自身异常：也要回一帧，别让 Rust 卡住
        payload = {"stdout": "", "stderr": "", "error": _format_exc(exc), "images": []}
    _log_cell(code, payload.get("stdout", ""), payload.get("error"), int((time.monotonic() - _at) * 1000))
    payload["id"] = rid  # 回写请求的 id：对端靠它对上（**必须在 `_send` 之前**）
    _send(payload)
