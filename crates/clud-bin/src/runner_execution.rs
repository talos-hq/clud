use super::runner_exit::normalize_exit_code;
use super::runner_terminal;
use super::*;
use super::{lease_shared_rx, merge_extra_rx};
use crate::foreground_runtime::ForegroundRuntime;

pub(super) fn run_with_inherited_stdio(
    process: &subprocess::ManagedSubprocess,
    interrupted: &AtomicBool,
    batch_wrapped: bool,
) -> ProcessOutcome {
    loop {
        match process.poll() {
            Ok(Some(code)) => {
                if interrupted.load(Ordering::SeqCst) {
                    return ProcessOutcome::Interrupted;
                }
                return ProcessOutcome::Exited(code);
            }
            Ok(None) => {
                if interrupted.load(Ordering::SeqCst) {
                    teardown_interrupted_child(process, batch_wrapped);
                    return ProcessOutcome::Interrupted;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => {
                eprintln!("[clud] error waiting for process: {}", e);
                return ProcessOutcome::Error;
            }
        }
    }
}

/// Stream-JSON path: drain captured stdout line-by-line, pipe each line
/// through `stream_json::render_line`, and print the rendered progress
/// line to our own stderr (so it shows alongside the existing
/// `[clud] iteration X/Y` banner and is easily distinguished from any
/// real claude stdout payload).
///
/// `captured_output` accumulates the **raw** lines (before stream-json
/// rendering) so the loop runner can scan for the
/// `<<<CLUD_LOOP_DONE: ...>>>` token fallback (issue #95). The raw form
/// is what the agent emits in a non-JSON-wrapped chunk; we keep the
/// payload as-is so token recognition isn't confused by event framing.
pub(super) fn run_with_stream_json_renderer(
    process: &subprocess::ManagedSubprocess,
    interrupted: &AtomicBool,
    captured_output: &mut String,
    batch_wrapped: bool,
    iteration: u32,
    mut console: Option<&mut crate::loop_console::LoopConsole>,
) -> ProcessOutcome {
    use running_process::ReadStatus;
    use std::time::Duration;

    let timeout = Duration::from_millis(if console.is_some() { 16 } else { 100 });
    loop {
        if interrupted.load(Ordering::SeqCst) {
            teardown_interrupted_child(process, batch_wrapped);
            return ProcessOutcome::Interrupted;
        }
        if let Some(ui) = console.as_deref_mut() {
            match ui.input() {
                Ok(Some(crate::loop_console::Action::Restart(_))) => return restart_child(process),
                Ok(Some(crate::loop_console::Action::Quit)) => {
                    interrupted.store(true, Ordering::SeqCst);
                    teardown_interrupted_child(process, batch_wrapped);
                    return ProcessOutcome::Interrupted;
                }
                Err(error) => {
                    teardown_interrupted_child(process, batch_wrapped);
                    crate::launch_log::record_failure_reason(format_args!(
                        "loop dashboard: {error}"
                    ));
                    return ProcessOutcome::Error;
                }
                _ => {}
            }
        }
        match process.read_stdout(Some(timeout)) {
            ReadStatus::Line(bytes) => {
                emit_rendered_line(&bytes, captured_output, console.as_deref_mut());
            }
            ReadStatus::Timeout => {
                // No new data within the window; check if the child has
                // exited. On Windows that terminal poll closes the Job and
                // its descendant-held writers. Keep reading until EOF: the
                // reader threads may still be enqueueing buffered final
                // output and EOF is their completion barrier.
                let _ = process.poll();
            }
            ReadStatus::Eof => {
                break;
            }
        }
    }
    let summary = stream_json::IterationSummary::from_output(captured_output);
    if console.is_none() && summary != stream_json::IterationSummary::default() {
        eprintln!("{}", summary.render_panel(iteration));
    }

    match process.wait(Some(Duration::from_secs(2))) {
        Ok(code) => ProcessOutcome::Exited(code),
        Err(_) => match process.returncode() {
            // EOF on the pipe doesn't imply the OS-level wait succeeded;
            // fall back to whatever the shared returncode tracker has.
            Some(code) => ProcessOutcome::Exited(code),
            None => ProcessOutcome::Exited(0),
        },
    }
}

fn emit_rendered_line(
    bytes: &[u8],
    captured_output: &mut String,
    console: Option<&mut crate::loop_console::LoopConsole>,
) {
    let line = String::from_utf8_lossy(bytes);
    crate::daemon::touch_foreground_board_lease_throttled();
    let trimmed = line.trim_end_matches(['\r', '\n']);
    // Issue #95: keep the raw text around so we can scan for the
    // `<<<CLUD_LOOP_DONE: ...>>>` token fallback after the iteration ends.
    captured_output.push_str(trimmed);
    captured_output.push('\n');
    match console {
        // The dashboard wraps and scrolls, so it can show the whole message.
        Some(ui) => {
            if let Some(rendered) = stream_json::render_chat_line(trimmed) {
                ui.line(&rendered);
            }
        }
        None => {
            if let Some(rendered) = stream_json::render_line(trimmed) {
                eprintln!("{rendered}");
            }
        }
    }
}

fn clipboard_paste_format_for_backend(
    backend: Backend,
) -> crate::paste_image::ClipboardPasteFormat {
    if backend == Backend::Antigravity {
        crate::paste_image::ClipboardPasteFormat::BracketedPath
    } else {
        crate::paste_image::ClipboardPasteFormat::RawPathWithNewline
    }
}

fn paste_options_for_backend(backend: Backend) -> session::PasteInputOptions {
    if backend == Backend::Antigravity {
        session::PasteInputOptions::antigravity()
    } else {
        session::PasteInputOptions::default()
    }
}

struct PtyLaunchSetup {
    // Field order is teardown order (FIFO): stop the CPU sampler before
    // dropping `runtime` so teardown matches the original local-variable order.
    _cpu_banner: cpu_banner::BannerWatcher,
    runtime: ForegroundRuntime,
    statusline_injected: bool,
    graphics_decision: crate::graphics::GraphicsDecision,
    toast_tier: crate::toast::tier::ToastTier,
}

fn resolve_pty_toast_surfaces(
    plan: &command::LaunchPlan,
    toast_cfg: crate::toast::ToastLaunchCfg,
    toast_tier: crate::toast::tier::ToastTier,
    statusline_injected: bool,
    sixel_header: bool,
    toast_hub: &std::sync::Arc<crate::toast::ToastHub>,
    status_writer: Option<&std::sync::Arc<crate::toast::statusline::StatusStateWriter>>,
) -> crate::toast::launch::LaunchToastSurfaces {
    crate::toast::launch::resolve_toast_surfaces(&crate::toast::launch::SurfaceInputs {
        harness: plan.effective_harness(),
        launch_mode: crate::backend::LaunchMode::Pty,
        toast_cfg,
        detected_tier: toast_tier,
        sixel_header,
        alt_screen: false,
        statusline_injected,
        has_loop_console: false,
        headless: plan.is_headless_print(),
        interactive_tty: true,
        hub: Some(toast_hub),
        status_writer,
    })
}

fn prepare_pty_launch(
    plan: &command::LaunchPlan,
    verbose: bool,
    cpu_banner_cfg: cpu_banner::CpuBannerCfg,
    toast_cfg: crate::toast::ToastLaunchCfg,
    toast_hub: &std::sync::Arc<crate::toast::ToastHub>,
    status_writer: Option<&std::sync::Arc<crate::toast::statusline::StatusStateWriter>>,
) -> Result<PtyLaunchSetup, i32> {
    let statusline = toast_cfg
        .claude_statusline
        .then(|| status_writer.and_then(|writer| crate::toast::launch::injection_for(writer)))
        .flatten();
    let mut pty_env = child_env_for_backend(plan.backend, plan.unsafe_mode);
    apply_soul_env(&mut pty_env, &plan.soul_env);
    crate::resurrect::apply_token_env(&mut pty_env, plan.resurrect_token.as_deref());
    let (runtime, statusline_injected) = match ForegroundRuntime::start_with_statusline(
        plan,
        pty_env,
        statusline.as_ref(),
        status_writer,
    ) {
        Ok(runtime) => runtime,
        Err(error) => {
            // #998: see the subprocess runner -- same named failure, same
            // record.
            crate::launch_log::record_failure_reason(format_args!(
                "failed to start provider bridge: {error}"
            ));
            eprintln!("[clud] failed to start provider bridge: {error}");
            if verbose {
                verbose_log::log("[clud] provider bridge startup failed (pty)");
            }
            return Err(1);
        }
    };
    let terminal_capabilities = (plan.graphics.mode != crate::graphics::GraphicsMode::Off)
        .then(crate::graphics::detect_current_terminal);
    let graphics_decision =
        crate::graphics::decide_sixel(&plan.graphics, terminal_capabilities.as_ref());
    if verbose {
        verbose_log::log(format_args!(
            "[clud] graphics: {} ({})",
            graphics_decision.reason,
            crate::graphics::capability_summary(terminal_capabilities.as_ref())
        ));
    }
    let toast_tier = if toast_cfg.enabled {
        let env = |name: &str| std::env::var(name).ok();
        crate::toast::tier::decide(
            terminal_capabilities.as_ref(),
            &env,
            false,
            crate::platform::host::WINDOWS,
        )
    } else {
        crate::toast::tier::TierDecision {
            tier: crate::toast::tier::ToastTier::Off,
            reason: "toasts disabled".to_string(),
        }
    };
    let launch_surfaces = resolve_pty_toast_surfaces(
        plan,
        toast_cfg,
        toast_tier.tier,
        statusline_injected,
        false,
        toast_hub,
        status_writer,
    );
    // Issue #466 & #3395: publish demo toast and spawn CPU-burn banner on the
    // resolver-owned banner sink (stopped on drop with a bounded wait, #1172).
    crate::toast::launch::publish_demo_toast(&launch_surfaces.banner_sink);
    let _cpu_banner =
        cpu_banner::BannerWatcher::spawn(cpu_banner_cfg, launch_surfaces.banner_sink.clone());
    runtime.set_toast_sink(launch_surfaces.notice_sink.clone());
    if verbose {
        verbose_log::log(format_args!(
            "[clud] toasts: tier={:?} fallback={:?} ({})",
            launch_surfaces.compositor_tier, launch_surfaces.fallback, toast_tier.reason
        ));
    }
    Ok(PtyLaunchSetup {
        runtime,
        statusline_injected,
        graphics_decision,
        toast_tier: toast_tier.tier,
        _cpu_banner,
    })
}

fn render_pty_header(
    plan: &command::LaunchPlan,
    graphics_decision: &crate::graphics::GraphicsDecision,
    terminal_rows: u16,
    cols: u16,
    verbose: bool,
) -> (u16, Option<crate::graphics::HeaderRender>) {
    if !graphics_decision.enabled {
        return (terminal_rows, None);
    }
    match crate::graphics::render_header(&plan.graphics, terminal_rows, cols) {
        Ok(Some(header)) => (header.text_rows, Some(header)),
        Ok(None) => {
            if verbose {
                verbose_log::log(format_args!(
                    "[clud] graphics: skipped header for terminal rows={terminal_rows} cols={cols}"
                ));
            }
            (terminal_rows, None)
        }
        Err(err) => {
            eprintln!("[clud] warning: failed to render graphics header: {err}");
            if verbose {
                verbose_log::log(format_args!("[clud] graphics: render failed: {err}"));
            }
            (terminal_rows, None)
        }
    }
}

struct PtyIterationEnv<'a> {
    plan: &'a command::LaunchPlan,
    setup: &'a PtyLaunchSetup,
    job_tracker: Option<&'a crate::job_orphan_reaper::ForegroundJobTracker>,
    interrupted: &'a AtomicBool,
    verbose: bool,
    dnd_shared: Option<&'a SharedRx>,
    toast_cfg: crate::toast::ToastLaunchCfg,
    toast_hub: &'a std::sync::Arc<crate::toast::ToastHub>,
    status_writer: Option<&'a std::sync::Arc<crate::toast::statusline::StatusStateWriter>>,
}

fn spawn_pty_child(
    env: &PtyIterationEnv<'_>,
    verification_feedback: &super::runner_loop_verification::VerificationFeedback,
    rows: u16,
    cols: u16,
    iter_num: u32,
    loop_session: &mut Option<&mut loop_artifacts::LoopSession>,
) -> Result<running_process::pty::NativePtyProcess, i32> {
    let command = super::runner_loop_verification::worker_command(
        env.plan,
        verification_feedback.reason.as_deref(),
    );
    let process = match env
        .setup
        .runtime
        .spawn_pty(command, env.plan.cwd.clone(), rows, cols)
    {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[clud] failed to create pty: {}", e);
            if env.verbose {
                verbose_log::log(format_args!("[clud] pty: create failed: {e}"));
            }
            if let Some(s) = loop_session.as_deref_mut() {
                s.on_iteration_end(iter_num, 1, Some(format!("pty create failed: {e}")));
            }
            return Err(1);
        }
    };

    // Echo off: the running-process-core PTY reader thread would otherwise
    // auto-write child output to our stdout via `std::io::stdout().write_all`,
    // bypassing our OSC filter. We take chunks from `read_chunk_impl` inside
    // the pump and run them through `OscTitleStripper` before writing to
    // stdout ourselves.
    process.set_echo(false);

    if let Err(e) = process.start_impl() {
        eprintln!("[clud] failed to execute {}: {}", env.plan.command[0], e);
        if env.verbose {
            verbose_log::log(format_args!("[clud] pty: start failed: {e}"));
        }
        if let Some(s) = loop_session.as_deref_mut() {
            s.on_iteration_end(iter_num, 1, Some(format!("pty start failed: {e}")));
        }
        return Err(1);
    }
    if env.verbose {
        verbose_log::log("[clud] pty: started");
    }
    if let (Some(pid), Some(tracker)) = (process.pid().ok().flatten(), env.job_tracker) {
        tracker.register_backend(pid, env.plan.backend.executable_name());
    }
    Ok(process)
}

