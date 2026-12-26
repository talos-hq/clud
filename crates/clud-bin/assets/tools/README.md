# Bundled tools

`src/tools.rs` embeds the scripts here and installs them under
`~/.clud/tools/`. Invoke one with `clud tool run <relative-path> [args]`.

The runner returns the tool's own exit code when the tool finishes. Its
watchdog returns `124` when a time limit fires. A resumable tool gets a JSON
line on stderr with `status: in-progress`; run it again with the same args.
A killable tool gets `status: aborted`. If an observer resumes too late to
determine whether a deadline was met, the runner reports `status:
observation-delayed` and `deadline_outcome: unknown`, with the observed child
exit code. A zero child exit then returns wrapper code `124` rather than
claiming a verified success; a nonzero child exit is preserved. Exit `0` means
the tool finished successfully within what the observer could verify. The watchdog passes its command cap to children as
`CLUD_TOOL_COMMAND_TIMEOUT_SECS`; `github/pr_merge_watch.py` uses that value
to finish its own timeout and cleanup before the wrapper's cap.

Stdout over 32 KB truncates visibly with an artifact path; see
[bounded-output.md](../../../../docs/architecture/bounded-output.md).

To wait for something instead of polling for it, use
`clud tool run wait/until.py -- --cmd '<command>' [--interval SECS] [--timeout SECS]`.
It runs the command once as a baseline, then blocks and prints only the delta
when its output changes (`--match REGEX` returns on a pattern instead); exit
`124` means the timeout expired and the state never moved. Each polling turn an
agent spends re-sends the whole conversation, so one blocking call is cheaper
than N ticks of the same query.

