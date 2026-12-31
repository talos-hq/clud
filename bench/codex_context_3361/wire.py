"""JSON shapes of the 3361 study: synthetic provider traffic and recorded results."""

from __future__ import annotations

from enum import Enum
from typing import Literal, NotRequired, TypedDict

from ci.ci_types import StrIntMap



class RequestKind(Enum):
    MAIN = "main"
    COMPACT_SUMMARY = "compact_summary"
    SIDE_CALL = "side_call"

    def to_wire(self) -> str:
        return self.value


class SweepMode(Enum):
    SMOKE = "smoke"
    FULL = "full"
    BRACKET = "bracket"

    def to_wire(self) -> str:
        return self.value


class Effort(Enum):
    LOW = "low"
    MEDIUM = "medium"
    HIGH = "high"
    XHIGH = "xhigh"
    MAX = "max"
    OTHER = "other"

    def to_wire(self) -> str:
        return self.value


def parse_effort(text: str) -> Effort:
    try:
        return Effort(text)
    except ValueError:
        return Effort.OTHER


class StopReason(Enum):
    TOOL_USE = "tool_use"
    END_TURN = "end_turn"

    def to_wire(self) -> str:
        return self.value


# ---------------------------------------------------------------- both providers


class FileArguments(TypedDict):
    file_path: str


class ErrorDetail(TypedDict):
    type: str
    code: NotRequired[str]
    message: str


class ErrorBody(TypedDict):
    type: NotRequired[Literal["error"]]
    error: ErrorDetail


# ----------------------------------------------------------- Anthropic Messages


class DiscoveryRow(TypedDict):
    id: str
    display_name: str
    type: Literal["model"]


class DiscoveryPage(TypedDict):
    data: list[DiscoveryRow]
    has_more: bool


class MessagesUsage(TypedDict):
    input_tokens: int
    output_tokens: int
    cache_read_input_tokens: NotRequired[int]
    cache_creation_input_tokens: NotRequired[int]


class EmptyInput(TypedDict):
    pass


class TextBlock(TypedDict):
    type: Literal["text"]
    text: str


class ToolUseBlock(TypedDict):
    type: Literal["tool_use"]
    id: str
    name: str
    input: EmptyInput


class MessageBody(TypedDict):
    id: str
    type: Literal["message"]
    role: Literal["assistant"]
    model: str
    content: list[TextBlock]
    stop_reason: str | None
    stop_sequence: NotRequired[None]
    usage: MessagesUsage


class MessageStart(TypedDict):
    type: Literal["message_start"]
    message: MessageBody


class ContentBlockStart(TypedDict):
    type: Literal["content_block_start"]
    index: int
    content_block: TextBlock | ToolUseBlock


class TextDelta(TypedDict):
    type: Literal["text_delta"]
    text: str


class InputJsonDelta(TypedDict):
    type: Literal["input_json_delta"]
    partial_json: str


class ContentBlockDelta(TypedDict):
    type: Literal["content_block_delta"]
    index: int
    delta: TextDelta | InputJsonDelta


class ContentBlockStop(TypedDict):
    type: Literal["content_block_stop"]
    index: int


class StopDelta(TypedDict):
    stop_reason: str
    stop_sequence: None


class MessageDelta(TypedDict):
    type: Literal["message_delta"]
    delta: StopDelta
    usage: NotRequired[MessagesUsage]


class MessageStop(TypedDict):
    type: Literal["message_stop"]


MessagesFrame = (
    MessageStart
    | ContentBlockStart
    | ContentBlockDelta
    | ContentBlockStop
    | MessageDelta
    | MessageStop
)


# ------------------------------------------------------------- OpenAI Responses


class SummaryText(TypedDict):
    type: Literal["summary_text"]
    text: str


class ReasoningItem(TypedDict):
    id: str
    type: Literal["reasoning"]
    summary: list[SummaryText]
    encrypted_content: str


class OutputText(TypedDict):
    type: Literal["output_text"]
    text: str


class MessageItem(TypedDict):
    id: str
    type: Literal["message"]
    role: Literal["assistant"]
    content: list[OutputText]


class FunctionCallItem(TypedDict):
    id: str
    type: Literal["function_call"]
    call_id: str
    name: str
    arguments: str


class ResponseId(TypedDict):
    id: str


class ResponseCreated(TypedDict):
    type: Literal["response.created"]
    response: ResponseId


class OutputItemAdded(TypedDict):
    type: Literal["response.output_item.added"]
    output_index: int
    item: FunctionCallItem


class OutputItemDone(TypedDict):
    type: Literal["response.output_item.done"]
    output_index: int
    item: ReasoningItem | MessageItem | FunctionCallItem


class OutputTextDelta(TypedDict):
    type: Literal["response.output_text.delta"]
    output_index: int
    content_index: int
    delta: str