fn pump_pty_iteration(
    env: &PtyIterationEnv<'_>,
    process: &running_process::pty::NativePtyProcess,
    header: Option<&crate::graphics::HeaderRender>,
    rows: u16,
    cols: u16,
    iter_surfaces: crate::toast::launch::LaunchToastSurfaces,
) -> i32 {
    // Issue #541: wedge watchdog. See the matching comment in
    // `run_plan_subprocess` — same per-iteration lifetime.
    let _wedge_watchdog = wedge_watchdog::WedgeWatchdog::spawn_for_pid_with_toast(
        process.pid().ok().flatten(),
        env.plan.backend.executable_name(),
        iter_surfaces.notice_sink.clone(),
    );

    if let Some(header) = header {
        runner_terminal::write_terminal_bytes(&header.bytes);
    }
    let header_restore = header.map(|header| header.restore_bytes.clone());
    let graphics_resize = header.map(|_| env.plan.graphics.clone());
    let mut hooks = voice::VoiceMode::from_env();

    // Issues #141 and #575: native Windows console capture is scoped to one
    // PTY iteration, exactly like the receiver consumed by the pump. Recreate
    // it for every loop iteration so no detached core can keep draining the
    // console after its channel has been retired. Off Windows both halves are
    // `None` stubs.
    let (console_input_rx, _console_input_guard) =
        crate::platform::runner_execution::spawn_console_input_for_iteration_with_paste_format(
            clipboard_paste_format_for_backend(env.plan.backend),
        );

    // Start TerminalInputCore first so it snapshots the true original Windows
    // console mode. VT input is layered on afterward and restored before the
    // core returns to that original mode. On the byte-stream fallback (or
    // POSIX), this remains the normal VT-input guard.
    let _console_guard = enable_console_vt_input();
    let raw_guard = session::enter_raw_mode_if_tty();

    // Issue #1360: the OLE drag-drop receiver lives for the whole process and
    // is leased per iteration; the lease guard stops its forwarder at
    // iteration end so the next lease is the only reader.
    let (dnd_for_iteration, _dnd_lease) = match env.dnd_shared {
        Some(shared) => {
            let (rx, lease) = lease_shared_rx(shared);
            (Some(rx), Some(lease))
        }
        None => (None, None),
    };
    let (extra_rx, _input_forwarders) = merge_extra_rx(dnd_for_iteration, console_input_rx);
    // #1181: only Codex gets the bare-LF -> CRLF output filter; see
    // `codex_lf.rs` for why it must stay off for every other backend.
    let normalize_bare_lf = matches!(env.plan.backend, crate::backend::Backend::Codex);
    let toasts = env
        .toast_cfg
        .enabled
        .then(|| crate::toast::compositor::ToastPumpOptions {
            hub: std::sync::Arc::clone(env.toast_hub),
            tier: iter_surfaces.compositor_tier,
            fallback: iter_surfaces.fallback,
            usage: env.status_writer.cloned(),
            rows,
            cols,
            image_id: crate::toast::kitty::image_id_for_process(std::process::id()),
            process_gear: true,
            resting_title: (env.plan.backend == crate::backend::Backend::Antigravity)
                .then(|| crate::antigravity_cli::resting_title(env.plan.soul.as_ref())),
        });
    let exit_code = session::run_raw_pty_pump_with_extras(
        process,
        env.interrupted,
        &mut hooks,
        io::stdin(),
        extra_rx,
        env.verbose,
        session::PumpExtras {
            graphics: graphics_resize,
            normalize_bare_lf,
            toasts,
            keyboard_enhancement_tracker: raw_guard
                .as_ref()
                .map(session::RawTerminalGuard::child_keyboard_enhancement_tracker),
            paste: paste_options_for_backend(env.plan.backend),
        },
    );
    // The pump's scoped reader has joined by now. Undo the modes and keyboard
    // protocol frames the child left on (Ctrl+C kills it before its own exit
    // path runs) before dropping clud's own frame, keeping the terminal state
    // that predated this session.
    if let Some(guard) = raw_guard.as_ref() {
        guard.restore_child_terminal_state();
    }
    drop(raw_guard);
    drop(_console_guard);
    // Stop the watchdog before clearing its sticky toast so a late tick cannot
    // republish after cleanup; clear the key explicitly in case stop() timed
    // out (#3393).
    drop(_wedge_watchdog);
    env.toast_hub.close_keys(&[wedge_watchdog::WEDGE_TOAST_KEY]);
    // Windows: the guard is a real `ConsoleInputHandle` whose Drop retires the
    // reader's channel, and moving it out here is what scopes capture to one
    // PTY iteration (#141, #575). Everywhere else it is an inert stub. Note
    // `let _ = guard` is NOT an alternative: a wildcard pattern does not move,
    // so it would silently stop dropping the real handle on Windows.
    crate::platform::runner_execution::end_console_input_iteration(_console_input_guard);
    if let Some(bytes) = header_restore.as_deref() {
        runner_terminal::write_terminal_bytes(bytes);
    }
    normalize_exit_code(exit_code)
}