For a large issue, use `clud tool run github/issue_context.py -- --repo OWNER/REPO --issue N`.
It returns a bounded overview and a private snapshot path. Read saved material with
`--artifact PATH --section body`, `--section comments --offset N`, or
`--section comment:ID --offset N`; offsets for body and comment text count Unicode
characters. `--refresh PATH` fetches a new snapshot and reports added, edited,
and deleted comments. The existing loop issue cache and `/grind` context pack
remain separate; refresh each explicitly. Windows and macOS fail closed until
private artifact ACL verification is available (#2246, #2256).

For a pull request with many reviews or review comments, use `clud tool run
github/pr_context.py -- --repo OWNER/REPO --pr N`. It returns a bounded overview (review
states, check summary, omission counts) plus a private snapshot path. Continue with
`--artifact PATH --section body`, `--section reviews`, `--section review:<id>`,
`--section comments`, `--section comment:<id>`, `--section review-comments` or
`--section checks`; `--refresh PATH` reports what changed. Use it instead of
`gh pr view --json reviews,comments`, which prints every review and thread body at once.

For a failed GitHub Actions job, use
`clud tool run github/ci_failure_report.py -- --repo OWNER/REPO --run RUN_ID --job JOB_ID`.
It reads the completed job even while siblings run, prints bounded possible
failure diagnostics, and saves the raw log privately. Use its printed
`--artifact` continuation to inspect a line range without another GitHub call.
For a very long line, `--byte-offset N --byte-count 80` returns text and exact
hexadecimal bytes for bounded continuation.
Exit 0 means the log was retrieved, not that the job passed. Empty, unfinished,
unavailable or unsaved logs produce a nonzero exit. Windows and macOS currently fail
closed until artifact ACLs can be verified (#2246, #2256); no log is downloaded there.

To detect recurring CI flakes, parallel-shard timeouts, and zero-step
provisioning cancellations across recent workflow runs, use
`clud tool run github/ci_flake_scan.py -- --repo OWNER/REPO [--workflow ci.yml] [--limit 15] [--json]`.
It queries through `ghd gh` when `ghd` is available (falling back to `gh`),
clusters failures by normalized job name and conclusion, and prints bounded
table or JSON output with exact `github/ci_failure_report.py` follow-up
commands for the latest failing instance of each cluster (#3500).

For noisy local test runs, `clud tool run diagnostics/test_report.py -- -- python -m unittest`
returns a bounded failure-first report and saves combined output privately. It preserves
the command's exit status, marks timeouts and incomplete capture explicitly, and
prints an artifact path. Inspect raw bytes without rerunning with
`clud tool run diagnostics/test_report.py -- --artifact PATH --offset 0 --count 80`.
Routine successful test lines are suppressed; warnings and failure diagnostics are
retained where recognized. Unfamiliar output is classified as unknown. This path
currently fails closed on Windows and macOS until private artifact ACL verification is available.
Interactive `clud test run` is unchanged.

`clud tool run diagnostics/codex_audit.py -- TRANSCRIPT.jsonl` reports a bounded,
privacy-preserving count of Codex/default-harness and Claude tool activity across
turns. It counts text result bytes once per known result event; missing event
identities and excluded binary-containing blocks are reported as uncertainty, so
byte counts can be incomplete or include replayed text. Repeated
reads compare observed output, which does not prove a reread was unnecessary.
Repeated consecutive call pairs can span turns; they identify matching call shapes,
not whether repeating them was unnecessary.
Nested JavaScript tool calls are static mentions, not proof of execution. Wait
states are observations from output, not judgments of whether polling was needed.
The report contains no commands, paths, transcript contents, or session IDs;
byte counts are not provider token counts.

Pass multiple JSONL paths to aggregate a cohort without joining call histories:

```sh
clud tool run diagnostics/codex_audit.py -- first.jsonl second.jsonl
```

Run once per harness or time period to compare cohorts. The report gives total
matching results and the number of transcripts containing a recognizable hook
refusal, output-cap marker, or result over 32 KiB of included text. Marker
counts can overlap, and a command that prints marker-like text can be counted.
Use one path per session. If an input cannot be read, the command exits without
printing a partial report.

1. Use a completion notification or deadline-bounded watcher when available.
   Keep the same live handle after an observation timeout.
2. Request bounded summaries and keep full diagnostics available for ranged reads.
3. Use the supported command forms in the repository's hook guidance.
4. Batch related state probes. Recheck after changes and use the changed-text
   count to interpret repeated reads.
5. Before a handoff, record the branch or PR, active job handle, last verified
   result, and next action so work can resume after compaction.

`diagnostics/transcript_report.py` reports repeated tool-call bursts,
compactions, context jumps, context errors and the history premium — the
tokens a session re-sent above `--context-floor` (default 100k), which is the
first number to read before blaming a tool: on 2026-11-07 five long-lived
manager sessions held half of the fleet's 1.33B cache-read tokens while each
had under 1 MB of tool output — from one Claude transcript.
It joins clud's launch-context record by hashed session id to report the
effective max-context value and its source
([launch-plan.md](../../../../docs/architecture/launch-plan.md#launch-context-record-1675)).
Its output holds counts and salted fingerprints, never raw content (#1276,
[DD-138](../../../../docs/DESIGN_DECISIONS.md#dd-138-the-first-1276-slice-is-a-read-only-transcript-analyzer-not-a-repeated-call-guard)).

`code/outline.py` lists a file's definitions (Rust, Python, JS/TS, C/C++,
via pinned tree-sitter wheels) and Markdown headings with line ranges, so
`/grind` agents read one range instead of paging through a file (#1339). `code/patch.py` applies
search/replace blocks across files all-or-nothing, each block matching
exactly once in the file's own line endings (an LF block matches a CRLF
working tree and keeps CRLF); in a `/grind` run it refuses files outside the
run facts' task list for the checkout (#1339). `code/ast_grep.py` runs a pinned
ast-grep for structural search and rewrite (#1339).

`edit/edit.py` makes structured single-file edits that fail loudly instead
of the silent no-ops of inline `s.replace(...)` splices: `toml FILE
get|set|delete PATH` (with `name[key=value]` / `name[N]` array-of-tables
selectors, comments preserved), `nix FILE get|set PATH EXPR`, `md FILE
table-row --after-key|--before-key|--replace-key K|--append --row ROW`, and
`text FILE replace --old|--old-file --new|--new-file [--expect-count N]`.
Missing or ambiguous targets exit 2; `--dry-run` prints the diff. The
`/clud-edit` skill carries the agent-facing grammar.

PR watcher callers select a declared session/background/foreground wait and
required-check or all-check completion scope. Use `pr_merge_watch` or
`ghd pr-wait OWNER/REPO#N --timeout SECONDS` for a bounded wait. Never poll
GitHub status from an agent loop. See [ghd waits](../../../../docs/architecture/gh-watch-shim.md#ghd-waits)
for exit handling and when to use `--until merged`. An empty head check rollup stays
pending even if a workflow completed, bounded by the watch deadline; repositories
without workflows retain the explicit `NO-CHECKS` exit. Before cancelling for
failure, the watcher re-fetches the failing run and its latest attempt's jobs;
it keeps waiting under the existing deadline if the run is no longer completed,
the attempt changed, jobs remain active, or those reads fail (#2512). See
[watch recovery](../../../../docs/architecture/hook-dispatch.md#watch-recovery-and-continuation-2004).

`grind/lint_workflow.py` machine-checks a tailored `/grind` coordinator
workflow: static rules, then simulated runs in Node against mock agents.
`grind/detect_gate.py` picks the coordinator's local gate and landing
strategy. Both are described in
[grind.md](../../../../docs/architecture/grind.md#coordinator-workflow-sequential-mode-2873).

`github/pr_merge.py` submits an exact GitHub PR head to an enforced merge
queue, or performs a normal squash merge when no queue applies. It requires
`--repo OWNER/REPO` and `--match-head-commit` with the full head SHA; it never
uses admin bypass. A successful enqueue is not a merged PR: follow it with
`github/pr_merge_watch.py`. See [CI merge queue](../../../../docs/architecture/ci.md#merge-queue-2048-decided). On `MERGED` it also deletes the PR's head branch on GitHub when the repository's `delete_branch_on_merge` is off (`--keep-branch` or a `keep-branch` label opts out) and prints `RETIRE-LOCAL` with `clud gc branches --retire` (DD-230).

`voice/transcribe.py` transcribes a 16 kHz mono WAV through the external
`talos-vox` or `voxtype` CLI and prints only the transcript:
`clud tool run voice/transcribe.py -- <file>`. It does not resample; other input
fails with the ffmpeg command to convert it. See
[DD-206](../../../../docs/DESIGN_DECISIONS.md#dd-206-voice-transcription-delegates-to-an-external-cli).

`computer_use/ensure.py` lazily resolves Talos HQ Computer Use (`cua-driver`)
from its published `zackees/manifest.json` v1 Catalog (GitHub Pages primary,
GitHub Release fallback), verifies exact size and SHA-256 before unpacking into
`~/.clud/libexec/cua-driver/` with `~/.clud/state/computer-use/active.json`, and
invokes the driver through `running-process`:
`clud tool run computer_use/ensure.py -- status|path|install|run -- <args...>`.
See [computer-use.md](../../../../docs/architecture/computer-use.md).

To get woken when detached work finishes, use `notify/watch.py`. One process
watches N clud sessions and M PRs (`add-session ID`, `add-pr OWNER/REPO#N`) and
appends each transition to `~/.clud/state/watch/events.jsonl`. Transitions are
session sealed (ok:true) vs terminated/failed (ok:false), stalled (no progress for `--stall-after` min, default 10), PR queued, merged, ejected, failed, closed, checks timed out,
and errors. Each event has a dedupe `key`, so running the watcher twice records
an event once. Read events back with `since N` (a cursor). `tick` polls and then
prints the last events; its output changes only when a new event lands, so a
Hermes `monitor_script` cron can hash it and start an agent turn only then.
An unreachable daemon, a GitHub failure or missing Telegram credentials each
record an `error` event, at most one per source and subject each hour.

The test reporter adds no deadline, including through `clud tool run` and aliases
of the installed script. Request one with reporter `--timeout SECONDS` (1..86400).
Capture retains at most 1 GiB; reaching the cap or failing to write stops retention
and keeps draining the validation. The report marks evidence incomplete and its
reason, preserves observed failures/signals, and cannot call an incomplete zero
exit a pass. Artifact continuation exposes only the retained prefix. See
[`test_runtime/README.md`](../../src/test_runtime/README.md#diagnostic-capture)
for timeout, cancellation and descendant limitations. If a tight report budget
cannot fit a shell-quoted artifact path, `artifact_reference_omitted` marks its
omission while the report preserves the result and incomplete-evidence reason.
