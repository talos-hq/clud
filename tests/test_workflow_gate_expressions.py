"""Workflow gate complexity guard (GEN-043 / EXPR-001..007, talos-hq/clud#3548).

Enforces the two-stage typed workflow decision budget across ALL workflows
under `.github/workflows/*.yml` (zero workflow or job allowlist gaps):

- EXPR-001 (`max_ops <= 3`): every job `if:` / `outputs:` expression has at
  most 3 total operators (`&&`, `||`, `==`, `!=`, `!`, `<`, `>`, `<=`, `>=`)
  and every step `if:` has at most 3 boolean operators (`&&` / `||`).
- EXPR-002 (no mixed `&&`/`||`): no gate mixes `&&` and `||` in the same
  expression (no precedence ambiguity).
- EXPR-003 (no unguarded multi-`needs` `always()`): a non-terminal/non-gate
  job with >= 2 `needs:` and `always()` must serialize `toJSON(needs)` or be
  an explicit terminal/janitor/gate job.
- EXPR-004 (no duplicated multi-op gates): no workflow repeats the same
  multi-operator (`>= 2` boolean ops) job `if:` expression across multiple jobs.
- EXPR-005 (no raw-context mixing in consumer gates, GEN-043b): non-planner
  consumer job `if:` must not mix `needs.*` with raw GitHub context
  (`github.*`, `vars.*`, `inputs.*`, `secrets.*`) or read `>= 2` distinct raw
  contexts directly.
- EXPR-006 (bounded `timeout-minutes:` and `outputs:`): no job `timeout-minutes:`
  or `outputs:` expression exceeds 3 total operators or mixes `&&` and `||`.
- EXPR-007 (no raw target-triple checks in YAML `if:`): job and step `if:`
  expressions must read typed planner/matrix flags instead of matching raw
  target triples (`x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, etc.).
"""

from __future__ import annotations

import re
from collections import Counter
from dataclasses import dataclass
from pathlib import Path
from typing import cast

import pytest
import yaml

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = REPO_ROOT / ".github" / "workflows"
ALL_WORKFLOWS: tuple[str, ...] = tuple(sorted(path.name for path in WORKFLOWS.glob("*.yml")))

MAX_OPS = 3
MAX_BOOL_OPS = 3

_RAW_CONTEXT_ROOTS: frozenset[str] = frozenset({"github", "vars", "inputs", "secrets"})
_EXPR_BLOCK_RE = re.compile(r"\$\{\{(.*?)\}\}", re.DOTALL)
_TOKEN_RE = re.compile(
    r"'(?:''|[^'])*'"  # single-quoted GHA string literal
    r"|(?P<and>&&)"
    r"|(?P<or>\|\|)"
    r"|(?P<cmp>==|!=|<=|>=|<|>)"
    r"|(?P<not>!)"
    r"|(?P<lparen>\()"
    r"|(?P<rparen>\))"
    r"|(?P<ident>[A-Za-z_][A-Za-z0-9_*-]*(?:\.[A-Za-z0-9_*-]+)*)"
)
_TARGET_TRIPLE_RE = re.compile(
    r"\b(?:x86_64|aarch64|i686|armv7)-"
    r"(?:unknown-linux-(?:gnu|musl)|apple-darwin|pc-windows-(?:msvc|gnu))\b"
)
_GEN043_ALLOW_RE = re.compile(r"ci-lint:\s*allow\s+GEN-043\b")

_PLANNER_EXACT: frozenset[str] = frozenset(
    {
        "plan",
        "planner",
        "route",
        "router",
        "prepare",
        "precheck",
        "preflight",
        "static",
        "gate",
        "ci-mode",
        "path-selection",
        "ci-pre",
        "ci-summary",
        "summary",
        "summarize",
        "full-coverage",
        "ci-ok",
        "cancel-superseded",
        "cache-janitor",
        "queue-cache-janitor",
        "cache-budget",
        "owner-attestation",
        "release-completeness",
    }
)
_PLANNER_SUFFIXES: tuple[str, ...] = (
    "-gate",
    "-plan",
    "-planner",
    "-route",
    "-router",
    "-summary",
    "-janitor",
)
_PLANNER_PREFIXES: tuple[str, ...] = ("plan-", "route-", "gate-")