enum PtyIterationStep {
    Continue(i32),
    Return(i32),
}

fn run_pty_iteration(
    env: &PtyIterationEnv<'_>,
    iteration: u32,
    verification_feedback: &mut super::runner_loop_verification::VerificationFeedback,
    loop_session: &mut Option<&mut loop_artifacts::LoopSession>,
) -> PtyIterationStep {
    let (terminal_rows, cols) = get_terminal_size();
    let (rows, header) = render_pty_header(
        env.plan,
        &env.setup.graphics_decision,
        terminal_rows,
        cols,
        env.verbose,
    );
    if env.verbose {
        verbose_log::log(format_args!(
            "[clud] pty: terminal size rows={terminal_rows} cols={cols} pty_rows={rows}"
        ));
    }

    // Re-check the interrupted flag at the top of every iteration. See
    // the matching guard in `run_plan_subprocess` — same rationale.
    if env.interrupted.load(Ordering::SeqCst) {
        if env.verbose {
            verbose_log::log("[clud] interrupted via Ctrl+C (pty)");
        }
        return PtyIterationStep::Return(130);
    }

    let iter_num = iteration + 1;
    if env.plan.iterations > 1 {
        eprintln!("[clud] iteration {}/{}", iter_num, env.plan.iterations);
    }
    if let Some(s) = loop_session.as_deref_mut() {
        s.on_iteration_start(iter_num);
    }
    if env.verbose {
        verbose_log::log(format_args!(
            "[clud] exec (pty): {}",
            display_verbose_command(&env.plan.command)
        ));
    }

    // #3395: derive this iteration's compositor tier, fallback, and
    // bridge/watchdog notice sink before spawning the child so a Sixel
    // header downgrade takes effect before any bridge request can arrive.
    let iter_surfaces = resolve_pty_toast_surfaces(
        env.plan,
        env.toast_cfg,
        env.setup.toast_tier,
        env.setup.statusline_injected,
        header.is_some(),
        env.toast_hub,
        env.status_writer,
    );
    env.setup
        .runtime
        .set_toast_sink(iter_surfaces.notice_sink.clone());

    let process = match spawn_pty_child(
        env,
        verification_feedback,
        rows,
        cols,
        iter_num,
        loop_session,
    ) {
        Ok(process) => process,
        Err(code) => return PtyIterationStep::Return(code),
    };
    let last_exit = pump_pty_iteration(env, &process, header.as_ref(), rows, cols, iter_surfaces);
    if env.verbose {
        verbose_log::log(format_args!("[clud] pty: exited code {last_exit}"));
    }
    if let Some(s) = loop_session.as_deref_mut() {
        let err = (last_exit == 130).then(|| "Interrupted by user".to_string());
        s.on_iteration_end(iter_num, last_exit, err);
    }
    if last_exit != 0 && (env.plan.iterations > 1 || env.plan.loop_markers.is_some()) {
        eprintln!(
            "[clud] iteration {} failed with exit code {}",
            iter_num, last_exit
        );
        note_silent_bridge(&env.setup.runtime, last_exit);
        return PtyIterationStep::Return(last_exit);
    }
    if let Some(code) = check_loop_markers_with_output(env.plan, iter_num, "", |claim| {
        super::runner_loop_verification::verify(
            env.plan,
            &env.setup.runtime,
            iter_num,
            claim,
            env.interrupted,
            verification_feedback,
            &mut None,
        )
    })
    .or_else(|| pace_between_iterations(env.plan, iter_num, None, env.interrupted))
    {
        return PtyIterationStep::Return(code);
    }
    PtyIterationStep::Continue(last_exit)
}

