"""Command specification dataclass and lightweight JSON Schema validator (MIT)."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any


@dataclass(frozen=True)
class CommandSpec:
    """Single source of truth for a blender-agent command."""

    name: str
    category: str
    summary: str
    description: str
    params_schema: dict[str, Any]
    result_schema: dict[str, Any]
    examples: list[dict[str, Any]] = field(default_factory=list)
    mutating: bool = True
    returns_image: bool = False

    def mcp_tool_name(self) -> str:
        """MCP tool identifiers use underscores instead of dots."""
        return self.name.replace(".", "_")

    def to_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "mcp_name": self.mcp_tool_name(),
            "category": self.category,
            "summary": self.summary,
            "description": self.description,
            "params_schema": self.params_schema,
            "result_schema": self.result_schema,
            "examples": self.examples,
            "mutating": self.mutating,
            "returns_image": self.returns_image,
        }


def _check_type(value: Any, expected: str | list[str]) -> bool:
    if isinstance(expected, list):
        return any(_check_type(value, t) for t in expected)
    if expected == "null":
        return value is None
    if expected == "boolean":
        return isinstance(value, bool)
    if expected == "integer":
        return isinstance(value, int) and not isinstance(value, bool)
    if expected == "number":
        return isinstance(value, (int, float)) and not isinstance(value, bool)
    if expected == "string":
        return isinstance(value, str)
    if expected == "array":
        return isinstance(value, list)
    if expected == "object":
        return isinstance(value, dict)
    return True


def _validate(value: Any, schema: dict[str, Any], path: str, errors: list[str]) -> None:
    if not isinstance(schema, dict):
        return

    if "anyOf" in schema:
        sub_ok = False
        for branch in schema["anyOf"]:
            branch_errs: list[str] = []
            _validate(value, branch, path, branch_errs)
            if not branch_errs:
                sub_ok = True
                break
        if not sub_ok:
            errors.append(f"{path}: value does not match any allowed schema variant")
        return

    if "oneOf" in schema:
        matches = 0
        for branch in schema["oneOf"]:
            branch_errs = []
            _validate(value, branch, path, branch_errs)
            if not branch_errs:
                matches += 1
        if matches != 1:
            errors.append(f"{path}: value must match exactly one schema variant (matched {matches})")
        return

    expected_type = schema.get("type")
    if expected_type is not None and not _check_type(value, expected_type):
        errors.append(f"{path}: expected type {expected_type}, got {type(value).__name__}")
        return

    if "enum" in schema and value not in schema["enum"]:
        errors.append(f"{path}: value {value!r} must be one of {schema['enum']!r}")
        return

    if isinstance(value, (int, float)) and not isinstance(value, bool):
        if "minimum" in schema and value < schema["minimum"]:
            errors.append(f"{path}: {value} < minimum {schema['minimum']}")
        if "maximum" in schema and value > schema["maximum"]:
            errors.append(f"{path}: {value} > maximum {schema['maximum']}")
        if "exclusiveMinimum" in schema and value <= schema["exclusiveMinimum"]:
            errors.append(f"{path}: {value} <= exclusiveMinimum {schema['exclusiveMinimum']}")
        if "exclusiveMaximum" in schema and value >= schema["exclusiveMaximum"]:
            errors.append(f"{path}: {value} >= exclusiveMaximum {schema['exclusiveMaximum']}")

    if isinstance(value, str):
        if "minLength" in schema and len(value) < schema["minLength"]:
            errors.append(f"{path}: string length {len(value)} < minLength {schema['minLength']}")
        if "maxLength" in schema and len(value) > schema["maxLength"]:
            errors.append(f"{path}: string length {len(value)} > maxLength {schema['maxLength']}")

    if isinstance(value, list):
        if "minItems" in schema and len(value) < schema["minItems"]:
            errors.append(f"{path}: array length {len(value)} < minItems {schema['minItems']}")
        if "maxItems" in schema and len(value) > schema["maxItems"]:
            errors.append(f"{path}: array length {len(value)} > maxItems {schema['maxItems']}")
        item_schema = schema.get("items")
        if isinstance(item_schema, dict):
            for idx, item in enumerate(value):
                _validate(item, item_schema, f"{path}[{idx}]", errors)
        elif isinstance(item_schema, list):
            for idx, (item, sub) in enumerate(zip(value, item_schema)):
                _validate(item, sub, f"{path}[{idx}]", errors)

    if isinstance(value, dict):
        props = schema.get("properties") or {}
        for req_key in schema.get("required") or []:
            if req_key not in value:
                errors.append(f"{path}.{req_key}: missing required parameter")
        addl = schema.get("additionalProperties", True)
        for k, v in value.items():
            if k in props:
                _validate(v, props[k], f"{path}.{k}", errors)
            elif addl is False:
                errors.append(f"{path}.{k}: unexpected parameter")
            elif isinstance(addl, dict):
                _validate(v, addl, f"{path}.{k}", errors)


def validate_params(params: Any, schema: dict[str, Any]) -> list[str]:
    """Validate command params against a JSON Schema subset. Returns error list."""
    errors: list[str] = []
    if params is None:
        params = {}
    _validate(params, schema, "params", errors)
    return errors
