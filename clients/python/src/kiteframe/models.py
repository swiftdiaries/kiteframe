from __future__ import annotations

import math
import os
import re
from collections.abc import Mapping
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from pathlib import Path
from types import MappingProxyType
from typing import Any, Literal, TypeAlias, cast, get_args
from uuid import UUID

Primitive: TypeAlias = str | int | float | bool | None
Capability: TypeAlias = Literal[
    "mcp_unknown", "read_data", "write_data", "network", "filesystem"
]
PermissionChoice: TypeAlias = Literal[
    "allow-once", "allow-session", "deny-once", "deny-session"
]
RunState: TypeAlias = Literal[
    "runnable",
    "running",
    "waiting_for_answer",
    "waiting_for_permission",
    "outcome_unknown",
    "completed",
    "failed",
    "cancelled",
]
AssignmentPhase: TypeAlias = Literal["sleeping", "observing", "met", "stopped", "expired"]
Verdict: TypeAlias = Literal["satisfied", "unsatisfied"]


class KiteframeError(RuntimeError):
    """Base class for client, protocol, and bundled-harness failures."""


class BinaryError(KiteframeError):
    """The bundled harness cannot be resolved or inspected."""


class VersionMismatchError(BinaryError):
    """The client and harness versions aren't exactly compatible."""


class TransportError(KiteframeError):
    """An established ACP transport failed."""


class AuthenticationError(TransportError):
    def __init__(self, status_code: int, message: str) -> None:
        self.status_code = status_code
        super().__init__(message)


class RpcError(KiteframeError):
    def __init__(self, code: int, message: str, data: object | None = None) -> None:
        self.code = code
        self.data = data
        super().__init__(f"JSON-RPC {code}: {message}")


class ApplicationError(RpcError):
    """The harness refused a request with a stable code, such as ``persistent_agent_required``."""

    def __init__(self, code: int, message: str, data: object, kiteframe_code: str) -> None:
        self.kiteframe_code = kiteframe_code
        super().__init__(code, f"{message} ({kiteframe_code})", data)


class IdempotencyConflictError(ApplicationError):
    """A request reused an idempotency key with different content."""


def rpc_error(code: int, message: str, data: object | None) -> RpcError:
    """Builds the most specific error for a JSON-RPC error response."""
    kiteframe_code = data.get("kiteframe_code") if isinstance(data, Mapping) else None
    if not isinstance(kiteframe_code, str):
        return RpcError(code, message, data)
    if kiteframe_code == "idempotency_conflict":
        return IdempotencyConflictError(code, message, data, kiteframe_code)
    return ApplicationError(code, message, data, kiteframe_code)


@dataclass(frozen=True)
class HarnessConfig:
    database_url: str
    principal: str
    responses_base_url: str
    responses_api_key: str = field(repr=False)
    responses_model: str
    working_directory: str | os.PathLike[str] = field(default_factory=Path.cwd)
    enable_acp_v2: bool = False
    startup_timeout: float = 10.0

    def __post_init__(self) -> None:
        required = {
            "database_url": self.database_url,
            "principal": self.principal,
            "responses_base_url": self.responses_base_url,
            "responses_api_key": self.responses_api_key,
            "responses_model": self.responses_model,
        }
        empty = [name for name, value in required.items() if not value]
        if empty:
            raise ValueError(f"HarnessConfig values must not be empty: {', '.join(empty)}")
        if self.startup_timeout <= 0:
            raise ValueError("startup_timeout must be positive")
        object.__setattr__(self, "working_directory", Path(self.working_directory).resolve())

    def environment(self) -> dict[str, str]:
        environment = os.environ.copy()
        environment.update(
            {
                "KITEFRAME_DATABASE_URL": self.database_url,
                "KITEFRAME_PRINCIPAL": self.principal,
                "KITEFRAME_RESPONSES_BASE_URL": self.responses_base_url,
                "KITEFRAME_RESPONSES_API_KEY": self.responses_api_key,
                "KITEFRAME_RESPONSES_MODEL": self.responses_model,
                "KITEFRAME_ENABLE_ACP_V2": "true" if self.enable_acp_v2 else "false",
            }
        )
        environment.pop("KITEFRAME_BIND", None)
        environment.pop("KITEFRAME_BEARER_TOKEN", None)
        environment.pop("KITEFRAME_BEARER_BINDINGS", None)
        return environment


@dataclass(frozen=True)
class OneOfPrimitive:
    values: tuple[Primitive, ...]

    def __post_init__(self) -> None:
        object.__setattr__(self, "values", tuple(self.values))
        if not self.values:
            raise ValueError("oneOf must contain at least one primitive")
        for value in self.values:
            if not isinstance(value, (str, int, float, bool)) and value is not None:
                raise TypeError("oneOf values must be JSON primitives")
            if isinstance(value, float) and not math.isfinite(value):
                raise ValueError("oneOf numbers must be finite")

    def to_json(self) -> list[Primitive]:
        return list(self.values)


