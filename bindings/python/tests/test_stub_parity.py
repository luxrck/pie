"""存根（`python/pie/_pie_rs.pyi`）↔ Rust `#[pymethods]` 的**方法级**对拍（防漂移）。

为什么要有这条：`_pie_rs.pyi` 是手写的，`src/*.rs` 里增删方法它**不会**自己跟着变。
`test_stub_covers_every_exported_name`（在 `test_bindings.py`）只对类名 / 顶层名字，
方法级一直是空的 —— 历史上加 `Suspend` 忘了同步存根，`import pie` 直接炸。

这里**不编译 Rust、不依赖 `maturin develop`**：

- A 侧：纯文本扫 `src/*.rs` 的 `#[pymethods] impl <Type> { … }`，每个 `fn` 一个 Python 名字
  （`#[new]` → `__new__`，`#[getter] fn x` / `#[setter] fn set_x` → 属性 `x`，
  `#[pyo3(name = "…")]` → 给定名；`#[pyo3(get)]` 的结构体字段也是属性）；
- B 侧：`ast` 解析 `.pyi`（`@property` / `@staticmethod` / `@classmethod` / 多行签名 / `...`
  在语法树上都只是一种声明，`ast` 已经替我们分好）；
- 断言：两边名字集合**完全相等**，差集打印成人能看懂的清单。

另有一条 `test_real_methods_match_the_parsed_pymethods` 用 `dir(pie.<类>)` 交叉校验扫描器
没漏东西 —— 它需要**已构建的扩展**，没构建就 skip（静态那条照跑）。
"""

from __future__ import annotations

import ast
import re
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]  # bindings/python
SRC = ROOT / "src"
STUB = ROOT / "python" / "pie" / "_pie_rs.pyi"

# 存根不承诺的名字：`__repr__` 是调试打印（PyO3 里普遍手写一行），`__module__` 是类型自带的。
_IGNORED = {"__repr__", "__module__"}


def _comparable(name: str) -> bool:
    """算不算「公开面」：私有的（`_set_events_queue` 这类内部口）和 `_IGNORED` 不算。"""
    if name in _IGNORED:
        return False
    # dunder（`__new__` / `__len__` / `__iter__` / `__await__`）算，单下划线的不算
    return not name.startswith("_") or (name.startswith("__") and name.endswith("__"))


# ---------------------------------------------------------------- A 侧：Rust 源码


# `#[pyclass(name = "Pie", module = "pie", …)]`（单行；写成多行的话会漏，那时下面的用例会
# 报「存根有这个类、Rust 侧没有」，是响的，不是静默通过）
_PYCLASS_RE = re.compile(r"#\[pyclass\(([^\]\n]*)\)\]")
_STRUCT_RE = re.compile(r"(?:pub\s+)?struct\s+(\w+)")
_IMPL_RE = re.compile(r"^\s*impl\s+(\w+)")
_FN_RE = re.compile(r"^\s*(?:pub(?:\([\w:]+\))?\s+)?(?:async\s+)?fn\s+(\w+)")
_FIELD_RE = re.compile(r"^\s*(?:pub(?:\([\w:]+\))?\s+)?(\w+)\s*:")


def _attr_text(lines: list[str], i: int) -> tuple[str, int]:
    """把 `#[…]` 属性读成「括号里的文本」，返回 (文本, 属性最后一行的下标)。

    属性可能跨行（`#[pyo3(signature = (…))]` 写得长了就会被 rustfmt 拆开）。
    """
    raw = lines[i].strip()
    while not raw.endswith("]") and i + 1 < len(lines):
        i += 1
        raw += " " + lines[i].strip()
    inner = raw[2:-1] if raw.startswith("#[") and raw.endswith("]") else raw
    return inner.strip(), i


def _attr_key(attr: str) -> str:
    """`getter(x)` → `getter`；`pyo3(signature = (..))` → `pyo3`。"""
    return attr.partition("(")[0].strip()


def _py_name(fn_name: str, attrs: list[str]) -> str:
    """Rust 的 `fn` 名 + 它上面的属性 → Python 侧的名字。"""
    pyo3_name = None
    for attr in attrs:
        key = _attr_key(attr)
        if key == "new":
            return "__new__"
        if key == "getter":
            # `#[getter]` 用函数名；`#[getter(name)]` 用给定名
            return attr.partition("(")[2].rstrip(")").strip() or fn_name
        if key == "setter":
            # PyO3 的约定：`fn set_x` → 属性 `x`（也支持 `#[setter(x)]`）
            explicit = attr.partition("(")[2].rstrip(")").strip()
            if explicit:
                return explicit
            return fn_name[4:] if fn_name.startswith("set_") else fn_name
        if key == "pyo3":
            named = re.search(r'name\s*=\s*"([^"]+)"', attr)
            if named:
                pyo3_name = named.group(1)
    return pyo3_name or fn_name