_TERMINAL_EXACT: frozenset[str] = frozenset(
    {
        "gate",
        "ci-summary",
        "summary",
        "summarize",
        "full-coverage",
        "ci-ok",
        "cache-janitor",
        "queue-cache-janitor",
        "release-completeness",
    }
)
_TERMINAL_SUFFIXES: tuple[str, ...] = ("-gate", "-summary", "-janitor")


@dataclass(frozen=True)
class _Token:
    kind: str
    value: str


_CANONICAL_STAGE2_GATE_CONSUMER_RE = re.compile(
    r"^\s*(?:\$\{\{\s*)?"
    r"always\(\)\s*&&\s*!cancelled\(\)\s*&&\s*"
    r"(?:"
    r"needs\.[A-Za-z0-9_-]+\.outputs\.[A-Za-z0-9_-]+\s*==\s*'true'"
    r"|needs\.(?P<gate>[A-Za-z0-9_-]+)\.result\s*==\s*'success'\s*&&\s*"
    r"fromJSON\(needs\.(?P=gate)\.outputs\.[A-Za-z0-9_-]+(?:\s*\|\|\s*'\{\}')?\)"
    r"\.[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*"
    r")"
    r"(?:\s*\}\})?\s*$"
)


def is_canonical_stage2_gate(raw: object) -> bool:
    if not isinstance(raw, str):
        return False
    return _CANONICAL_STAGE2_GATE_CONSUMER_RE.fullmatch(raw) is not None


@dataclass(frozen=True)
class ExprMetrics:
    and_count: int
    or_count: int
    cmp_count: int
    not_count: int
    has_always: bool
    has_needs: bool
    raw_contexts: frozenset[str]
    normalized: str

    @property
    def bool_ops(self) -> int:
        return self.and_count + self.or_count

    @property
    def total_ops(self) -> int:
        return self.and_count + self.or_count + self.cmp_count + self.not_count

    @property
    def mixes_and_or(self) -> bool:
        return self.and_count > 0 and self.or_count > 0


@dataclass(frozen=True)
class _StepSpec:
    label: str
    cond: str | None


@dataclass(frozen=True)
class _OutputSpec:
    key: str
    value: str


@dataclass(frozen=True)
class _JobSpec:
    workflow_name: str
    job_id: str
    cond: str | None
    needs: tuple[str, ...]
    uses_needs_json: bool
    timeout_minutes: str | None
    outputs: tuple[_OutputSpec, ...]
    steps: tuple[_StepSpec, ...]


def strip_gha_wrapper(expr: str) -> str:
    text = expr.strip()
    if text.startswith("${{") and text.endswith("}}"):
        return text[3:-2].strip()
    return text


def analyze_expression(raw: object) -> ExprMetrics:
    if not isinstance(raw, str):
        return ExprMetrics(0, 0, 0, 0, False, False, frozenset(), "")
    body = strip_gha_wrapper(raw)
    tokens: list[_Token] = []
    for match in _TOKEN_RE.finditer(body):
        kind = match.lastgroup
        if kind is not None:
            tokens.append(_Token(kind, match.group(0)))

    and_count = sum(1 for t in tokens if t.kind == "and")
    or_count = sum(1 for t in tokens if t.kind == "or")
    cmp_count = sum(1 for t in tokens if t.kind == "cmp")
    not_count = sum(1 for t in tokens if t.kind == "not")
    has_always = False
    has_needs = False
    raw_contexts: set[str] = set()

    for idx, tok in enumerate(tokens):
        if tok.kind != "ident":
            continue
        low = tok.value.lower()
        is_call = idx + 1 < len(tokens) and tokens[idx + 1].kind == "lparen"
        if is_call:
            if low == "always":
                has_always = True
            continue
        root = low.split(".", 1)[0]
        if root in _RAW_CONTEXT_ROOTS:
            raw_contexts.add(low)
        elif root == "needs":
            has_needs = True

    return ExprMetrics(
        and_count=and_count,
        or_count=or_count,
        cmp_count=cmp_count,
        not_count=not_count,
        has_always=has_always,
        has_needs=has_needs,
        raw_contexts=frozenset(raw_contexts),
        normalized=" ".join(body.split()),
    )