#[allow(clippy::too_many_arguments)]
pub fn run_plan_pty(
    plan: &command::LaunchPlan,
    job_tracker: Option<&crate::job_orphan_reaper::ForegroundJobTracker>,
    verbose: bool,
    interrupted: &AtomicBool,
    dnd_enabled: bool,
    mut loop_session: Option<&mut loop_artifacts::LoopSession>,
    cpu_banner_cfg: cpu_banner::CpuBannerCfg,
    toast_cfg: crate::toast::ToastLaunchCfg,
) -> i32 {
    // #1189: one toast hub for the whole launch. Every PTY iteration builds a
    // compositor over it, so the banner thread safely outlives iterations.
    let toast_hub = crate::toast::ToastHub::new();
    let status_writer = crate::toast::launch::statusline_writer(plan, toast_cfg);

    // Issue #79 / #65 / #66: register the console IDropTarget for PTY
    // launches. The injector writes into `dnd_rx` which the pump drains
    // and forwards to the PTY master. Held for the full launch — the
    // refresh worker thread needs to keep displacing Claude Code's
    // own IDropTarget across iterations. Issue #1360: the receiver is
    // shared across iterations; each iteration leases it through
    // `lease_shared_rx` instead of moving it, so drops reach every child.
    let (_dnd_pty_guard, dnd_rx) = crate::platform::runner_execution::register_dnd_pty_for_mode(
        dnd_enabled,
        plan.backend == Backend::Antigravity,
    );
    let dnd_shared = dnd_rx.map(shared_receiver);

    let setup = match prepare_pty_launch(
        plan,
        verbose,
        cpu_banner_cfg,
        toast_cfg,
        &toast_hub,
        status_writer.as_ref(),
    ) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let iter_env = PtyIterationEnv {
        plan,
        setup: &setup,
        job_tracker,
        interrupted,
        verbose,
        dnd_shared: dnd_shared.as_ref(),
        toast_cfg,
        toast_hub: &toast_hub,
        status_writer: status_writer.as_ref(),
    };
    let mut last_exit = 0i32;
    let mut verification_feedback =
        super::runner_loop_verification::VerificationFeedback::default();

    for iteration in 0..plan.iterations {
        match run_pty_iteration(
            &iter_env,
            iteration,
            &mut verification_feedback,
            &mut loop_session,
        ) {
            PtyIterationStep::Continue(code) => last_exit = code,
            PtyIterationStep::Return(code) => return code,
        }
    }

    if let Some(code) = loop_unconverged_exit(plan) {
        return code;
    }

    // The PTY stream is the backend's rendered TUI, not a log, so there is
    // nothing quotable to lift from it. What clud can still say is whether the
    // harness ever asked the bridge for a turn (#998).
    note_silent_bridge(&setup.runtime, last_exit);
    last_exit
}

