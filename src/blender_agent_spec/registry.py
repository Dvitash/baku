"""Auto-discovering single-source-of-truth command spec registry (MIT)."""

from __future__ import annotations

import importlib
import pkgutil
from collections import defaultdict

from . import specs as _specs_pkg
from .schema import CommandSpec


class SpecRegistry:
    def __init__(self) -> None:
        self._specs: dict[str, CommandSpec] = {}
        self._loaded = False

    def register(self, spec: CommandSpec) -> None:
        if spec.name in self._specs and self._specs[spec.name] != spec:
            raise ValueError(f"Duplicate command spec registration: {spec.name}")
        self._specs[spec.name] = spec

    def load_all(self, force: bool = False) -> None:
        if self._loaded and not force:
            return
        for modinfo in sorted(pkgutil.iter_modules(_specs_pkg.__path__), key=lambda m: m.name):
            if modinfo.name.startswith("_"):
                continue
            mod = importlib.import_module(f"{_specs_pkg.__name__}.{modinfo.name}")
            for spec in getattr(mod, "SPECS", ()):
                self.register(spec)
        self._loaded = True

    def get(self, name: str) -> CommandSpec | None:
        self.load_all()
        return self._specs.get(name)

    def get_by_mcp_name(self, mcp_name: str) -> CommandSpec | None:
        self.load_all()
        for spec in self._specs.values():
            if spec.mcp_tool_name() == mcp_name:
                return spec
        return None

    def all(self) -> list[CommandSpec]:
        self.load_all()
        return [self._specs[k] for k in sorted(self._specs)]

    def names(self) -> list[str]:
        self.load_all()
        return sorted(self._specs)

    def by_category(self) -> dict[str, list[CommandSpec]]:
        self.load_all()
        grouped: dict[str, list[CommandSpec]] = defaultdict(list)
        for spec in self.all():
            grouped[spec.category].append(spec)
        return dict(sorted(grouped.items()))


SPEC_REGISTRY = SpecRegistry()