def _impl_fns(block: list[str]):
    """`impl` 块里逐个 `fn` 吐出去：(函数名, 它上面挂的属性, 是否被 `#[cfg(..)]` 门控)。"""
    pending: list[str] = []
    i = 0
    while i < len(block):
        line = block[i]
        stripped = line.strip()
        if not stripped or stripped.startswith("//"):
            i += 1
            continue
        if stripped.startswith("#["):
            attr, i = _attr_text(block, i)
            pending.append(attr)
            i += 1
            continue
        m = _FN_RE.match(line)
        if m:
            yield m.group(1), pending, any(_attr_key(a) == "cfg" for a in pending)
            pending = []
        else:
            pending = []
        i += 1


def _struct_getters(lines: list[str], start: int) -> set[str]:
    """结构体字段上的 `#[pyo3(get)]`（PyO3 的另一种暴露方式）→ 属性名。"""
    names: set[str] = set()
    i = start
    while i < len(lines) and "{" not in lines[i] and ";" not in lines[i]:
        i += 1
    if i >= len(lines) or ";" in lines[i]:
        return names  # 元组结构体 `struct X(..);`：没有字段可以 `get`
    exposed = False
    i += 1
    while i < len(lines) and lines[i].rstrip() != "}":
        stripped = lines[i].strip()
        if stripped.startswith("#["):
            exposed = bool(re.search(r"\bget\b", stripped))
        else:
            m = _FIELD_RE.match(lines[i])
            if m and exposed:
                names.add(m.group(1))
            exposed = False if m else exposed
        i += 1
    return names


def _scan_rust() -> dict[str, dict[str, bool]]:
    """`{Python 类名: {方法/属性名: 是否被 `#[cfg(..)]` 门控}}`。"""
    texts = [p.read_text(encoding="utf-8") for p in sorted(SRC.glob("*.rs"))]

    # Rust 结构体名 → Python 类名（`#[pyclass(name = "Pie")] pub struct PyPie`）
    pyclass: dict[str, str] = {}
    for text in texts:
        for m in _PYCLASS_RE.finditer(text):
            sm = _STRUCT_RE.search(text, m.end(), m.end() + 400)
            if not sm:
                continue
            named = re.search(r'name\s*=\s*"([^"]+)"', m.group(1))
            pyclass[sm.group(1)] = named.group(1) if named else sm.group(1)

    found: dict[str, dict[str, bool]] = {}

    def add(cls: str, name: str, gated: bool = False) -> None:
        if not _comparable(name):
            return
        names = found.setdefault(cls, {})
        # 同一个名字出现两次（门控 + 不门控）→ 按「不被门控」算
        names[name] = gated if name not in names else (names[name] and gated)

    for text in texts:
        lines = text.splitlines()

        # `#[pymethods] impl PyXxx { … }`
        for i, line in enumerate(lines):
            if line.strip() != "#[pymethods]":
                continue
            j = i + 1
            while j < len(lines) and not _IMPL_RE.match(lines[j]):
                j += 1
            assert j < len(lines), f"`#[pymethods]` 后面没跟上 `impl <Type>`（第 {i + 1} 行）"
            m = _IMPL_RE.match(lines[j])
            assert m is not None
            rust_ty = m.group(1)
            # 块尾：rustfmt 保证顶层收尾的 `}` 在第 0 列（嵌套的都有缩进）
            k = j + 1
            while k < len(lines) and lines[k].rstrip() != "}":
                k += 1
            cls = pyclass.get(rust_ty, rust_ty)
            for fn_name, attrs, gated in _impl_fns(lines[j + 1 : k]):
                add(cls, _py_name(fn_name, attrs), gated)

        # `#[pyclass]` 结构体字段上的 `#[pyo3(get)]`
        for i, line in enumerate(lines):
            if not _PYCLASS_RE.match(line.strip()):
                continue
            sm = _STRUCT_RE.search(line) or _STRUCT_RE.search(
                "\n".join(lines[i + 1 : i + 5])
            )
            if not sm:
                continue
            named = re.search(r'name\s*=\s*"([^"]+)"', line)
            cls = named.group(1) if named else sm.group(1)
            for field in _struct_getters(lines, i):
                add(cls, field)

    return found


# ---------------------------------------------------------------- B 侧：`pie.pyi`


