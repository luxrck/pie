"""Load the real Python facade against an isolated in-memory native backend."""
from pathlib import Path

__path__.append(str(Path(__file__).resolve().parents[5] / "bindings/python/python/pie"))
