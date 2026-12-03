# Session Lifecycle

> The cross-platform invariants of this pipeline, its test tiers and the
> per-platform agent skills are in [terminal-pty.md](terminal-pty.md).

From the moment `runner::run_plan_pty` asks `NativePtyProcess::new` for a child
PTY, clud owns the bidirectional byte stream between the user's terminal and
the backend agent (`claude` or `codex`). `console_setup` flips the Windows
console into VT-input mode under an RAII guard, `console_title` stamps the
title and arms a keeper, then `session::run_raw_pty_pump` runs the
input/output/resize pump — as of issue #538, a reader thread and a
dedicated stdout-writer thread plus a main thread for stdin/resize/hooks,
rather than one cooperative loop (see "The pump loop" below). Inside that
pump, `dnd::injectors::pty_master_injector`
feeds drag-drop bytes via a side channel, `voice::VoiceMode` consumes F3 events
from `session::F3Observer` and writes transcripts back to the PTY master, and
`console_title::OscTitleStripper` removes the backend's OSC 0/2 title noise
before it can reach the user's terminal. The session ends when the child
exits, when Ctrl+C is observed, or when the iteration loop in `runner.rs`
moves on; the RAII guards restore console mode on drop.

## Component map

| File | Role in the session |
|---|---|
| `crates/clud-bin/src/runner_execution.rs` | `run_plan_pty` allocates the PTY, holds `_console_guard` + `_raw_guard` + dnd registration for the iteration, calls `run_raw_pty_pump_with_extra_rx_verbose`. |
| `crates/clud-bin/src/session.rs` | The pump (reader thread + writer thread + main loop, issue #538), `F3Observer`, `resize_pty`, `spawn_os_resize_watcher`, `RawTerminalGuard`. With toasts enabled (#1189) the writer thread runs the toast compositor and the stdin path the close-button mouse filter — see [toasts.md](toasts.md). |
| `crates/clud-bin/src/session/interrupt.rs` | `interrupt_pty_process`, `reap_pty_exit`. |
| `crates/clud-bin/src/session/bracketed_paste.rs` | `BracketedPasteNormalizer`. |
| `crates/clud-bin/src/session/escape_gate.rs` | `EscapeSequenceGate`, owned by the normalizer: no escape sequence reaches the PTY split across two writes (#1697). |
| `crates/clud-bin/src/session/child_modes.rs` | `ChildModes`: the terminal modes a child left on, and the reset that turns off exactly those; see [Terminal restore](#terminal-restore). |
| `crates/clud-bin/src/terminal_queries.rs` | `TerminalQueryScanner`: stub replies to a child's terminal queries when no real terminal answers, shared with the daemon worker and resumable across reads (#1702). |
| `crates/clud-bin/src/console_setup.rs` | `ConsoleVtGuard` RAII for `ENABLE_VIRTUAL_TERMINAL_INPUT`. |
| `crates/clud-bin/src/console_title.rs` | One-shot title stamp, daemon keeper thread, `OscTitleStripper` stream filter. |
| `crates/clud-bin/src/platform/windows/console_input.rs` | Adapter over `running-process::TerminalInputCore`; preserves clud-specific Shift+Enter/Ctrl+V policy and forwards complete translated key events (#141/#575). |
| `crates/clud-bin/src/capture.rs` | `TerminalCapture` — `vt100` parser plus the sticky-mode `vte` sniffer. Used by the daemon worker for attach repaint. |
| `crates/clud-bin/src/dnd/injectors.rs` | `pty_master_injector` adapter that the OLE callback writes through. |
| `crates/clud-bin/src/voice/mode.rs` | `VoiceMode::on_f3_press` / `on_f3_release` / `on_tick`, the only `InteractiveHooks` implementor in production. |

## Startup

`main.rs` stamps `clud <cwd-name>` and spawns the keeper before any backend
process exists:

- `console_title::set_for_current_cwd` (`console_title.rs:173`) writes the
  desired title to a shared `Mutex<String>` and calls `SetConsoleTitleW`.
- `console_title::keep_setting_in_background` (`console_title.rs:198`) uses
  `OnceLock` to spawn the daemon thread at most once per process; the thread
  re-stamps the title every 750 ms if the live console title has drifted.

When the PTY branch is selected, `runner::run_plan_pty` (`runner_execution.rs:102`)
arms the per-session guards in this order before allocating the PTY:

1. `_console_guard = enable_console_vt_input()` (`runner_execution.rs:349`,
   `console_setup.rs:140`) — sets `ENABLE_VIRTUAL_TERMINAL_INPUT` (0x0200) on
   the stdin console handle and captures the original mode. Without this bit,
   `ReadConsoleW` delivers ANSI sequences that the backend's TUI cannot parse,
   and Backspace arrives as 0x08 instead of the xterm-style 0x7f that
   Ink-based UIs expect. No-op on POSIX.
2. The optional dnd registration (`runner_execution.rs:135-145`) — guarded behind
   `--no-dnd` / `--dry-run`. Holds an `Option<ConsoleDropTargetGuard>` plus a
   `Receiver<Vec<u8>>` for the duration of the launch.
3. A `NativePtyProcess` from `runtime.spawn_pty` (`runner_execution.rs:268`) at
   the resolved `get_terminal_size()` (`runner.rs:627`), then
   `process.set_echo(false)` (`runner_execution.rs:288`) so the library's built-in stdout writer is silent and
   the pump owns forwarding.
4. `_raw_guard = session::enter_raw_mode_if_tty()` (`runner_execution.rs:350`,
   `session.rs:466`) — `crossterm::terminal::enable_raw_mode` plus
   `PushKeyboardEnhancementFlags(KEYBOARD_ENHANCEMENT_FLAGS)` so the kitty
   keyboard protocol carries F3 release events through. Dropped at
   `runner_execution.rs:406`.

   **`DISAMBIGUATE_ESCAPE_CODES` is deliberately *not* in that set
   (issue #1101).** It was pushed alongside `REPORT_EVENT_TYPES` from
   a4ef5f5 until 2026-09-02, and it makes a kitty-protocol terminal
   re-encode every Ctrl chord as CSI u — Ctrl+C arrives as `\x1b[99;5u`
   instead of byte `0x03`. That removed both ways out of a session at once:
   `stdin_chunk_requests_interrupt` matched no `0x03`, and raw mode had
   already cleared `ISIG` so no SIGINT reached the `ctrlc` handler. The
   sequences were forwarded verbatim to a child that does not speak the
   protocol, whose PTY echoed them back as literal text, so holding Ctrl+C
   flooded the terminal with `^[[99;5:2u` while a 200-iteration
   `clud grind` ran on.

   `REPORT_EVENT_TYPES` stays because it is the flag that asks for key
   release at all, which is what #13's hold-to-record needs; `F3Observer`
   matches the event type on both the tilde and CSI u spellings. Whether
   every terminal attaches event types to the legacy `\x1b[13~` encoding with
   disambiguate off is *not* asserted — the spec states no dependency between
   the flags but does not spell the interaction out. Where it does not hold,
   hold-to-record falls back to the VAD-silence auto-stop `voice.rs` already
   uses on ConPTY. `stdin_chunk_requests_interrupt` also decodes the CSI u
   spelling of Ctrl+C as a backstop, so a child TUI that pushes the flag for
   its own use cannot take Ctrl+C away again.

   A child can push its own kitty keyboard-enhancement frame while rendering
   its TUI. On an interrupted exit it may not send the matching pop. The PTY
   output reader therefore tracks only child `CSI > ... u` pushes and `CSI <
   ... u` pops, including sequences split across reads. After the reader is
   joined, `RawTerminalGuard` pops any remaining child-owned frames and then
   drops clud's own frame. This preserves keyboard-protocol frames that were
   present before clud started; it must not be replaced with a terminal-wide
   protocol reset (issue #1221). The frame and its child tracker live in
   `session::KeyboardEnhancementGuard`, which `RawTerminalGuard` wraps and
   the daemon attach holds on its own (#1363, see
   [daemon-ipc.md](daemon-ipc.md#attach-flow)).

## The pump loop (`run_raw_pty_pump`)

The pump entry chain is `run_raw_pty_pump` (`session.rs:706`) →
`run_raw_pty_pump_with_extra_rx` (`session.rs:729`) →
`run_raw_pty_pump_with_extra_rx_verbose` (`session.rs:751`), which constructs
the resize channel and spawns the watcher before calling
`run_raw_pty_pump_full_verbose` (`session.rs:1146`), a thin `io::stdout()`
wrapper over `run_raw_pty_pump_full_verbose_with_writer` (`session.rs:1365`).

**Issue #538 (2026-07-22): three threads, not one cooperative loop.** Before
this fix, a single loop did `read_chunk_impl → OSC-strip → write_all →
flush()` to the real terminal *before* draining stdin each turn, so a slow
terminal `flush()` (the reported symptom: input/echo lag under high CPU
load) directly delayed keystroke forwarding, every chunk got its own
unbuffered write+flush, and the loop's cadence was floored at the output
read's 10 ms timeout. `run_raw_pty_pump_full_verbose_with_writer` now opens
a `std::thread::scope` (`process` is a borrow, not an owned `Arc`, so scoped
threads are what let the reader/writer share it without cloning handles)
and splits the work three ways:

1. **Reader thread.** Loops on `process.read_chunk_impl(Some(0.05))`
   (`OUTPUT_READER_POLL_SECS`), OSC-strips each chunk through
   `OscTitleStripper::process` (`console_title_osc.rs:26`), then drains
   anything else already queued with non-blocking
   `read_chunk_impl(Some(0.0))` calls and coalesces it into the same
   buffer before sending once over an *unbounded* `mpsc` channel. `send`
   on an unbounded channel never blocks, so a stalled writer can never
   stall this thread — it just keeps reading and the channel backlog
   grows. A `read_chunk_impl` error (child gone) sets `reader_closed` and
   exits the thread instead of returning from the pump directly.
2. **Writer thread** (`run_output_writer`, `session_output.rs:27`). Blocks on
   `rx.recv()`, then drains every other chunk already queued with
   `try_recv()` before issuing exactly one `write_all` + one `flush()` per
   wakeup — a burst of N output chunks becomes O(1) syscalls instead of N.
   This is the only thread that touches the destination writer
   (`io::stdout()` in production; injectable in tests — see below).
   Exits when the channel disconnects (reader thread gone), which is also
   what guarantees any trailing output is flushed before the pump returns.
3. **Main thread** (the loop body in `run_raw_pty_pump_full_verbose_with_writer`
   itself) never touches output at all anymore. Stdin, `extra_rx`,
   resize, and the reader's close notice all arrive as `PumpEvent`s on
   one channel (#691), and each turn blocks on `event_rx.recv_timeout`
   until the next event or the `PUMP_TICK` deadline (50 ms). An event
   wakes the loop immediately, so the tick bounds only idle re-checks of
   hooks/exit/interrupt, not keystroke or resize latency. Then
   `hooks.on_tick`, then check `reader_closed` / `poll_pty_process` /
   `interrupted` for shutdown. Idle cost is measured by
   `python -m bench.idle_cpu.harness --mode pty` ([DD-088](../DESIGN_DECISIONS.md#dd-088-the-pty-pump-blocks-on-one-event-channel-and-ci-must-prove-it-under-a-real-console)).

A test-only seam, `run_raw_pty_pump_full_with_writer_for_test`
(`session.rs:1023`, `#[doc(hidden)]`), takes the destination writer as a
parameter instead of hardcoding `io::stdout()`, so integration tests can
inject a slow or counting sink — see
`crates/clud-bin/tests/integration/pty/pty_pump.rs::stdin_forwarding_stays_fast_while_output_sink_stalls`
and the `output_writer_*` unit tests in `session_tests.rs`.

**Resize channel**: drained before stdin on the main thread so a
late-arriving resize doesn't wait on a typing chunk. `resize_pty`
(`session.rs:34`) unwraps `process.handles.lock()` and calls
`master.resize(PtySize { rows, cols, .. })` directly on Windows because
`NativePtyProcess::resize_impl` is a deliberate no-op there; POSIX delegates
to the library. Issue #31 T2.

**Drag-drop side channel**: one chunk per main-thread turn out of
`extra_rx`. The bytes are already newline-joined and trailing-space
terminated by `dnd::injectors::join_paths_for_injection` and are forwarded
straight to `process.write_impl(&chunk, false)` — bypassing the
bracketed-paste normalizer because the OLE callback has already canonicalized
them.

**Input side**: one chunk from `stdin_rx` per main-thread turn. The chunk
runs through `BracketedPasteNormalizer::process` (`session.rs:1465` for the
pump's instance; the type itself is in `bracketed_paste.rs`), which
detects `\x1b[200~ … \x1b[201~` envelopes and, when the inner content matches
`dnd::looks_like_dropped_path`, rewrites it through `normalize_dropped_path`
before forwarding. Non-paste bytes pass through with O(1) cost. The
normalizer's output also passes its `EscapeSequenceGate`, which holds an
incomplete trailing escape sequence until its final byte, or an idle
release: 5 ms for a lone `ESC` / `ESC [` / `ESC O`, 250 ms for a longer
partial report (#1717). ConPTY's input parser closes whatever sequence is open at the
end of each write, and the Windows console reader delivers a terminal's SGR
mouse report one character per event, so without the gate each mouse
movement reached the child as literal `35;31;18M` text (#1697). The
normalized chunk is then written to the PTY master with `write_impl(..,
false)`.

**Voice F3 hook insertion**: when `hooks.intercept_f3()` returns true, the
same chunk (pre-normalization, because we want detection symmetry with raw
byte forwarding) is fed to `F3Observer::observe`. Each reported press fires
`hooks.on_f3_press(process)`; each release fires `hooks.on_f3_release(process)`.
Repeats are silently dropped — they signal autorepeat, not a fresh press.

**Ctrl+C cooperation**: `stdin_chunk_requests_interrupt` flags a 0x03 byte
in the chunk. If set, or if the external `interrupted` atomic flips, the
main thread calls `interrupt_pty_process` (`session/interrupt.rs:26`) and
breaks out of its loop; the `thread::scope` block then signals
`stop_reader` and joins the reader/writer threads before the pump returns.
On Windows the escalation closes the PTY (ConPTY translates that into
`CTRL_CLOSE_EVENT` to the child); on POSIX it sends SIGINT to the child's
pgroup and waits up to 2 s.

**Tick + child-exit check**: `hooks.on_tick` always runs on the main
thread, even on idle turns, so VAD auto-stop and voice transcript draining
make progress. The main loop checks `reader_closed` (set by the reader
thread on a PTY read error) and `poll_pty_process` for child exit.

## Capture for attach

`TerminalCapture` (`capture.rs:29`) is the daemon worker's emulator. The
worker feeds every PTY output chunk into `TerminalCapture::feed`
(`capture.rs:161`), which drives a `vt100::Parser` for the cell grid plus a
parallel `vte::Parser` (`StickySniffer`) that tracks two modes vt100 0.16
doesn't round-trip — `DECSTBM` scroll region and `DECAWM` autowrap-off.

When a `clud attach` client connects mid-session, the daemon calls
`TerminalCapture::snapshot_bytes` (`capture.rs:192`) to synthesize a repaint:

1. `\x1bc` (RIS) to reset SGR, modes, scroll region, cursor style.
2. `\x1b[?1049h` if the app is on the alternate screen, so the cells land on
   the alt buffer.
3. The sticky `DECSTBM` and `DECAWM` re-asserts, since RIS clears them.
4. `screen.state_formatted()` — cells, SGR, cursor position, bracketed-paste,
   application cursor, application keypad, mouse protocol mode.

A fresh terminal replaying that byte stream ends up at the same final frame
the source TUI is currently rendering. The OSC 0/2 window title is sniffed off
the raw byte stream and re-emitted with the snapshot (#1205). Remaining
limitations (saved cursor register, DEC graphics charset, cursor shape) are
documented inline in `capture.rs`.

## Input injection

Three sources can put bytes onto the PTY master during a session. Two run on
the pump thread (synchronous, single-writer), one runs on the GUI thread
that owns the console window:

1. **Keyboard** — POSIX and piped input use the detached byte-stream reader in
   `session.rs`. On an interactive Windows console,
   `running_process::pty::terminal_input::TerminalInputCore` is the sole
   console consumer for each PTY iteration and owns mode restoration,
   `ReadConsoleInputW`, virtual-key translation, modifiers, repeat counts, and
   optional byte tracing. The reader and its receiver are recreated together
   for every `clud loop` iteration. Clud's `console_input` adapter forwards
   every upstream event as one `extra_rx` chunk, except that it deliberately
   maps upstream's Shift+Enter CSI-u event to the established literal `\n`
   contract and may replace Ctrl+V with a saved clipboard-image path. This
   keeps navigation sequences such as `ESC [ D` complete and gives generic
   translation one authoritative owner (#141/#575).
2. **Drag-and-drop** — `pty_master_injector`
   (`crates/clud-bin/src/dnd/injectors.rs:138`) wraps the PTY master in
   `Arc<Mutex<Box<dyn Write + Send>>>` so the OLE `IDropTarget::Drop`
   callback can call `guard.write_all(payload.as_bytes())` directly. The
   payload is `join_paths_for_injection(paths)` (newline-joined, trailing
   space). In the pump loop, `extra_rx` delivers an equivalent
   pre-normalized chunk via the side channel
   (`runner_execution.rs:357-362`, `session.rs:1656`). The COM/IDropTarget side belongs to
   `windows-quirks.md`; this doc covers only the "bytes get written to the
   PTY master" path.
3. **Voice** — `voice::VoiceMode` (`crates/clud-bin/src/voice/mode.rs:14`)
   implements `InteractiveHooks` (`voice/mode.rs:190`). `on_f3_press`
   starts recording, `on_f3_release` plays the stop cue and enqueues
   audio on the `VoiceWorker` thread, and `on_tick` drains
   `WorkerEvent::Transcript` and writes the transcript via
   `sink.write_input(trimmed.as_bytes(), false)` (`voice/mode.rs:173`).
   `false` means "not a paste", so the text appears at the cursor without
   bracketed-paste markers and the backend prompt does not auto-submit.

## Title management

`set_for_current_cwd` (`console_title.rs:173`) runs once at process start and
records the desired title in a static `Mutex<String>`. The keeper thread
spawned by `spawn_keeper_thread` (`console_title.rs:244`) polls
`GetConsoleTitleW` every 750 ms and re-stamps when the live title has
drifted. This is the only defense in subprocess mode, where the child
inherits stdio handles directly and clud cannot intercept OSC bytes.

In PTY mode the pump runs every output chunk through `OscTitleStripper`
before stdout; a daemon attach's relay does the same (#1372, see
[daemon-ipc.md](daemon-ipc.md#attach-flow)). The stripper is a stream-resumable state machine
(`console_title_osc.rs:3`) with seven states (`Normal`, `AfterEsc`,
`InOscNumber`, `SwallowOscBody`, `SwallowAfterEsc`, `PassthroughOscBody`,
`PassthroughAfterEsc`). It drops OSC 0 (icon + title) and OSC 2 (title only)
sequences terminated by `BEL` (0x07) or `ST` (`ESC \\`), and passes
everything else through verbatim — including OSC 8 hyperlinks, OSC 10/11
color queries, OSC 52 clipboard, and OSC 133 prompt marks. With the stripper
in place the keeper rarely fires; it is the safety net for sequences split
across reads or for terminals that bypass our stdout.

## Shutdown

The main thread's loop exits in one of three ways; in every case the
`thread::scope` block then sets `stop_reader` and joins the reader and
writer threads before the pump function returns — this join is what
guarantees any output still in flight gets flushed instead of dropped:

- **Child exit**: `poll_pty_process` returns `Ok(Some(code))`. The pump
  returns the code; `run_plan_pty` runs it through `normalize_exit_code`
  (`runner_exit.rs:3`).
- **Ctrl+C cooperation**: either a 0x03 byte on stdin or the external
  `interrupted` atomic flipping. The main thread calls
  `interrupt_pty_process` (`session/interrupt.rs:26`). On Windows the
  helper closes the PTY (ConPTY's `CTRL_CLOSE_EVENT` path) so the child
  does not receive a second 0x03 that Ink-based TUIs interpret as
  "Ctrl+C twice = exit". On POSIX it sends SIGINT to the child's pgroup
  and waits up to 2 s before falling back to `close_impl`. Returns 130.
- **PTY read error**: the reader thread's `read_chunk_impl` returning
  `Err` is treated as a child-gone signal — it sets `reader_closed` and
  exits the reader thread; the main thread observes the flag on its next
  turn and calls `reap_pty_exit` (`session/interrupt.rs:7`), which invokes
  `wait_impl(Some(1.0))` and returns 1 on timeout.

Closing the channel between the reader and writer threads (by the reader
thread exiting, which drops its `mpsc::Sender`) is what stops the writer:
it does one final non-blocking drain-and-send from the reader side first,
then the writer's `rx.recv()` returns `Err` only after that last chunk has
been received and flushed.

On every return, `_raw_guard` drops first (`runner_execution.rs:406`), restoring
crossterm raw mode and popping keyboard enhancement flags. The
`_dnd_pty_guard` and `_console_guard` drop when the `run_plan_pty` frame
unwinds: `ConsoleDropTargetGuard::Drop` signals the worker thread, revokes
the `IDropTarget`, and calls `OleUninitialize`; `ConsoleVtGuard::Drop`
(`console_setup.rs:117`) restores the captured original console mode bits.
The resize-watcher thread observes the closed `resize_tx` and exits.

## Terminal restore

What a session changes on the user's terminal has to be undone however clud
ends it. Ctrl+C ends a session by killing the child (`interrupt_pty_process`),
so the child TUI's own exit path never runs, and its terminal state is left
for clud to undo.

The child's output passes `KeyboardEnhancementTracker::observe` on its way to
the terminal, in the local pump's reader and the daemon attach's relay alike.
The tracker follows kitty keyboard frames (#1221) and, through
`session/child_modes.rs`, the modes a child turns on: alternate screen
(`47`/`1047`/`1049`), scroll region, cursor-key (`?1`) and keypad modes,
autowrap off, cursor hidden, mouse, focus (`?1004`), bracketed paste (`?2004`)
and SGR attributes. It uses `vte`, so a sequence split across reads still
counts.

On the way out (`RawTerminalGuard::drop`, after the pump has joined its
reader, so every child byte was observed):

1. The tracked reset turns off exactly what is still on: it leaves the
   alternate screen first, so the rest applies to the shell's screen, and
   wraps the scroll-region reset in a cursor save/restore, because `CSI r`
   homes the cursor. A mode the child never touched is never touched for it.
2. The child's kitty frames are popped.
3. `CHILD_TERMINAL_MODES_RESET` turns off the input modes that are always off
   outside a session (all mouse modes, `?1004`, `?2004`) and shows the cursor.
4. clud's own kitty frame is popped and raw mode left.

`Drop` runs on child exit, on Ctrl+C (the handler only sets a flag), on
Ctrl+Break and SIGTERM/SIGHUP/SIGQUIT (turned into the same flag, `startup.rs`)
and on panics, because the workspace unwinds. A forced kill (`kill -9`,
`TerminateProcess`) runs nothing in the process and is out of scope
([DD-147](../DESIGN_DECISIONS.md#dd-147-ctrlc-restores-the-terminal-in-process-forced-kills-are-out-of-scope)).

## Key types

| Symbol | Location |
|---|---|
| `run_raw_pty_pump` | `crates/clud-bin/src/session.rs:706` |
| `run_raw_pty_pump_with_extra_rx_verbose` | `crates/clud-bin/src/session.rs:751` |
| `run_raw_pty_pump_full_verbose` (thin `io::stdout()` wrapper) | `crates/clud-bin/src/session.rs:1146` |
| `run_raw_pty_pump_full_verbose_with_writer` (reader/writer/main-loop split) | `crates/clud-bin/src/session.rs:1365` |
| `run_raw_pty_pump_full_with_writer_for_test` (`#[doc(hidden)]` test seam) | `crates/clud-bin/src/session.rs:1023` |
| `run_output_writer` (writer-thread coalescing loop) | `crates/clud-bin/src/session_output.rs:27` |
| `F3Observer` struct | `crates/clud-bin/src/session.rs:106` |
| `F3Observer::observe` | `crates/clud-bin/src/session.rs:139` |
| `InteractiveHooks` trait | `crates/clud-bin/src/session.rs:294` |
| `BracketedPasteNormalizer` | `crates/clud-bin/src/session/bracketed_paste.rs:34` |
| `EscapeSequenceGate` | `crates/clud-bin/src/session/escape_gate.rs:20` |
| `resize_pty` | `crates/clud-bin/src/session.rs:34` |
| `spawn_os_resize_watcher` | `crates/clud-bin/src/session.rs:901` |
| `interrupt_pty_process` | `crates/clud-bin/src/session/interrupt.rs:26` |
| `reap_pty_exit` | `crates/clud-bin/src/session/interrupt.rs:7` |
| `RawTerminalGuard` | `crates/clud-bin/src/session.rs:316` |
| `TerminalCapture` | `crates/clud-bin/src/capture.rs:29` |
| `TerminalCapture::snapshot_bytes` | `crates/clud-bin/src/capture.rs:192` |
| `ConsoleVtGuard` | `crates/clud-bin/src/console_setup.rs:110` |
| `enable_console_vt_input` | `crates/clud-bin/src/console_setup.rs:140` |
| `console_input::spawn_console_input_reader` | `crates/clud-bin/src/platform/windows/console_input.rs:79` |
| `console_title::set_for_current_cwd` | `crates/clud-bin/src/console_title.rs:173` |
| `console_title::keep_setting_in_background` | `crates/clud-bin/src/console_title.rs:198` |
| Title keeper thread entry (Windows) | `crates/clud-bin/src/console_title.rs:263` |
| `OscTitleStripper` | `crates/clud-bin/src/console_title_osc.rs:3` |
| `VoiceMode` (`InteractiveHooks` impl) | `crates/clud-bin/src/voice/mode.rs:190` |
| `pty_master_injector` | `crates/clud-bin/src/dnd/injectors.rs:138` |
| `run_plan_pty` (pump call site) | `crates/clud-bin/src/runner_execution.rs:383` |

## Failure modes

- **PTY allocation fails.** `NativePtyProcess::new` returns `Err`;
  `run_plan_pty` logs `[clud] failed to create pty` and returns 1 without
  spinning the pump (`runner.rs:491-501`). Nested Windows shells where
  ConPTY silently no-ops are the usual cause; the unit test in `session.rs`
  detects this and skips.
- **vt100 parse error.** The vt100 parser is a streaming VTE and recovers
  from any byte sequence; it cannot panic on input. A malformed CSI just
  resets parser state and the next valid sequence renders correctly. See
  `capture.rs:malformed_csi_is_recovered_from`.
- **Child crashes.** The reader thread's `read_chunk_impl` returns `Err`,
  which sets `reader_closed`; the main thread observes it on its next turn
  and calls `reap_pty_exit` (`session/interrupt.rs:7`), which waits 1 s
  before returning 1. `process_tree::kill_tree` runs from the outer Ctrl+C
  path, not from a child-exit path.
- **Hot resize during a write.** Resize events are drained before stdin on
  every main-thread turn, so the next write goes to a correctly-sized PTY.
  A resize that fires mid-`write_impl` is harmless — ConPTY serializes the
  master writer, and the new size only affects subsequent writes. Resize
  handling stayed on the main thread across the issue #538 refactor; it
  was never part of the output path that moved to the reader/writer
  threads.
- **Output sink stalls (issue #538).** If the terminal is slow to accept
  bytes (e.g. `flush()` blocks under high CPU load), only the writer
  thread stalls — inside `run_output_writer`'s `write_all`/`flush()` call.
  The reader thread keeps draining `read_chunk_impl` into the unbounded
  channel (backlog grows in memory, bounded only by how much the child
  writes before the sink recovers), and the main thread keeps forwarding
  stdin and servicing resize/tick/exit checks without ever touching the
  writer. See
  `crates/clud-bin/tests/integration/pty/pty_pump.rs::stdin_forwarding_stays_fast_while_output_sink_stalls`.
- **OSC sequence split mid-buffer.** Both `OscTitleStripper` and
  `BracketedPasteNormalizer` are stream-resumable; the unit tests cover
  byte-by-byte fragmentation. A title `ESC ] 0 ; … BEL` split across two
  `read_chunk_impl` calls still gets swallowed exactly once.
- **F3 sequence split mid-buffer.** `F3Observer` keeps state across
  `observe` calls; even one-byte-at-a-time fragmentation of `\x1bOR` or
  `\x1b[13;1:3~` fires exactly one event. CSI parameter overrun is bounded
  by `MAX_CSI_LEN = 64` (`session.rs:127`).

## CPU scheduling policy

`clud` itself does not call `sched_setscheduler` or `setpriority` (every
`running_process::ProcessConfig` passes `nice: None`) and does not try to raise
its own or its children's priority. Instead, agent sessions and any daemons they
launch inherit whatever scheduling class and nice value the host environment
applies ([DD-242](../DESIGN_DECISIONS.md#dd-242-agent-sessions-and-spawned-daemons-inherit-host-background-scheduling-rather-than-overriding-it)).

- **Why sessions run at background priority on oversubscribed hosts (#2902).**
  On developer workstations where many agent sessions and compilers run
  concurrently, running agent subtrees and the daemons they auto-start under
  `SCHED_IDLE` (or `SCHED_BATCH` + `nice 19`) via host policy (for example, a
  workstation systemd priority guard or cgroup `cpu.idle`) is intentional so
  interactive desktop UI stays responsive ahead of agent and build load.
- **Inheritance by shared daemons.** Because `clud` does not reset scheduling
  attributes on spawn, long-lived daemons auto-started from an agent session
  (`soldr-broker`, `soldr-daemon`, `zccache-daemon`, `bosn`, etc.) inherit the
  launching session's scheduling policy and nice value even after re-parenting
  to `systemd --user`, unless the host policy explicitly re-classifies or
  exempts them.
- **Changing or leaving the policy.** On Linux, an unprivileged process can
  leave `SCHED_IDLE` for `SCHED_OTHER` (`chrt -o -p 0 <pid>`, or `-a` for all
  threads) when `RLIMIT_NICE` permits it (or via a privileged host service); a
  host-level priority guard that periodically re-sweeps sessions or build tools
  must be configured on the host if a service needs to remain outside that
  class.

## See also

- [`../../crates/clud-bin/src/dnd/README.md`](../../crates/clud-bin/src/dnd/README.md)
  — `IDropTarget` adapter, `DropInjector` factories, COM lifecycle.
- [`../../crates/clud-bin/src/voice/README.md`](../../crates/clud-bin/src/voice/README.md)
  — F3 hold-to-record, Whisper worker thread, model auto-download.
- [`daemon-ipc.md`](daemon-ipc.md) — the attach flow that consumes
  `TerminalCapture::snapshot_bytes`.
- [`windows-quirks.md`](windows-quirks.md) — key translation rationale,
  console mode bits, ConPTY resize no-op, `CTRL_CLOSE_EVENT` semantics.
- [`../DESIGN_DECISIONS.md`](../DESIGN_DECISIONS.md) — ADR-style records for
  the raw-pump refactor (issue #46), the OSC stripper / keeper split, and
  the voice F3 observer/hook design.