class ArgumentsDelta(TypedDict):
    type: Literal["response.function_call_arguments.delta"]
    output_index: int
    call_id: str
    delta: str


class CachedTokens(TypedDict):
    cached_tokens: int


class ResponsesUsage(TypedDict):
    input_tokens: int
    output_tokens: int
    input_tokens_details: CachedTokens


class CompletedResponse(TypedDict):
    id: str
    status: Literal["completed"]
    usage: ResponsesUsage


class ResponseCompleted(TypedDict):
    type: Literal["response.completed"]
    response: CompletedResponse


ResponsesFrame = (
    ResponseCreated
    | OutputItemAdded
    | OutputItemDone
    | OutputTextDelta
    | ArgumentsDelta
    | ResponseCompleted
)


class CompactionItem(TypedDict):
    type: Literal["compaction"]
    encrypted_content: str


class CompactReply(TypedDict):
    output: list[CompactionItem]


# --------------------------------------------------------------- sweep results


class RequestRecordWire(TypedDict):
    seq: int
    kind: str
    model: str
    max_tokens: int | None
    effort: str | None
    message_count: int
    tool_count: int
    body_bytes: int
    has_thinking: bool
    has_context_management: bool
    returned_input_tokens: int
    returned_cached_tokens: int
    returned_output_tokens: int
    status: int
    oracle_over_budget: bool
    message_guard_rejected: bool


class SweepCaseWire(TypedDict):
    case_id: str
    model: str
    max_context_tokens: int | None
    auto_compact_window: int | None
    autocompact_pct_override: int | None
    disable_auto_compact: bool
    effort: str | None
    trace_name: str
    oracle_budget: int
    message_guard: int | None
    output_cap: int | None
    true_inputs: list[int]


class CaseResultWire(TypedDict):
    schema: str
    case: SweepCaseWire
    trace_hazard: str
    exit_code: int
    elapsed_ms: int
    main_requests: int
    compact_summary_requests: int
    side_requests: int
    pre_compact_hooks: int
    post_compact_hooks: int
    compact_finished_hooks: int
    proactive_pre_compact: bool
    reactive_pre_compact: bool
    triggered_after_input_tokens: int | None
    pre_compact_messages: int | None
    post_compact_messages: int | None
    post_compact_turns_completed: int
    oracle_over_budget_attempts: int
    message_guard_rejections: int
    max_tokens_sent: list[int]
    requests: list[RequestRecordWire]


class SweepReportWire(TypedDict):
    schema: str
    mode: str
    results: list[CaseResultWire]


# ----------------------------------------------------------- lifecycle results


class UpstreamRecordWire(TypedDict):
    seq: int
    path: str
    model: str
    input_count: int
    input_kinds: StrIntMap
    body_bytes: int
    scope: int | None
    sentinels_present: list[str]
    has_compact_prompt_hint: bool


class BridgeEventWire(TypedDict, total=False):
    """One ``bridge.jsonl`` line, copied whole into the report."""

    event: str


class SwitchDriverWire(TypedDict, total=False):
    """HTTP statuses the A5 driver saw; empty when it never finished."""

    r1_astra: int
    r2_sol_after_reactive_400: int
    precompact_on_sol: int


class ProtocolDriverWire(TypedDict, total=False):
    """What the protocol driver observed; empty when it never finished."""

    child_env: dict[str, str | None]
    registered_hooks: list[str]
    models_status: int
    models_advertised: list[DiscoveryRow]
    a5_turn1_astra: int
    a5_turn2_sol: int
    a5_precompact_on_sol: int
    a5_unknown_model_status: int
    a5_claude_sub_status: int
    c5_postcompact_hook_status: int
    c5_late_finish_status: int
    b3_statuses: dict[str, int]
    c5_clear_status: int
    manual_race: list[int]


class ScenarioWire(TypedDict):
    scenario: str
    exit_code: int
    upstream_records: list[UpstreamRecordWire]


class ClaudeScenarioWire(ScenarioWire):
    compact_calls: int
    responses_calls: int
    bridge_events: NotRequired[list[BridgeEventWire]]


class SwitchScenarioWire(ScenarioWire):
    driver_results: SwitchDriverWire


class ProtocolScenarioWire(ScenarioWire):
    driver_results: ProtocolDriverWire
    bridge_events: list[BridgeEventWire]


class LifecycleReportWire(TypedDict):
    schema: str
    c3_provider_compact_200: ClaudeScenarioWire
    c3_provider_compact_503_fallback: ClaudeScenarioWire
    protocol_driver: ProtocolScenarioWire
    protocol_503: ProtocolScenarioWire
    a5_switch_and_reactive: SwitchScenarioWire
    c6_idle_ticks: ClaudeScenarioWire