@dataclass(frozen=True)
class CapabilityTarget:
    names: tuple[Capability, ...]

    def __post_init__(self) -> None:
        object.__setattr__(self, "names", _validated_names(self.names))
        supported = {"mcp_unknown", "read_data", "write_data", "network", "filesystem"}
        if any(name not in supported for name in self.names):
            raise ValueError("policy target contains an unsupported capability")

    def to_json(self) -> dict[str, object]:
        return {"type": "capability", "names": list(self.names)}


@dataclass(frozen=True)
class ToolTarget:
    names: tuple[str, ...]

    def __post_init__(self) -> None:
        object.__setattr__(self, "names", _validated_names(self.names))

    def to_json(self) -> dict[str, object]:
        return {"type": "tool", "names": list(self.names)}


def _validated_names(names: tuple[str, ...]) -> tuple[str, ...]:
    normalized = tuple(names)
    if not normalized or any(not name for name in normalized):
        raise ValueError("policy targets must contain non-empty names")
    if len(set(normalized)) != len(normalized):
        raise ValueError("policy target names must be unique")
    return normalized


@dataclass(frozen=True)
class PolicyRule:
    rule_id: str
    effect: Literal["permit", "forbid"]
    target: CapabilityTarget | ToolTarget
    input: Mapping[str, OneOfPrimitive] = field(default_factory=dict)

    def __post_init__(self) -> None:
        if not self.rule_id:
            raise ValueError("rule_id must not be empty")
        if self.effect not in ("permit", "forbid"):
            raise ValueError("effect must be permit or forbid")
        object.__setattr__(self, "input", MappingProxyType(dict(self.input)))

    def to_json(self) -> dict[str, object]:
        return {
            "rule_id": self.rule_id,
            "effect": self.effect,
            "target": self.target.to_json(),
            "input": {pointer: constraint.to_json() for pointer, constraint in self.input.items()},
        }


@dataclass(frozen=True)
class SessionPolicy:
    version: Literal[1]
    rules: tuple[PolicyRule, ...]

    def __post_init__(self) -> None:
        if self.version != 1:
            raise ValueError("only session policy version 1 is supported")
        object.__setattr__(self, "rules", tuple(self.rules))
        rule_ids = [rule.rule_id for rule in self.rules]
        if len(set(rule_ids)) != len(rule_ids):
            raise ValueError("session policy rule IDs must be unique")

    def to_json(self) -> dict[str, object]:
        return {"version": self.version, "rules": [rule.to_json() for rule in self.rules]}


@dataclass(frozen=True)
class PublishedWorkflow:
    id: UUID
    name: str
    version: int
    definition_hash: str

    @classmethod
    def from_json(cls, value: Mapping[str, Any]) -> PublishedWorkflow:
        return cls(
            id=UUID(str(value["id"])),
            name=str(value["name"]),
            version=int(value["version"]),
            definition_hash=str(value["definitionHash"]),
        )


@dataclass(frozen=True)
class Run:
    id: UUID
    session_id: UUID
    workflow_name: str
    version: int
    state: RunState
    revision: int
    output: Any
    """The workflow's JSON result; None until the run completes."""
    failure: Any
    """The stored JSON failure, such as ``{"code": "model_turn_limit_exceeded"}``;
    None unless the run failed."""

    @classmethod
    def from_json(cls, value: Mapping[str, Any]) -> Run:
        return cls(
            id=UUID(str(value["id"])),
            session_id=UUID(str(value["sessionId"])),
            workflow_name=str(value["workflowName"]),
            version=int(value["version"]),
            state=cast(RunState, value["state"]),
            revision=int(value["revision"]),
            output=value["output"],
            failure=value["failure"],
        )


@dataclass(frozen=True)
class Observation:
    """A connector's latest verdict on one condition."""

    id: UUID
    generation: int
    verdict: Verdict
    facts: Any
    observed_at: datetime

    @classmethod
    def from_json(cls, value: object) -> Observation:
        value = _object(value, "observation")
        return cls(
            id=UUID(_string(value["id"], "observation id")),
            generation=_integer(value["generation"], "observation generation"),
            verdict=cast(Verdict, _member(value["verdict"], get_args(Verdict), "verdict")),
            facts=value["facts"],
            observed_at=_parse_timestamp(value["observedAt"]),
        )


@dataclass(frozen=True)
class AssignmentCondition:
    """One line of the agent's goal block, such as ``merged``."""

    condition: str
    evidence_type: str
    last_observation: Observation | None

    @classmethod
    def from_json(cls, value: object) -> AssignmentCondition:
        value = _object(value, "condition")
        observation = value["lastObservation"]
        return cls(
            condition=_string(value["condition"], "condition name"),
            evidence_type=_string(value["evidenceType"], "evidence type"),
            last_observation=None if observation is None else Observation.from_json(observation),
        )