def _stub_classes() -> tuple[dict[str, set[str]], set[str]]:
    """`.pyi` 的 -> (对象类 → 名字集合, 不算对象类的类名)。

    不算对象类的：`TypedDict`（数据形状，Rust 侧没有 pyclass）与异常
    （`create_exception!` 出来的，没有 `#[pymethods]`）。
    """
    tree = ast.parse(STUB.read_text(encoding="utf-8"))
    defs = {n.name: n for n in tree.body if isinstance(n, ast.ClassDef)}

    # 异常：直接继承 `Exception` / `BaseException`，或继承本文件里已经认出来的异常类
    exceptions = {
        name
        for name, node in defs.items()
        if any(
            isinstance(b, ast.Name) and b.id in {"Exception", "BaseException"}
            for b in node.bases
        )
    }
    changed = True
    while changed:
        changed = False
        for name, node in defs.items():
            if name in exceptions:
                continue
            if any(isinstance(b, ast.Name) and b.id in exceptions for b in node.bases):
                exceptions.add(name)
                changed = True

    objects: dict[str, set[str]] = {}
    others: set[str] = set()
    for name, node in defs.items():
        typed_dict = any(
            isinstance(b, ast.Name) and b.id == "TypedDict" for b in node.bases
        )
        if typed_dict or name in exceptions:
            others.add(name)
            continue
        names: set[str] = set()
        for item in node.body:
            if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                # 存根把 `#[new]` 写成 `__init__`（`def __init__(self) -> None: ...`）
                names.add("__new__" if item.name == "__init__" else item.name)
            elif isinstance(item, ast.AnnAssign) and isinstance(item.target, ast.Name):
                # `path: str` 这种属性声明
                names.add(item.target.id)
        objects[name] = {n for n in names if _comparable(n)}
    return objects, others


# ---------------------------------------------------------------- 对拍


def test_stub_matches_pymethods_method_by_method():
    """每个类的方法/属性名，Rust 与存根必须**双向**完全相等。"""
    rust = _scan_rust()
    stub, non_objects = _stub_classes()

    assert rust, "一个 `#[pymethods]` 都没扫到 —— 扫描器坏了（路径或格式变了？）"

    problems: list[str] = []
    for missing in sorted(set(rust) - set(stub) - non_objects):
        problems.append(f"{missing}: Rust 有 `#[pymethods]`，存根里没有这个类")
    for extra in sorted(set(stub) - set(rust)):
        problems.append(f"{extra}: 存根里有这个类，Rust 侧没有 `#[pyclass]` + `#[pymethods]`")

    for cls in sorted(set(rust) & set(stub)):
        only_rust = sorted(set(rust[cls]) - stub[cls])
        only_pyi = sorted(stub[cls] - set(rust[cls]))
        if only_rust:
            problems.append(f"{cls}: Rust 有 pyi 没有: {only_rust}")
        if only_pyi:
            problems.append(f"{cls}: pyi 有 Rust 没有: {only_pyi}")

    assert not problems, "存根与 Rust 漂移了（改 Rust 记得同步 `python/pie/_pie_rs.pyi`）：\n  " + "\n  ".join(
        problems
    )


def test_real_methods_match_the_parsed_pymethods():
    """`dir(pie.<类>)` 与扫描结果互校：扫描器漏扫 / 扫多了都会红。

    需要**已构建的扩展**（`maturin develop`）；没构建就 skip —— 上面那条静态用例不依赖它。
    """
    pie_rs = pytest.importorskip(
        "pie._pie_rs", reason="扩展没构建（先 maturin develop），跳过 dir 交叉校验"
    )
    rust = _scan_rust()
    # `dir(object)` 里有的是每个类型都有的：`__init__` / `__repr__` … 从 dir 看不出暴露没暴露。
    # `__new__` 同理（PyO3 的 `#[new]` 长的就是它）—— 构造器只在 pyi 那侧对拍（见上一条用例）。
    ignored = set(dir(object)) | {"__new__"}

    problems: list[str] = []
    for cls, parsed in sorted(rust.items()):
        real = getattr(pie_rs, cls, None)
        if real is None:
            problems.append(f"{cls}: Rust 侧有 pyclass，扩展里却导不出来")
            continue
        visible = {n for n in set(dir(real)) - ignored if _comparable(n)}
        missed = sorted(visible - set(parsed))
        if missed:
            problems.append(f"{cls}: dir 里有、扫描没扫到: {missed}")
        # `#[cfg(..)]` 门控的（`aturn` / `events` / `turn_future`）：feature 关掉时本来就不在
        extra = sorted(
            {n for n, gated in parsed.items() if not gated and n not in ignored} - visible
        )
        if extra:
            problems.append(f"{cls}: 扫描到了、dir 里没有（扫描器误报？）: {extra}")
        # `#[cfg(..)]` 门控的（`aturn` / `events` / `turn_future`）：feature 关掉时本来就不在

    assert not problems, "扫描器与真实类对不上：\n  " + "\n  ".join(problems)