/// Drain the same managed pipe as loop progress, retaining the native exit
/// status and interruption teardown. This is not a PTY path.
pub(super) fn run_with_prompt_summary(
    plan: &command::LaunchPlan,
    process: &subprocess::ManagedSubprocess,
    interrupted: &AtomicBool,
    batch_wrapped: bool,
) -> ProcessOutcome {
    use running_process::ReadStatus;
    use std::io::{IsTerminal, Write};
    use std::time::Duration;

    let utf8 = crate::prompt_output::utf8_output(
        &|name| std::env::var(name).ok(),
        crate::platform::stdio::output_is_utf8(),
    );
    let icons = std::io::stderr().is_terminal() && std::env::var("TERM").as_deref() != Ok("dumb");
    let mut renderer = crate::prompt_output::Renderer::for_process(
        plan.cwd
            .as_ref()
            .map(std::path::PathBuf::from)
            .unwrap_or_default(),
    );
    let emit = |output: Vec<crate::prompt_output::Output>| -> std::io::Result<()> {
        for line in output {
            let rendered = line.render(utf8, icons);
            // Fallible writes avoid panics for closed downstream pipes. Lossy
            // input decoding and ASCII replacement cover encoding failures.
            if line.answer {
                writeln!(std::io::stdout().lock(), "{rendered}")?;
            } else {
                writeln!(std::io::stderr().lock(), "{rendered}")?;
            }
        }
        Ok(())
    };
    loop {
        if interrupted.load(Ordering::SeqCst) {
            teardown_interrupted_child(process, batch_wrapped);
            return ProcessOutcome::Interrupted;
        }
        match process.read_stdout(Some(Duration::from_millis(100))) {
            ReadStatus::Line(bytes) => {
                crate::daemon::touch_foreground_board_lease_throttled();
                if emit(renderer.observe(&String::from_utf8_lossy(&bytes))).is_err() {
                    teardown_interrupted_child(process, batch_wrapped);
                    return ProcessOutcome::Error;
                }
            }
            ReadStatus::Timeout => {
                let _ = process.poll();
            }
            ReadStatus::Eof => break,
        }
    }
    if emit(renderer.end_of_stream()).is_err() {
        return ProcessOutcome::Error;
    }
    match process.wait(Some(Duration::from_secs(2))) {
        Ok(code) => ProcessOutcome::Exited(code),
        Err(_) => process
            .returncode()
            .map_or(ProcessOutcome::Error, ProcessOutcome::Exited),
    }
}

/// Pace the next iteration when `--interval` is set (#2233): print the wait
/// notice (to the loop console when one is open) and sleep, honouring Ctrl+C.
/// Returns `Some(130)` when the user interrupted the wait, so the caller stops
/// instead of launching another child.
pub(super) fn finish_subprocess_iteration(
    plan: &command::LaunchPlan,
    runtime: &ForegroundRuntime,
    iteration: &mut u32,
    captured_output: &str,
    interrupted: &AtomicBool,
    feedback: &mut super::runner_loop_verification::VerificationFeedback,
    console: &mut Option<crate::loop_console::LoopConsole>,
) -> Option<i32> {
    let current = *iteration + 1;
    let terminal = check_loop_markers_with_output(plan, current, captured_output, |claim| {
        super::runner_loop_verification::verify(
            plan,
            runtime,
            current,
            claim,
            interrupted,
            feedback,
            console,
        )
    });
    if !std::mem::take(&mut feedback.restart) {
        *iteration = current;
        return terminal
            .or_else(|| pace_between_iterations(plan, current, console.as_mut(), interrupted));
    }
    terminal
}

pub(super) fn pace_between_iterations(
    plan: &command::LaunchPlan,
    completed_iteration: u32,
    console: Option<&mut crate::loop_console::LoopConsole>,
    interrupted: &AtomicBool,
) -> Option<i32> {
    if completed_iteration >= plan.iterations {
        return None;
    }
    let next_iteration = completed_iteration + 1;
    let secs = plan.loop_interval_secs?;
    let notice = crate::loop_interval::interval_notice(secs, next_iteration, plan.iterations);
    match console {
        Some(ui) => ui.line(&notice),
        None => eprintln!("{notice}"),
    }
    (!crate::loop_interval::wait_between_iterations(secs, interrupted)).then_some(130)
}

