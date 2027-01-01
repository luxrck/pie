"""Discover trusted Python SDK extensions without modifying sys.path."""

from __future__ import annotations

import importlib.util
import os
import sys
from pathlib import Path
from uuid import uuid4

from ._pie_rs import Registry


def discover(dirs):
    for directory in dirs:
        for path in sorted(Path(directory).glob("*.py")):
            if path.name.startswith("_") or not path.is_file():
                continue
            if os.name == "posix" and path.stat().st_mode & 0o111:
                continue  # Executable scripts belong to BinTool.
            yield path


def load(path):
    path = Path(path).resolve()
    name = f"_pie_extension_{uuid4().hex}"
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise ValueError(f"{path}: expected a Python file")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    try:
        spec.loader.exec_module(module)
        registry = module.extension()
        if not isinstance(registry, Registry) or not registry.name:
            raise TypeError("extension() must return a named pie.Registry")
        return registry
    except Exception as exc:
        raise ValueError(f"{path}: {exc}") from exc
    finally:
        sys.modules.pop(name, None)