def _norm_id(job_id: str) -> str:
    return job_id.strip().lower().replace("_", "-")


def _parse_needs(raw_needs: object) -> tuple[str, ...]:
    if isinstance(raw_needs, str):
        return (raw_needs,)
    if isinstance(raw_needs, list):
        return tuple(str(item) for item in cast(list[object], raw_needs))
    return ()


def _parse_job_spec(workflow_name: str, job_id: str, raw: object) -> _JobSpec | None:
    if not isinstance(raw, dict):
        return None
    job = cast(dict[str, object], raw)
    cond_raw = job.get("if")
    timeout_raw = job.get("timeout-minutes")

    outputs_list: list[_OutputSpec] = []
    raw_outputs = job.get("outputs")
    if isinstance(raw_outputs, dict):
        for ok, ov in cast(dict[str, object], raw_outputs).items():
            if isinstance(ov, str):
                outputs_list.append(_OutputSpec(str(ok), ov))

    steps_list: list[_StepSpec] = []
    raw_steps = job.get("steps")
    if isinstance(raw_steps, list):
        for idx, raw_step in enumerate(cast(list[object], raw_steps)):
            if not isinstance(raw_step, dict):
                continue
            step = cast(dict[str, object], raw_step)
            label = str(step.get("name") or step.get("id") or f"steps[{idx}]")
            sc = step.get("if")
            steps_list.append(_StepSpec(label, sc if isinstance(sc, str) else None))

    return _JobSpec(
        workflow_name=workflow_name,
        job_id=job_id,
        cond=cond_raw if isinstance(cond_raw, str) else None,
        needs=_parse_needs(job.get("needs")),
        uses_needs_json="tojson(needs)" in yaml.safe_dump(job).lower(),
        timeout_minutes=timeout_raw if isinstance(timeout_raw, str) else None,
        outputs=tuple(outputs_list),
        steps=tuple(steps_list),
    )


def _is_planner_or_gate_job(spec: _JobSpec) -> bool:
    norm = _norm_id(spec.job_id)
    if (
        norm in _PLANNER_EXACT
        or norm.endswith(_PLANNER_SUFFIXES)
        or norm.startswith(_PLANNER_PREFIXES)
    ):
        return True
    return spec.uses_needs_json


def _is_terminal_or_gate_job(spec: _JobSpec) -> bool:
    norm = _norm_id(spec.job_id)
    if norm in _TERMINAL_EXACT or norm.endswith(_TERMINAL_SUFFIXES):
        return True
    return spec.uses_needs_json