pub(super) fn loop_console(
    session: Option<&loop_artifacts::LoopSession>,
    iteration: u32,
    total: u32,
) -> std::io::Result<Option<crate::loop_console::LoopConsole>> {
    match session {
        Some(session) => {
            crate::loop_console::LoopConsole::enter(session.git_root(), iteration, total)
        }
        None => Ok(None),
    }
}

pub(super) fn wait_loop_child(
    process: &subprocess::ManagedSubprocess,
    interrupted: &AtomicBool,
    captured: &mut String,
    batch: bool,
    iteration: u32,
    plan: &command::LaunchPlan,
    console: Option<&mut crate::loop_console::LoopConsole>,
) -> ProcessOutcome {
    if plan.prompt_summary {
        run_with_prompt_summary(plan, process, interrupted, batch)
    } else if plan.stream_json_progress || console.is_some() {
        run_with_stream_json_renderer(process, interrupted, captured, batch, iteration, console)
    } else {
        run_with_inherited_stdio(process, interrupted, batch)
    }
}

fn restart_child(process: &subprocess::ManagedSubprocess) -> ProcessOutcome {
    // Restart must reap synchronously: a delayed daemon kill could otherwise
    // race the replacement child or leave an old writer creating DONE.
    if let Some(target) = process
        .pid()
        .and_then(crate::process_identity::ProcessIdentity::observe_killable)
    {
        process_tree::kill_verified_tree(target);
    }
    let _ = process.kill();
    match process.wait(Some(std::time::Duration::from_secs(2))) {
        Ok(_) => ProcessOutcome::Restart,
        Err(_) => ProcessOutcome::Error,
    }
}

pub(super) fn clear_restart_markers(plan: &command::LaunchPlan) {
    if let Some(markers) = &plan.loop_markers {
        crate::loop_spec::clear_markers_at(&crate::loop_spec::MarkerPaths {
            done: markers.done_path.clone().into(),
            blocked: markers.blocked_path.clone().into(),
        });
    }
}

pub(super) fn start_subprocess_runtime(
    plan: &command::LaunchPlan,
    toast_cfg: crate::toast::ToastLaunchCfg,
    writer: Option<&std::sync::Arc<crate::toast::statusline::StatusStateWriter>>,
) -> Result<(ForegroundRuntime, bool), String> {
    let injection = if toast_cfg.claude_statusline {
        writer
            .map(std::sync::Arc::as_ref)
            .and_then(crate::toast::launch::injection_for)
    } else {
        None
    };
    let mut sub_env = child_env_for_backend(plan.backend, plan.unsafe_mode);
    apply_soul_env(&mut sub_env, &plan.soul_env);
    crate::resurrect::apply_token_env(&mut sub_env, plan.resurrect_token.as_deref());
    ForegroundRuntime::start_with_statusline(plan, sub_env, injection.as_ref(), writer)
        .map_err(|error| error.to_string())
}

fn apply_soul_env(env: &mut Vec<(String, String)>, soul_env: &[(String, String)]) {
    if soul_env.is_empty() {
        return;
    }
    env.retain(|(key, _)| !crate::soul::is_soul_strip_key(key));
    env.extend(soul_env.iter().cloned());
}

/// Add this iteration's summary to the dashboard's chat stream.
pub(super) fn note_iteration_summary(
    console: Option<&mut crate::loop_console::LoopConsole>,
    captured: &str,
    iteration: u32,
) {
    if let Some(console) = console {
        let summary = stream_json::IterationSummary::from_output(captured);
        if summary != stream_json::IterationSummary::default() {
            console.line(&summary.render_panel(iteration));
        }
    }
}