@dataclass(frozen=True)
class Assignment:
    """An agent declared without ``->``, watched until its goal conditions are met."""

    id: UUID
    agent_name: str
    agent_version: int
    input: Mapping[str, Any]
    phase: AssignmentPhase
    generation: int
    """Counts wakes; each wake observes every condition again."""
    next_wake_at: datetime
    deadline_at: datetime
    conditions: tuple[AssignmentCondition, ...]
    created_at: datetime

    @classmethod
    def from_json(cls, value: Mapping[str, Any]) -> Assignment:
        execution = _object(value["execution"], "assignment execution")
        agent = _object(execution["agent"], "assignment agent")
        target = _object(execution["target"], "assignment target")
        if target.get("type") != "agent_input":
            raise TransportError("assignment target must be the agent input")
        conditions = value["conditions"]
        if not isinstance(conditions, list):
            raise TransportError("assignment conditions must be a list")
        return cls(
            id=UUID(_string(execution["id"], "assignment id")),
            agent_name=_string(agent["name"], "agent name"),
            agent_version=_integer(agent["version"], "agent version"),
            input=MappingProxyType(dict(_object(target["input"], "assignment input"))),
            phase=cast(
                AssignmentPhase,
                _member(value["phase"], get_args(AssignmentPhase), "assignment phase"),
            ),
            generation=_integer(value["generation"], "assignment generation"),
            next_wake_at=_parse_timestamp(value["nextWakeAt"]),
            deadline_at=_parse_timestamp(value["deadlineAt"]),
            conditions=tuple(AssignmentCondition.from_json(item) for item in conditions),
            created_at=_parse_timestamp(execution["createdAt"]),
        )


def _object(value: object, what: str) -> Mapping[str, Any]:
    if not isinstance(value, Mapping):
        raise TransportError(f"{what} must be an object")
    return cast(Mapping[str, Any], value)


def _string(value: object, what: str) -> str:
    if not isinstance(value, str):
        raise TransportError(f"{what} must be a string")
    return value


def _integer(value: object, what: str) -> int:
    if type(value) is not int:
        raise TransportError(f"{what} must be an integer")
    return value


def _member(value: object, allowed: tuple[str, ...], what: str) -> str:
    if value not in allowed:
        raise TransportError(f"{what} is unknown: {value!r}")
    return cast(str, value)


# The harness writes timestamps with Rust's `time` Display, such as
# `2026-12-29 9:05:03.5 +05:30:00`: the hour is not padded, the fraction has 1 to 9 digits,
# and the offset has seconds.
_TIMESTAMP = re.compile(
    r"(\d{4})-(\d{2})-(\d{2}) (\d{1,2}):(\d{2}):(\d{2})\.(\d{1,9}) ([+-])(\d{2}):(\d{2}):(\d{2})",
    re.ASCII,
)


def _parse_timestamp(value: object) -> datetime:
    match = _TIMESTAMP.fullmatch(value) if isinstance(value, str) else None
    if match is None:
        raise TransportError(f"timestamp is malformed: {value!r}")
    year, month, day, hour, minute, second = (int(part) for part in match.group(1, 2, 3, 4, 5, 6))
    sign = -1 if match.group(8) == "-" else 1
    offset_hours, offset_minutes, offset_seconds = (int(part) for part in match.group(9, 10, 11))
    if offset_minutes > 59 or offset_seconds > 59:
        # timedelta would carry them into the next unit instead of failing.
        raise TransportError(f"timestamp offset is out of range: {value!r}")
    offset = timedelta(hours=offset_hours, minutes=offset_minutes, seconds=offset_seconds)
    microsecond = int(match.group(7)[:6].ljust(6, "0"))
    try:
        return datetime(
            year, month, day, hour, minute, second, microsecond, tzinfo=timezone(sign * offset)
        )
    except ValueError as error:
        raise TransportError(f"timestamp is out of range: {value!r}") from error


@dataclass(frozen=True)
class RunEvent:
    sequence: int
    kind: str
    metadata: Mapping[str, Any]
    created_at: str

    @classmethod
    def from_json(cls, value: Mapping[str, Any]) -> RunEvent:
        metadata = value.get("metadata")
        if not isinstance(metadata, Mapping):
            raise TransportError("run event metadata must be an object")
        return cls(
            sequence=int(value["sequence"]),
            kind=str(value["kind"]),
            metadata=MappingProxyType(dict(metadata)),
            created_at=str(value["createdAt"]),
        )


@dataclass(frozen=True)
class EventPage:
    events: tuple[RunEvent, ...]
    cursor: int


@dataclass(frozen=True)
class PermissionOption:
    option_id: PermissionChoice
    name: str
    kind: str


@dataclass(frozen=True)
class PermissionRequest:
    session_id: UUID
    options: tuple[PermissionOption, ...]
    context: Mapping[str, Any]

    @classmethod
    def from_json(cls, value: Mapping[str, Any]) -> PermissionRequest:
        raw_options = value.get("options")
        if not isinstance(raw_options, list):
            raise TransportError("permission request options must be a list")
        options = tuple(
            PermissionOption(
                option_id=cast(PermissionChoice, option["optionId"]),
                name=str(option.get("name", option["optionId"])),
                kind=str(option.get("kind", "")),
            )
            for option in raw_options
            if isinstance(option, Mapping)
        )
        return cls(
            session_id=UUID(str(value["sessionId"])),
            options=options,
            context=MappingProxyType(dict(value)),
        )