def _audit_job_if(spec: _JobSpec) -> list[str]:
    if spec.cond is None:
        return []
    if _CANONICAL_STAGE2_GATE_CONSUMER_RE.fullmatch(spec.cond):
        return []
    violations: list[str] = []
    metrics = analyze_expression(spec.cond)
    site = f"{spec.workflow_name}:{spec.job_id}.if"
    if metrics.total_ops > MAX_OPS:
        violations.append(
            f"EXPR-001 {site} has {metrics.total_ops} total ops (max {MAX_OPS}): {spec.cond!r}"
        )
    if metrics.mixes_and_or:
        violations.append(f"EXPR-002 {site} mixes && and ||: {spec.cond!r}")
    if metrics.has_always and len(spec.needs) >= 2 and not _is_terminal_or_gate_job(spec):
        violations.append(
            f"EXPR-003 {site} uses always() with {len(spec.needs)} needs "
            f"without toJSON(needs): {spec.cond!r}"
        )
    if not _is_planner_or_gate_job(spec):
        if metrics.has_needs and metrics.raw_contexts:
            violations.append(
                f"EXPR-005 {site} mixes needs.* with raw context "
                f"{sorted(metrics.raw_contexts)}: {spec.cond!r}"
            )
        elif len(metrics.raw_contexts) >= 2:
            violations.append(
                f"EXPR-005 {site} reads {len(metrics.raw_contexts)} raw contexts "
                f"{sorted(metrics.raw_contexts)}: {spec.cond!r}"
            )
    if _TARGET_TRIPLE_RE.search(spec.cond):
        violations.append(f"EXPR-007 {site} matches raw target triple: {spec.cond!r}")
    return violations


def _audit_job_fields(spec: _JobSpec) -> list[str]:
    violations: list[str] = []
    if spec.timeout_minutes is not None and "${{" in spec.timeout_minutes:
        for expr in _EXPR_BLOCK_RE.findall(spec.timeout_minutes):
            tm = analyze_expression(expr)
            if tm.total_ops > MAX_OPS or tm.mixes_and_or:
                violations.append(
                    f"EXPR-006 {spec.workflow_name}:{spec.job_id}.timeout-minutes "
                    f"exceeds complexity budget (ops={tm.total_ops}, "
                    f"mixes={tm.mixes_and_or}): {spec.timeout_minutes!r}"
                )
    for out in spec.outputs:
        if "${{" not in out.value:
            continue
        for expr in _EXPR_BLOCK_RE.findall(out.value):
            om = analyze_expression(expr)
            if om.total_ops > MAX_OPS or om.mixes_and_or:
                violations.append(
                    f"EXPR-006 {spec.workflow_name}:{spec.job_id}.outputs.{out.key} "
                    f"exceeds complexity budget (ops={om.total_ops}, "
                    f"mixes={om.mixes_and_or}): {out.value!r}"
                )
    return violations


def _audit_steps(spec: _JobSpec) -> list[str]:
    violations: list[str] = []
    for step in spec.steps:
        if step.cond is None:
            continue
        step_metrics = analyze_expression(step.cond)
        site = f"{spec.workflow_name}:{spec.job_id}/{step.label}.if"
        if step_metrics.bool_ops > MAX_BOOL_OPS:
            violations.append(
                f"EXPR-001 {site} has {step_metrics.bool_ops} boolean ops "
                f"(max {MAX_BOOL_OPS}): {step.cond!r}"
            )
        if step_metrics.mixes_and_or and "failure() || cancelled()" not in step.cond:
            violations.append(f"EXPR-002 {site} mixes && and ||: {step.cond!r}")
        if _TARGET_TRIPLE_RE.search(step.cond):
            violations.append(f"EXPR-007 {site} matches raw target triple: {step.cond!r}")
    return violations


def test_guard_covers_all_eleven_workflows_without_allowlist() -> None:
    assert len(ALL_WORKFLOWS) >= 11, ALL_WORKFLOWS


@pytest.mark.parametrize("workflow_name", ALL_WORKFLOWS)
def test_no_gen043_inline_escape_hatches(workflow_name: str) -> None:
    text = (WORKFLOWS / workflow_name).read_text(encoding="utf-8")
    hits = _GEN043_ALLOW_RE.findall(text)
    assert not hits, f"{workflow_name} still carries `# ci-lint: allow GEN-043` escape hatches"