/// True when the dashboard stays up for another child. Entering and leaving
/// the alternate screen between iterations would flash, so it closes only
/// where the loop ends and clud prints to the normal screen.
pub(super) fn loop_continues(
    outcome: &ProcessOutcome,
    plan: &command::LaunchPlan,
    iteration: u32,
    captured: &str,
) -> bool {
    match outcome {
        ProcessOutcome::Restart => true,
        ProcessOutcome::Exited(0) => {
            match crate::loop_check::marker_state(plan, iteration, captured).0 {
                crate::loop_spec::MarkerState::Done(_) => true,
                crate::loop_spec::MarkerState::None => iteration < plan.iterations,
                crate::loop_spec::MarkerState::Blocked(_) => false,
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_terminal_size_uses_probe_when_present() {
        // Input is (cols, rows) from the terminal_size crate. Output is the
        // (rows, cols) pair we pass to NativePtyProcess::new.
        assert_eq!(resolve_terminal_size(Some((120, 40))), (40, 120));
    }

    #[test]
    fn resolve_terminal_size_caps_fallback_at_200_cols() {
        // Issue #31 T3: the previous `(24, 32767)` fallback blew up ratatui
        // layout math inside the child. The cap keeps us in normal terminal
        // territory.
        let (rows, cols) = resolve_terminal_size(None);
        assert_eq!(rows, 24);
        assert_eq!(cols, 200);
        assert!(cols <= 1024, "fallback cols must stay sane: {}", cols);
    }

    #[test]
    fn launch_mode_defaults_to_subprocess() {
        let launch_mode = crate::backend::LaunchMode::Subprocess;
        assert_eq!(launch_mode.as_str(), "subprocess");
    }

    #[test]
    fn display_verbose_command_strips_program_paths() {
        let command = vec![
            r"C:\tools\node\claude.exe".to_string(),
            "--verbose".to_string(),
            "-p".to_string(),
            "hello".to_string(),
        ];
        assert_eq!(
            display_verbose_command(&command),
            "claude.exe --verbose -p hello"
        );

        let command = vec![
            "/usr/local/bin/codex".to_string(),
            "--dangerously-bypass-approvals-and-sandbox".to_string(),
        ];
        assert_eq!(
            display_verbose_command(&command),
            "codex --dangerously-bypass-approvals-and-sandbox"
        );
    }

    #[test]
    fn display_verbose_command_keeps_plain_program_names() {
        let command = vec![
            "claude".to_string(),
            "--model".to_string(),
            "opus".to_string(),
        ];
        assert_eq!(display_verbose_command(&command), "claude --model opus");
    }

    // Host-specific `child_env` tests live in
    // `platform/{windows,unix}/runner_execution.rs`.

    fn env_lookup(env: &[(String, String)], key: &str) -> Option<String> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn child_env_for_backend_does_not_set_shell_vars_when_toggle_off() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        for backend in [Backend::Claude, Backend::Codex] {
            let env = child_env_for_backend_at(backend, Some(home.path()), false);
            assert_eq!(env_lookup(&env, "CLUD_DISABLE_POWERSHELL"), None);
            assert_eq!(env_lookup(&env, "CLAUDE_CODE_USE_POWERSHELL_TOOL"), None);
            assert_eq!(env_lookup(&env, "CLAUDE_CODE_GIT_BASH_PATH"), None);
        }
    }

    #[test]
    fn child_env_for_backend_sets_clud_disable_for_both_backends_when_top_level_true() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        clud_settings::save_shell_disable_powershell_at(home.path(), true).unwrap();

        let codex_env = child_env_for_backend_at(Backend::Codex, Some(home.path()), false);
        assert_eq!(
            env_lookup(&codex_env, "CLUD_DISABLE_POWERSHELL").as_deref(),
            Some("1"),
            "Codex still gets the advisory env var so skills can branch"
        );
        // Codex has no env-var equivalent for the PowerShell tool itself
        // — the load-bearing enforcement ships as a PreToolUse hook in a
        // follow-up PR. Make sure we don't accidentally set Claude-only
        // vars on the Codex path here.
        assert_eq!(
            env_lookup(&codex_env, "CLAUDE_CODE_USE_POWERSHELL_TOOL"),
            None
        );
        assert_eq!(env_lookup(&codex_env, "CLAUDE_CODE_GIT_BASH_PATH"), None);
    }

    /// Pre-stage the resolver's warm-path artifacts under `home` so the
    /// runner tests don't trigger a real 9 MB network fetch. Mirrors what
    /// `git_bash_resolver::resolve_or_fetch_with` writes on a successful
    /// fetch — the directory tree plus the sibling `.complete` sentinel.
    fn warm_cache_vendored_bash(home: &Path) -> std::path::PathBuf {
        let manifest = crate::shell::git_bash_resolver::embedded_manifest().unwrap();
        let sha = &manifest.git_bash_bin.sha256;
        let extraction = crate::shell::git_bash_resolver::extraction_dir(home, sha);
        let bash_path = extraction.join(&manifest.git_bash_bin.relative_bash_path);
        std::fs::create_dir_all(bash_path.parent().unwrap()).unwrap();
        std::fs::write(&bash_path, b"#!/fake/bash test stub").unwrap();
        std::fs::write(
            crate::shell::git_bash_resolver::sentinel_path(home, sha),
            b"warm",
        )
        .unwrap();
        bash_path
    }

    #[test]
    fn child_env_for_backend_sets_claude_kill_switch_when_claude_enabled() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        clud_settings::save_shell_disable_powershell_at(home.path(), true).unwrap();
        let expected_bash = warm_cache_vendored_bash(home.path());

        let env = child_env_for_backend_at(Backend::Claude, Some(home.path()), false);
        assert_eq!(
            env_lookup(&env, "CLUD_DISABLE_POWERSHELL").as_deref(),
            Some("1")
        );
        assert_eq!(
            env_lookup(&env, "CLAUDE_CODE_USE_POWERSHELL_TOOL").as_deref(),
            Some("0"),
            "Claude env-var kill-switch must be set when the toggle is on"
        );
        assert_eq!(
            env_lookup(&env, "CLAUDE_CODE_GIT_BASH_PATH").as_deref(),
            Some(expected_bash.to_string_lossy().as_ref()),
            "CLAUDE_CODE_GIT_BASH_PATH must resolve to the warm-cached bash"
        );
    }

    #[test]
    fn child_env_for_backend_backend_override_blocks_top_level() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        clud_settings::save_shell_disable_powershell_at(home.path(), true).unwrap();
        clud_settings::save_shell_disable_powershell_for_backend_at(
            home.path(),
            Backend::Claude,
            Some(false),
        )
        .unwrap();

        let claude_env = child_env_for_backend_at(Backend::Claude, Some(home.path()), false);
        assert_eq!(
            env_lookup(&claude_env, "CLUD_DISABLE_POWERSHELL"),
            None,
            "Claude override=false must short-circuit env injection"
        );
        assert_eq!(
            env_lookup(&claude_env, "CLAUDE_CODE_USE_POWERSHELL_TOOL"),
            None
        );

        let codex_env = child_env_for_backend_at(Backend::Codex, Some(home.path()), false);
        assert_eq!(
            env_lookup(&codex_env, "CLUD_DISABLE_POWERSHELL").as_deref(),
            Some("1"),
            "Codex with null override should still inherit top-level true"
        );
    }

    /// Turns a literal pair list into the `Vec<(String, String)>` shape the
    /// policy builders take, so the tests below read as plain data.
    fn env_pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    /// Borrowing lookup helper. Named distinctly from the `env_lookup` fn and
    /// the inline `lookup` closure the Windows tests above use, so neither is
    /// shadowed and the returned borrow needs no clone.
    fn value_of<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn unsafe_child_env_preserves_marker_and_removes_clud_shell_guards() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let base = env_pairs(&[
            ("HOME", home_str.as_str()),
            ("PATH", "/base/bin"),
            (crate::runner::UNSAFE_MODE_ENV, "1"),
            (crate::shell::cmd_gate::GATE_KEY, "1"),
        ]);
        let env = apply_child_env_policy_with(base, false);
        assert_eq!(value_of(&env, crate::runner::UNSAFE_MODE_ENV), Some("1"));
        assert_eq!(value_of(&env, crate::shell::cmd_gate::GATE_KEY), None);
        if let Some(script) = value_of(&env, crate::shell::nounset::BASH_ENV_KEY) {
            let body = std::fs::read_to_string(script).unwrap();
            assert!(!body.contains("then set -u;"));
        }
    }

    /// #1209 RED, platform-neutral: the Windows UTF-8 stdio pair existed only
    /// in the runner's copy of the policy, so Windows daemon sessions spawned
    /// without it. `windows_stdio` is injected rather than read from `cfg!`
    /// precisely so a Linux lane can assert the layer at all.
    #[test]
    fn forcing_windows_stdio_sets_the_python_utf8_pair_exactly_once() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let base = env_pairs(&[
            ("HOME", home_str.as_str()),
            ("USERPROFILE", home_str.as_str()),
            ("PATH", "/base/bin"),
            ("PYTHONUTF8", "0"),
            ("PYTHONIOENCODING", "latin-1"),
        ]);

        let env = apply_child_env_policy_with(base, true);

        assert_eq!(value_of(&env, "PYTHONIOENCODING"), Some("utf-8"));
        assert_eq!(value_of(&env, "PYTHONUTF8"), Some("1"));
        assert_eq!(
            env.iter().filter(|(k, _)| k == "PYTHONIOENCODING").count(),
            1,
            "stale PYTHONIOENCODING must be replaced, not shadowed by a second entry"
        );
        assert_eq!(
            env.iter().filter(|(k, _)| k == "PYTHONUTF8").count(),
            1,
            "stale PYTHONUTF8 must be replaced, not shadowed by a second entry"
        );
    }

    /// Off Windows the pair is not ours to touch: an inherited value must
    /// survive untouched. Merging the two builders must not start deleting it.
    #[test]
    fn without_windows_stdio_an_inherited_python_setting_survives() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let base = env_pairs(&[
            ("HOME", home_str.as_str()),
            ("USERPROFILE", home_str.as_str()),
            ("PATH", "/base/bin"),
            ("PYTHONUTF8", "0"),
        ]);

        let env = apply_child_env_policy_with(base, false);

        assert_eq!(value_of(&env, "PYTHONUTF8"), Some("0"));
        assert_eq!(
            env.iter().filter(|(k, _)| k == "PYTHONUTF8").count(),
            1,
            "PYTHONUTF8 must appear exactly once"
        );
        assert_eq!(value_of(&env, "PYTHONIOENCODING"), None);
    }

    /// The IN_CLUD/originator tag is a replacement, not an addition: a
    /// relaunch inside a clud session must not hand the child two values.
    #[test]
    fn the_clud_tag_replaces_any_inherited_one() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let base = env_pairs(&[
            ("HOME", home_str.as_str()),
            ("USERPROFILE", home_str.as_str()),
            ("PATH", "/base/bin"),
            ("IN_CLUD", "stale"),
            (running_process::ORIGINATOR_ENV_VAR, "OTHER:1"),
        ]);

        let env = apply_child_env_policy(base);

        let in_clud: Vec<&str> = env
            .iter()
            .filter(|(k, _)| k == "IN_CLUD")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(in_clud, vec!["1"], "IN_CLUD must be exactly one 1");

        let originator: Vec<&str> = env
            .iter()
            .filter(|(k, _)| k == running_process::ORIGINATOR_ENV_VAR)
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(originator.len(), 1, "exactly one originator entry");
        assert!(
            originator[0].starts_with("CLUD:"),
            "originator value must start with CLUD:, got {}",
            originator[0]
        );
    }

    /// `child_env_policy_keys()` is what the daemon/runner drift guard in
    /// `daemon/io_helpers.rs` compares over, so a policy key missing from the
    /// list would make that guard silently blind. Assert the list covers every
    /// key the builder actually adds or changes.
    #[test]
    fn the_policy_key_list_covers_every_key_the_builder_touches() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let base = env_pairs(&[
            ("HOME", home_str.as_str()),
            ("USERPROFILE", home_str.as_str()),
            ("PATH", "/base/bin"),
        ]);

        let before = base.clone();
        let env = apply_child_env_policy_with(before, true);
        let policy_keys = child_env_policy_keys();

        for (key, value) in &env {
            let unchanged = value_of(&base, key) == Some(value.as_str());
            if unchanged {
                continue;
            }
            assert!(
                policy_keys.contains(&key.as_str()) || key == "PATH",
                "policy touched {key:?} but child_env_policy_keys() doesn't list it \
                 (add it there so the daemon/runner drift guard can see it)"
            );
        }

        for &key in WINDOWS_STDIO_KEYS {
            assert!(
                policy_keys.contains(&key),
                "child_env_policy_keys() must include the Windows stdio key {key:?}"
            );
        }
    }

    /// #3063: `clud __daemon` runs with `RUNNING_PROCESS_IS_DAEMON=1`, and
    /// daemon-launched workers inherit that environment. Ordinary agent
    /// children must not inherit the cooperative daemon marker or every
    /// subprocess they spawn becomes immune to orphan reaping.
    #[test]
    fn child_env_policy_strips_inherited_daemon_marker() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let base = env_pairs(&[
            ("HOME", home_str.as_str()),
            ("USERPROFILE", home_str.as_str()),
            ("PATH", "/base/bin"),
            (running_process::DAEMON_MARKER_ENV_VAR, "1"),
        ]);

        let env = apply_child_env_policy_with(base, false);
        assert_eq!(
            value_of(&env, running_process::DAEMON_MARKER_ENV_VAR),
            None,
            "inherited RUNNING_PROCESS_IS_DAEMON must be stripped from agent children"
        );
    }
}