@pytest.mark.parametrize("workflow_name", ALL_WORKFLOWS)
def test_workflow_gates_meet_complexity_budget(workflow_name: str) -> None:
    doc = yaml.safe_load((WORKFLOWS / workflow_name).read_text(encoding="utf-8"))
    jobs = doc.get("jobs") or {}
    violations: list[str] = []
    multi_op_job_ifs: Counter[str] = Counter()

    for job_id, raw_job in jobs.items():
        spec = _parse_job_spec(workflow_name, str(job_id), raw_job)
        if spec is None:
            continue
        violations.extend(_audit_job_if(spec))
        violations.extend(_audit_job_fields(spec))
        violations.extend(_audit_steps(spec))
        if spec.cond is not None and not _CANONICAL_STAGE2_GATE_CONSUMER_RE.fullmatch(spec.cond):
            metrics = analyze_expression(spec.cond)
            if metrics.bool_ops >= 2:
                multi_op_job_ifs[metrics.normalized] += 1

    for expr, count in sorted(multi_op_job_ifs.items()):
        if count > 1:
            violations.append(
                f"EXPR-004 {workflow_name}: multi-op job `if:` duplicated {count}x: {expr!r}"
            )

    assert not violations, "\n".join(violations)


def test_tokenizer_ignores_operators_inside_string_literals_and_catches_real_ones() -> None:
    quoted = analyze_expression("${{ inputs.msg == 'a && b || c' }}")
    assert quoted.bool_ops == 0
    assert quoted.total_ops == 1
    assert not quoted.mixes_and_or

    mixed = analyze_expression("${{ a && (b || c) }}")
    assert mixed.bool_ops == 2
    assert mixed.mixes_and_or

    over = analyze_expression("${{ a && b && c && d && e }}")
    assert over.bool_ops == 4
    assert not over.mixes_and_or


@pytest.mark.parametrize("workflow_name", ALL_WORKFLOWS)
def test_stage2_gate_consumers_carry_canonical_gen043e_guard(workflow_name: str) -> None:
    """GEN-043e: every Stage-2 job consuming a toJSON(needs) gate output must
    carry canonical `always() && !cancelled() && ...`."""
    doc = yaml.safe_load((WORKFLOWS / workflow_name).read_text(encoding="utf-8"))
    jobs = doc.get("jobs") or {}
    specs = [
        spec
        for jid, raw_job in jobs.items()
        if (spec := _parse_job_spec(workflow_name, str(jid), raw_job)) is not None
    ]
    stage1_gates = {spec.job_id for spec in specs if spec.uses_needs_json}
    violations: list[str] = []
    for spec in specs:
        if spec.job_id in stage1_gates or spec.cond is None:
            continue
        consumed_gates = [gate for gate in stage1_gates if f"needs.{gate}.outputs." in spec.cond]
        if consumed_gates and not _CANONICAL_STAGE2_GATE_CONSUMER_RE.fullmatch(spec.cond):
            violations.append(
                f"GEN-043e {workflow_name}:{spec.job_id} consumes Stage-1 gate(s) "
                f"{consumed_gates} without canonical Stage-2 guard: {spec.cond!r}"
            )
    assert not violations, "\n".join(violations)


@pytest.mark.parametrize(
    "workflow_name",
    ["ci.yml", "auto-release.yml", "installer-check.yml", "_build-target.yml", "_run-tests.yml"],
)
def test_migrated_workflows_have_zero_gen043f_violations_and_zero_needs_review(
    workflow_name: str,
) -> None:
    """GEN-043f: migrated workflows must report 0 violations and 0 needs_review."""
    typed_plan = pytest.importorskip("ci_lint.rules.typed_plan")
    workflow_gates = pytest.importorskip("ci_lint.rules.workflow_gates")

    wf_rel = f".github/workflows/{workflow_name}"
    text = (WORKFLOWS / workflow_name).read_text(encoding="utf-8")
    doc = yaml.safe_load(text)

    contract_findings = typed_plan.check_typed_plan_contract(REPO_ROOT, wf_rel, doc, text)
    assert contract_findings == [], [(f.status, f.line, f.message) for f in contract_findings]

    all_findings = [f for f in workflow_gates.check_gen_043(REPO_ROOT) if f.path == wf_rel]
    assert all_findings == [], [(f.status, f.line, f.message) for f in all_findings]
