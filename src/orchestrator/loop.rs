// Extracted from main.rs to reduce main-file size and isolate auto-loop orchestration logic.

#[derive(Clone, Copy)]
enum LoopMode {
    ReplVerbose,
    PromptCompact,
}

/// Outcome of a single auto-loop round for purposes of the no-progress
/// circuit-breaker. A round can either advance changed_files (full
/// progress), produce only successful read-only tool calls (still
/// progress — the model is doing useful work like screenshots,
/// inspection, web search), or do neither (truly stuck).
///
/// The previous implementation only treated `FilesChanged` as progress,
/// which incorrectly tripped the circuit breaker on read-heavy tasks
/// (computer control, debugging-via-inspection, research) even when the
/// model was making real headway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoundProgress {
    FilesChanged,
    ReadOnlyToolSuccess,
    Nothing,
}

fn classify_round_progress(
    new_changed_files_count: usize,
    previous_changed_files_count: usize,
    any_successful_tool_call: bool,
) -> RoundProgress {
    if new_changed_files_count > previous_changed_files_count {
        RoundProgress::FilesChanged
    } else if any_successful_tool_call {
        RoundProgress::ReadOnlyToolSuccess
    } else {
        RoundProgress::Nothing
    }
}

fn auto_loop_stop_reason_at_loop_head(
    started: Instant,
    limits: AutoLoopLimits,
    no_progress_rounds: usize,
    steps: usize,
    consecutive_failures: usize,
    engine: &OrchestratorEngine,
) -> Option<String> {
    if started.elapsed() >= limits.max_duration {
        return Some("exceeded max auto-loop duration".to_string());
    }
    if no_progress_rounds >= limits.max_no_progress_rounds {
        return Some("no progress across too many rounds".to_string());
    }
    if let Some(reason) = engine.stop_reason(steps, consecutive_failures) {
        return Some(reason.to_string());
    }
    None
}

fn record_tool_result_observation(
    cfg: &AppConfig,
    rt: &Runtime,
    command: &str,
    tool_result: &runtime::TurnResult,
    file_synopsis_cache: &mut FileSynopsisCache,
    canonical_observations: &mut Vec<String>,
    failure_memory: &mut Vec<FailureMemoryEntry>,
    consecutive_failures: &mut usize,
    last_failure_category: &mut Option<ToolFailureCategory>,
    consecutive_constraint_blocks: &mut usize,
    max_consecutive_constraint_blocks: usize,
) -> Option<String> {
    cache_read_file_from_command(file_synopsis_cache, command);
    log_interaction_event(cfg, rt, command, tool_result);
    cache_read_file_from_tool_result(file_synopsis_cache, tool_result);

    if let Some((line, memory_entry)) = canonical_tool_result_line(command, tool_result) {
        push_canonical_tool_observation(canonical_observations, line, TOOL_OBSERVATION_WINDOW);
        if let Some(entry) = memory_entry {
            push_failure_memory(failure_memory, entry, FAILURE_MEMORY_WINDOW);
        }
    }

    if is_tool_failure(tool_result) {
        *consecutive_failures += 1;
        *last_failure_category = Some(classify_tool_failure_result(tool_result));
        if is_constraint_block_text(&tool_result.text) {
            *consecutive_constraint_blocks += 1;
        }
    } else {
        *consecutive_failures = 0;
        *last_failure_category = None;
        *consecutive_constraint_blocks = 0;
    }

    constraint_block_stop_reason_if_needed(
        *consecutive_constraint_blocks,
        max_consecutive_constraint_blocks,
        Some(&tool_result.text),
    )
}

fn run_parallel_batch_tool_results(
    rt: &mut Runtime,
    constraints: ToolExecutionConstraints,
    commands: &[String],
) -> Vec<runtime::TurnResult> {
    // Constraint-blocked calls are answered locally; everything else in the
    // batch (already partitioned as concurrency-safe) runs in one concurrent
    // dispatch. Results are returned in the original call order.
    let mut slots: Vec<Option<runtime::TurnResult>> = Vec::with_capacity(commands.len());
    let mut runnable_indices = Vec::new();
    let mut runnable = Vec::new();
    for (index, command) in commands.iter().enumerate() {
        if let Some(reason) = toolcall_is_blocked_by_user_constraints(command, constraints) {
            slots.push(Some(constrained_tool_result(rt, reason)));
        } else {
            slots.push(None);
            runnable_indices.push(index);
            runnable.push(command.clone());
        }
    }
    let mut executed = rt.run_manual_toolcall_batch_concurrent(&runnable).into_iter();
    for index in runnable_indices {
        slots[index] = executed.next();
    }
    slots
        .into_iter()
        .map(|slot| {
            slot.unwrap_or_else(|| {
                constrained_tool_result(rt, "blocked: empty tool result".to_string())
            })
        })
        .collect()
}

fn run_sequential_tool_call_with_observation(
    rt: &mut Runtime,
    cfg: &AppConfig,
    command: &str,
    constraints: ToolExecutionConstraints,
    file_synopsis_cache: &mut FileSynopsisCache,
    canonical_observations: &mut Vec<String>,
    failure_memory: &mut Vec<FailureMemoryEntry>,
    consecutive_failures: &mut usize,
    last_failure_category: &mut Option<ToolFailureCategory>,
    consecutive_constraint_blocks: &mut usize,
    max_consecutive_constraint_blocks: usize,
) -> (runtime::TurnResult, Option<String>) {
    let tool_result = if let Some(reason) =
        toolcall_is_blocked_by_user_constraints(command, constraints)
    {
        constrained_tool_result(rt, reason)
    } else {
        rt.run_turn(command)
    };
    let stop_reason = record_tool_result_observation(
        cfg,
        rt,
        command,
        &tool_result,
        file_synopsis_cache,
        canonical_observations,
        failure_memory,
        consecutive_failures,
        last_failure_category,
        consecutive_constraint_blocks,
        max_consecutive_constraint_blocks,
    );
    (tool_result, stop_reason)
}

fn build_followup_prompt_for_loop(
    engine: &OrchestratorEngine,
    strict_mode: bool,
    anchored_context: &str,
    last_failure_category: Option<ToolFailureCategory>,
    failure_memory: &[FailureMemoryEntry],
    canonical_observations: &[String],
    file_synopsis_cache: &FileSynopsisCache,
) -> String {
    let followup_base = engine.followup_prompt_for(strict_mode);
    let followup_body = append_failure_memory_to_followup(
        followup_base,
        strict_mode,
        last_failure_category,
        failure_memory,
        canonical_observations,
    );
    let followup_with_synopsis =
        append_file_synopsis_to_followup(followup_body, file_synopsis_cache, strict_mode);
    format!("{}\n\n{}", anchored_context, followup_with_synopsis)
}

fn apply_followup_turn_updates(
    next: &runtime::TurnResult,
    extra_cost: &mut f64,
    changed_files: &mut Vec<String>,
    last_progress_count: &mut usize,
    no_progress_rounds: &mut usize,
    last_failure_category: &mut Option<ToolFailureCategory>,
    consecutive_constraint_blocks: &mut usize,
    max_consecutive_constraint_blocks: usize,
) -> Option<String> {
    *extra_cost += next.turn_cost_usd;
    collect_native_changed_files(&next.native_tool_calls, changed_files);

    let any_successful_tool_call = next.native_tool_calls.iter().any(|c| c.ok);
    let new_changed_files_count = changed_files.len();
    match classify_round_progress(
        new_changed_files_count,
        *last_progress_count,
        any_successful_tool_call,
    ) {
        RoundProgress::FilesChanged => {
            *no_progress_rounds = 0;
            *last_progress_count = new_changed_files_count;
        }
        RoundProgress::ReadOnlyToolSuccess => {
            *no_progress_rounds = 0;
        }
        RoundProgress::Nothing => {
            *no_progress_rounds += 1;
        }
    }

    if is_tool_failure(next) {
        *last_failure_category = Some(classify_tool_failure_result(next));
        if is_constraint_block_text(&next.text) {
            *consecutive_constraint_blocks += 1;
        }
    } else {
        *last_failure_category = None;
        *consecutive_constraint_blocks = 0;
    }

    constraint_block_stop_reason_if_needed(
        *consecutive_constraint_blocks,
        max_consecutive_constraint_blocks,
        Some(&next.text),
    )
}

fn observe_assistant_followup_turn(
    file_synopsis_cache: &mut FileSynopsisCache,
    canonical_observations: &mut Vec<String>,
    failure_memory: &mut Vec<FailureMemoryEntry>,
    next: &runtime::TurnResult,
) {
    cache_read_file_from_tool_result(file_synopsis_cache, next);
    if let Some((line, memory_entry)) = canonical_tool_result_line("/toolcall tool <assistant>", next) {
        push_canonical_tool_observation(canonical_observations, line, TOOL_OBSERVATION_WINDOW);
        if let Some(entry) = memory_entry {
            push_failure_memory(failure_memory, entry, FAILURE_MEMORY_WINDOW);
        }
    }
}

fn post_batch_stop_reason(
    engine: &OrchestratorEngine,
    steps: usize,
    consecutive_failures: usize,
    consecutive_constraint_blocks: usize,
    max_consecutive_constraint_blocks: usize,
) -> Option<String> {
    if let Some(reason) = engine.stop_reason(steps, consecutive_failures) {
        return Some(reason.to_string());
    }
    constraint_block_stop_reason_if_needed(
        consecutive_constraint_blocks,
        max_consecutive_constraint_blocks,
        None,
    )
}

fn record_changed_path_for_mode(
    mode: LoopMode,
    path: &str,
    changed_files: &mut Vec<String>,
    change_events: Option<&mut Vec<String>>,
    ui: Option<&Ui>,
    event_kind: &'static str,
) {
    push_unique_changed_file(changed_files, path);
    if let Some(events) = change_events {
        push_change_event(events, event_kind, path);
    }
    if matches!(mode, LoopMode::ReplVerbose) {
        if let Some(panel) = ui {
            println!("{}", panel.info(&format!("changed_file={}", path)));
        }
    }
}

fn record_changed_files_from_tool_result(
    mode: LoopMode,
    command: &str,
    tool_result: &runtime::TurnResult,
    changed_files: &mut Vec<String>,
    mut change_events: Option<&mut Vec<String>>,
    ui: Option<&Ui>,
) {
    if let Some(path) = extract_changed_file(command, tool_result) {
        record_changed_path_for_mode(
            mode,
            &path,
            changed_files,
            change_events.as_deref_mut(),
            ui,
            "auto",
        );
    }
    for path in collect_native_changed_paths(&tool_result.native_tool_calls) {
        record_changed_path_for_mode(
            mode,
            &path,
            changed_files,
            change_events.as_deref_mut(),
            ui,
            "auto_native",
        );
    }
}

fn loop_info(mode: LoopMode, ui: Option<&Ui>, message: &str) {
    if matches!(mode, LoopMode::ReplVerbose) {
        if let Some(panel) = ui {
            println!("{}", panel.info(message));
        }
    }
}

fn loop_emit_progress(mode: LoopMode, ui: Option<&Ui>, current: usize, total: usize) {
    if !matches!(mode, LoopMode::ReplVerbose) {
        return;
    }
    if let Some(panel) = ui {
        if let Some(bar) = panel.progress_bar(current, total) {
            println!("{}", bar);
        }
    }
}

fn run_turn_for_mode(
    rt: &mut Runtime,
    cfg: &AppConfig,
    mode: LoopMode,
    ui: Option<&Ui>,
    prompt: &str,
) -> (runtime::TurnResult, bool) {
    let mut streamed = false;
    let next = match mode {
        LoopMode::ReplVerbose => {
            if let Some(panel) = ui {
                rt.run_turn_streaming(prompt, |delta| {
                    if !streamed {
                        streamed = true;
                        println!();
                        print!("{} • ", panel.assistant_label());
                    }
                    print!("{}", delta);
                    let _ = io::stdout().flush();
                })
            } else {
                rt.run_turn(prompt)
            }
        }
        LoopMode::PromptCompact => rt.run_turn(prompt),
    };
    log_interaction_event(cfg, rt, prompt, &next);
    if streamed {
        println!();
    }
    (next, streamed)
}

/// Continue the native tool-calling protocol: re-invoke the model on the
/// existing history (which ends with role="tool" results) without pushing
/// any synthetic user message. Mirrors run_turn_for_mode's streaming
/// behavior per mode.
fn run_continuation_for_mode(
    rt: &mut Runtime,
    cfg: &AppConfig,
    mode: LoopMode,
    ui: Option<&Ui>,
) -> (runtime::TurnResult, bool) {
    let mut streamed = false;
    let next = match mode {
        LoopMode::ReplVerbose => {
            if let Some(panel) = ui {
                rt.run_continuation_streaming(|delta| {
                    if !streamed {
                        streamed = true;
                        println!();
                        print!("{} • ", panel.assistant_label());
                    }
                    print!("{}", delta);
                    let _ = io::stdout().flush();
                })
            } else {
                rt.run_continuation_streaming(|_| {})
            }
        }
        LoopMode::PromptCompact => rt.run_continuation_streaming(|_| {}),
    };
    log_interaction_event(cfg, rt, "<native-continuation>", &next);
    if streamed {
        println!();
    }
    (next, streamed)
}

fn render_turn_output_for_mode(
    mode: LoopMode,
    ui: Option<&Ui>,
    markdown_render: bool,
    turn: &runtime::TurnResult,
    streamed: bool,
    show_thinking: bool,
) {
    if !matches!(mode, LoopMode::ReplVerbose) {
        return;
    }
    let Some(panel) = ui else {
        return;
    };

    if show_thinking {
        if let Some(thinking) = &turn.thinking {
            println!("{}", panel.thinking_block(thinking));
        }
    }
    if turn.stop_reason == "provider_error" {
        println!("{}", panel.error(&turn.text));
    } else if turn.is_tool_result {
        if let Some((name, status, body)) = parse_tool_payload(&turn.text) {
            println!(
                "{}",
                panel.tool_panel(
                    &name,
                    &status,
                    &compact_tool_panel_body(panel, &name, &status, &body)
                )
            );
        } else {
            println!("{}", panel.tool_panel("tool", "result", &turn.text));
        }
    } else if !streamed {
        let text = if markdown_render {
            markdown::render_markdown_ansi(&turn.text)
        } else {
            turn.text.clone()
        };
        println!("{}", panel.assistant(&text));
    }
}

fn run_repair_pass_for_mode(
    rt: &mut Runtime,
    cfg: &AppConfig,
    mode: LoopMode,
    ui: Option<&Ui>,
    strict_mode: bool,
) -> runtime::TurnResult {
    match mode {
        LoopMode::ReplVerbose => {
            if let Some(panel) = ui {
                run_repair_pass_streaming(rt, cfg, panel, strict_mode)
            } else {
                run_repair_pass(rt, cfg, strict_mode)
            }
        }
        LoopMode::PromptCompact => run_repair_pass(rt, cfg, strict_mode),
    }
}

fn run_confidence_gate_pass_for_mode(
    rt: &mut Runtime,
    cfg: &AppConfig,
    mode: LoopMode,
    ui: Option<&Ui>,
    prompt: &str,
) -> runtime::TurnResult {
    match mode {
        LoopMode::ReplVerbose => {
            if let Some(panel) = ui {
                run_confidence_gate_pass_streaming(rt, cfg, panel, prompt)
            } else {
                run_confidence_gate_pass(rt, cfg, prompt)
            }
        }
        LoopMode::PromptCompact => run_confidence_gate_pass(rt, cfg, prompt),
    }
}

fn record_native_changed_files_for_mode(
    mode: LoopMode,
    native_tool_calls: &[runtime::NativeToolResult],
    changed_files: &mut Vec<String>,
    mut change_events: Option<&mut Vec<String>>,
    ui: Option<&Ui>,
) {
    for path in collect_native_changed_paths(native_tool_calls) {
        record_changed_path_for_mode(
            mode,
            &path,
            changed_files,
            change_events.as_deref_mut(),
            ui,
            "auto_native",
        );
    }
}

fn prompt_mode_short_circuits_provider_error(mode: LoopMode) -> bool {
    matches!(mode, LoopMode::PromptCompact)
}

fn run_tool_loop_core(
    rt: &mut Runtime,
    cfg: &AppConfig,
    task_input: &str,
    markdown_render: bool,
    initial_result: &runtime::TurnResult,
    changed_files: &mut Vec<String>,
    mut change_events: Option<&mut Vec<String>>,
    strict_mode: bool,
    speed: ExecutionSpeed,
    constraints: ToolExecutionConstraints,
    limits: AutoLoopLimits,
    previous_loop_stop_reason: Option<&str>,
    file_synopsis_cache: &mut FileSynopsisCache,
    confidence_gate_stats: &mut ConfidenceGateStats,
    mode: LoopMode,
    ui: Option<&Ui>,
) -> (runtime::TurnResult, f64, usize, Option<String>) {
    let step_budget = limits.max_steps.unwrap_or(usize::MAX / 4);
    let engine = OrchestratorEngine::new(step_budget, if strict_mode { 4 } else { 4 });
    let mut current = initial_result.clone();
    let mut extra_cost = 0.0;
    let mut steps = 0usize;
    let mut consecutive_failures = 0usize;
    let mut last_failure_category: Option<ToolFailureCategory> = None;
    let mut mixed_output_repair_attempts = 0usize;
    let mut malformed_repair_attempted = false;
    let mut no_progress_rounds = 0usize;
    let mut last_progress_count = changed_files.len();
    let mut consecutive_constraint_blocks = 0usize;
    let mut loop_stop_reason: Option<String> = None;
    let mut failure_memory: Vec<FailureMemoryEntry> = Vec::new();
    let mut canonical_observations: Vec<String> = Vec::new();
    let mut plan_handshake_done = false;
    let mut confidence_gate_retries = 0usize;
    let mut zero_toolcall_nudge_attempted = false;
    let mut pending_action_nudge_count = 0usize;
    let mut strict_forced_execution_attempts = 0usize;
    let mut bilingual_md_retries = 0usize;
    let mut review_schema_retries = 0usize;
    // Some gateways occasionally emit an empty `stop` response immediately
    // after tool results. Treat that as a transient protocol stall and
    // re-invoke the native continuation a few times before accepting it as a
    // real final answer.
    let mut empty_continuation_retries = 0usize;
    let started = Instant::now();

    // Auto-compaction threshold for long-running tasks. Default ~120K input
    // tokens (well below modern model caps but above what fits comfortably
    // in a single hot context). Override via ASI_AUTO_COMPACT_INPUT_TOKENS=0
    // to disable, or any positive integer to tune.
    let auto_compact_threshold: usize = std::env::var("ASI_AUTO_COMPACT_INPUT_TOKENS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(120_000);
    let auto_compact_turn_ratio: f64 = std::env::var("ASI_AUTO_COMPACT_TURN_RATIO")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.80);
    // Auto-compaction cap. 30-hour-plus sessions can need dozens of
    // compaction rounds; the cap only exists to stop a pathological
    // summarize-loop, so keep it generous and overridable.
    let max_auto_compactions: usize = std::env::var("ASI_AUTO_COMPACT_MAX_ROUNDS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(200);
    let mut auto_compactions_done: usize = 0;

    // Auto-test self-heal state (feature gated by ASI_AUTO_TEST=1).
    // After each iteration that grew changed_files, we run the project's
    // test command and — on failure — inject the trace as a synthetic
    // user message so the model fixes the cause on the next iteration.
    let auto_test_enabled = crate::auto_test_enabled_via_env();
    let auto_test_max_attempts: usize = crate::auto_test_max_attempts_from_env();
    let mut auto_test_attempts: usize = 0;
    let mut changed_files_len_at_last_test: usize = changed_files.len();

    // Auto-journal: persist a checkpoint of in-loop state after every
    // iteration (throttled). On crash/disconnect the user can resume
    // from this snapshot without re-spending tokens. Default ON.
    let journal_enabled = crate::auto_journal_enabled_via_env();
    let journal_interval = std::time::Duration::from_secs(crate::auto_journal_interval_secs());
    let journal_started_at_ms = crate::now_unix_millis();
    let mut journal_last_saved_at: Option<Instant> = None;
    let mut journal_iterations_done: usize = 0;
    // Save an initial journal entry on entry so a crash before the
    // first iteration finishes still leaves a resumable snapshot.
    if journal_enabled {
        let _ = crate::save_in_loop_journal(
            rt,
            task_input,
            journal_iterations_done,
            changed_files,
            change_events.as_deref().map(|v| v.as_slice()).unwrap_or(&[]),
            journal_started_at_ms,
            true,
            None,
            confidence_gate_stats,
        );
        journal_last_saved_at = Some(Instant::now());
    }

    loop {
        // Auto-trigger smart compaction when the cumulative input-token
        // budget OR live turn count is approaching its cap. This is what
        // makes overnight 8-hour-plus tasks possible without context
        // exhaustion — we summarize once we cross the threshold, then
        // continue with a fresh head + recent tail.
        if auto_compactions_done < max_auto_compactions {
            let token_rec = if auto_compact_threshold > 0 {
                rt.auto_compact_recommendation(auto_compact_threshold)
            } else {
                None
            };
            let turn_rec = rt.auto_compact_recommendation_by_turns(auto_compact_turn_ratio);
            if let Some(reason) = token_rec.or(turn_rec) {
                loop_info(
                    mode,
                    ui,
                    &format!(
                        "auto-agent: auto-compacting context ({}). Summarizing then continuing.",
                        reason
                    ),
                );
                let msg = rt.compact_with_summary_for_task(8, Some(task_input));
                loop_info(mode, ui, &msg);
                auto_compactions_done += 1;
            }
        }

        if let Some(reason) = auto_loop_stop_reason_at_loop_head(
            started,
            limits,
            no_progress_rounds,
            steps,
            consecutive_failures,
            &engine,
        ) {
            loop_info(mode, ui, &format!("auto-agent stopped: {}", reason));
            loop_stop_reason = Some(reason);
            break;
        }

        if !current.is_tool_result
            && should_attempt_auto_output_repair(
                mixed_output_repair_attempts >= AUTO_OUTPUT_REPAIR_MAX_ATTEMPTS,
                &current.text,
            )
        {
            let replayable_toolcalls = engine
                .parse_and_plan_for(&current.text, rt.strict_text_toolcall_parsing())
                .iter()
                .map(|b| b.calls.len())
                .sum::<usize>();
            mixed_output_repair_attempts += 1;
            if matches!(mode, LoopMode::ReplVerbose) {
                if looks_like_mixed_toolcall_and_result_output(&current.text) {
                    loop_info(
                        mode,
                        ui,
                        "auto-agent: mixed toolcall+result output detected; forcing repair",
                    );
                } else {
                    loop_info(
                        mode,
                        ui,
                        "auto-agent: fabricated tool-result text detected; forcing repair",
                    );
                }
            }
            let repaired = run_repair_pass_for_mode(rt, cfg, mode, ui, strict_mode);
            if repaired.stop_reason == "provider_error" {
                render_turn_output_for_mode(mode, ui, markdown_render, &repaired, false, false);
                current = repaired;
                break;
            }

            extra_cost += repaired.turn_cost_usd;
            if matches!(mode, LoopMode::ReplVerbose) {
                record_native_changed_files_for_mode(
                    mode,
                    &repaired.native_tool_calls,
                    changed_files,
                    change_events.as_deref_mut(),
                    ui,
                );
            } else {
                collect_native_changed_files(&repaired.native_tool_calls, changed_files);
            }

            if repaired.text.trim() == "NO_TOOLCALLS" {
                if replayable_toolcalls > 0 {
                    loop_info(
                        mode,
                        ui,
                        &format!(
                            "auto-agent: repair returned NO_TOOLCALLS; replaying {} parsed toolcall(s) from previous mixed output",
                            replayable_toolcalls
                        ),
                    );
                    continue;
                }
                if should_enforce_bilingual_markdown_reports(task_input, changed_files)
                    && bilingual_md_retries < BILINGUAL_MD_ENFORCEMENT_MAX_RETRIES
                {
                    bilingual_md_retries += 1;
                    let enforce_prompt = build_bilingual_markdown_artifact_prompt(
                        &context_with_task_anchor(
                            &format_context_contract_header(
                                rt,
                                strict_mode,
                                speed,
                                constraints,
                                limits,
                                previous_loop_stop_reason,
                            ),
                            task_input,
                        ),
                        task_input,
                        strict_mode,
                    );
                    let (next, _streamed) = run_turn_for_mode(rt, cfg, mode, ui, &enforce_prompt);
                    cache_read_file_from_tool_result(file_synopsis_cache, &next);
                    if prompt_mode_short_circuits_provider_error(mode)
                        && next.stop_reason == "provider_error"
                    {
                        current = next;
                        break;
                    }
                    extra_cost += next.turn_cost_usd;
                    collect_native_changed_files(&next.native_tool_calls, changed_files);
                    steps += 1;
                    current = next;
                    if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
                        break;
                    }
                    continue;
                }
                current = repaired;
                break;
            }

            current = repaired;
            if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
                break;
            }
            continue;
        }

        let context_contract = format_context_contract_header(
            rt,
            strict_mode,
            speed,
            constraints,
            limits,
            previous_loop_stop_reason,
        );
        let anchored_context = context_with_task_anchor(&context_contract, task_input);
        if should_enforce_review_output_schema(task_input, &current.text)
            && review_schema_retries < REVIEW_SCHEMA_ENFORCEMENT_MAX_RETRIES
        {
            review_schema_retries += 1;
            let schema_error = review_output_schema_error(&current.text)
                .unwrap_or_else(|| "unknown schema mismatch".to_string());
            loop_info(
                mode,
                ui,
                &format!(
                    "auto-agent: review schema mismatch detected; retrying ({}/{})",
                    review_schema_retries, REVIEW_SCHEMA_ENFORCEMENT_MAX_RETRIES
                ),
            );
            let repair_prompt = build_review_schema_repair_prompt(
                &context_contract,
                task_input,
                strict_mode,
                &schema_error,
            );
            let (next, streamed) = run_turn_for_mode(rt, cfg, mode, ui, &repair_prompt);
            cache_read_file_from_tool_result(file_synopsis_cache, &next);
            render_turn_output_for_mode(mode, ui, markdown_render, &next, streamed, true);
            if prompt_mode_short_circuits_provider_error(mode)
                && next.stop_reason == "provider_error"
            {
                current = next;
                break;
            }
            extra_cost += next.turn_cost_usd;
            collect_native_changed_files(&next.native_tool_calls, changed_files);
            steps += 1;
            current = next;
            if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
                break;
            }
            continue;
        }
        if should_force_final_response_after_tool_result(&current)
            && is_auto_loop_continuable_stop_reason(&current.stop_reason)
        {
            // Native tool-calling continuation. When history ends with
            // role="tool" results, the protocol expects the model to be
            // re-invoked directly — it decides whether to call more tools
            // or give the final answer. The old behavior injected a
            // "provide the final answer now" prompt here, which pressured
            // models into stopping after the first tool round; that was a
            // major cause of premature task abandonment.
            if rt.last_message_is_tool_result() {
                let (next, streamed) = run_continuation_for_mode(rt, cfg, mode, ui);
                observe_assistant_followup_turn(
                    file_synopsis_cache,
                    &mut canonical_observations,
                    &mut failure_memory,
                    &next,
                );
                render_turn_output_for_mode(mode, ui, markdown_render, &next, streamed, true);
                if matches!(mode, LoopMode::ReplVerbose) {
                    record_native_changed_files_for_mode(
                        mode,
                        &next.native_tool_calls,
                        changed_files,
                        change_events.as_deref_mut(),
                        ui,
                    );
                }
                if next.stop_reason == "provider_error" {
                    current = next;
                    break;
                }
                if next.native_tool_calls.is_empty()
                    && next.text.trim().is_empty()
                    && Runtime::stop_reason_alias(&next.stop_reason) == "completed"
                    && empty_continuation_retries < 2
                {
                    empty_continuation_retries += 1;
                    loop_info(
                        mode,
                        ui,
                        &format!(
                            "auto-agent: empty native continuation response; retrying ({}/2)",
                            empty_continuation_retries
                        ),
                    );
                    continue;
                }
                empty_continuation_retries = 0;
                steps += next.native_tool_calls.len().max(1);
                if is_tool_failure(&next) {
                    consecutive_failures += 1;
                } else if !next.native_tool_calls.is_empty() {
                    consecutive_failures = 0;
                }
                if let Some(reason) = apply_followup_turn_updates(
                    &next,
                    &mut extra_cost,
                    changed_files,
                    &mut last_progress_count,
                    &mut no_progress_rounds,
                    &mut last_failure_category,
                    &mut consecutive_constraint_blocks,
                    limits.max_consecutive_constraint_blocks,
                ) {
                    loop_info(mode, ui, &format!("auto-agent stopped: {}", reason));
                    loop_stop_reason = Some(reason);
                    current = next;
                    break;
                }
                current = next;
                if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
                    break;
                }
                continue;
            }
            if should_enforce_bilingual_markdown_reports(task_input, changed_files)
                && bilingual_md_retries < BILINGUAL_MD_ENFORCEMENT_MAX_RETRIES
            {
                bilingual_md_retries += 1;
                let enforce_prompt = build_bilingual_markdown_artifact_prompt(
                    &anchored_context,
                    task_input,
                    strict_mode,
                );
                let (next, _streamed) = run_turn_for_mode(rt, cfg, mode, ui, &enforce_prompt);
                cache_read_file_from_tool_result(file_synopsis_cache, &next);
                if prompt_mode_short_circuits_provider_error(mode)
                    && next.stop_reason == "provider_error"
                {
                    current = next;
                    break;
                }
                extra_cost += next.turn_cost_usd;
                collect_native_changed_files(&next.native_tool_calls, changed_files);
                steps += 1;
                current = next;
                if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
                    break;
                }
                continue;
            }
            let finalize_prompt = format!(
                "{}\n\nTool execution is complete. Provide the final user-facing answer now using existing tool results. Do not call additional tools unless absolutely necessary.",
                anchored_context
            );
            let (next, streamed) = run_turn_for_mode(rt, cfg, mode, ui, &finalize_prompt);
            cache_read_file_from_tool_result(file_synopsis_cache, &next);
            render_turn_output_for_mode(mode, ui, markdown_render, &next, streamed, true);
            if next.stop_reason == "provider_error" {
                current = next;
                break;
            }
            extra_cost += next.turn_cost_usd;
            collect_native_changed_files(&next.native_tool_calls, changed_files);
            steps += 1;
            current = next;
            if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
                break;
            }
            continue;
        }

        let batches = engine.parse_and_plan_for(&current.text, rt.strict_text_toolcall_parsing());
        let toolcall_count = batches.iter().map(|b| b.calls.len()).sum::<usize>();
        let (risky_toolcall_count, safe_toolcall_count) = toolcall_count_by_risk(&batches);

        if strict_mode && risky_toolcall_count > 0 {
            confidence_gate_stats.checks += 1;
            let declaration = parse_confidence_declaration(&current.text);
            if declaration.is_none() {
                confidence_gate_stats.declaration_missing += 1;
                if confidence_gate_retries >= CONFIDENCE_GATE_MAX_RETRIES {
                    confidence_gate_stats.retries_exhausted += 1;
                    let reason = format!(
                        "confidence gate retries exhausted (missing declaration, threshold={})",
                        CONFIDENCE_GATE_MAX_RETRIES
                    );
                    loop_info(mode, ui, &format!("auto-agent stopped: {}", reason));
                    loop_stop_reason = Some(reason);
                    break;
                }
                confidence_gate_retries += 1;
                let gate_prompt = build_confidence_gate_prompt(
                    &anchored_context,
                    &current.text,
                    risky_toolcall_count,
                    safe_toolcall_count,
                );
                let gate_turn =
                    run_confidence_gate_pass_for_mode(rt, cfg, mode, ui, &gate_prompt);
                if gate_turn.stop_reason == "provider_error" {
                    render_turn_output_for_mode(mode, ui, markdown_render, &gate_turn, false, false);
                    current = gate_turn;
                    break;
                }
                extra_cost += gate_turn.turn_cost_usd;
                cache_read_file_from_tool_result(file_synopsis_cache, &gate_turn);
                current = gate_turn;
                continue;
            }
            if declaration
                .as_ref()
                .is_some_and(|d| d.level == ConfidenceLevel::Low)
            {
                confidence_gate_stats.declaration_low += 1;
                let mut blocked_any = false;
                for batch in &batches {
                    for call in &batch.calls {
                        if crate::orchestrator::confidence::is_risky_tool_name(call.name.as_str()) {
                            blocked_any = true;
                            confidence_gate_stats.blocked_risky_toolcalls += 1;
                            let reason = confidence_low_block_reason(declaration.as_ref());
                            let blocked = constrained_tool_result(rt, reason);
                            if is_tool_failure(&blocked) {
                                consecutive_failures += 1;
                                last_failure_category =
                                    Some(classify_tool_failure_result(&blocked));
                            }
                            consecutive_constraint_blocks += 1;
                            log_interaction_event(cfg, rt, &call.to_command(), &blocked);
                            render_turn_output_for_mode(
                                mode,
                                ui,
                                markdown_render,
                                &blocked,
                                false,
                                false,
                            );
                        }
                    }
                }
                if blocked_any {
                    if let Some(reason) = constraint_block_stop_reason_if_needed(
                        consecutive_constraint_blocks,
                        limits.max_consecutive_constraint_blocks,
                        Some(
                            "blocked by strict confidence gate: low confidence for risky toolcalls",
                        ),
                    ) {
                        loop_info(mode, ui, &format!("auto-agent stopped: {}", reason));
                        loop_stop_reason = Some(reason);
                        break;
                    }
                    let followup_base = engine.followup_prompt_for(strict_mode);
                    let followup_body = append_failure_memory_to_followup(
                        followup_base,
                        strict_mode,
                        last_failure_category,
                        &failure_memory,
                        &canonical_observations,
                    );
                    let followup_with_synopsis = append_file_synopsis_to_followup(
                        followup_body,
                        file_synopsis_cache,
                        strict_mode,
                    );
                    let followup = format!(
                        "{}\n\n{}\n\nConfidence Gate result: low confidence blocked risky tools. Next response must use only read/search/web tools to gather evidence.",
                        anchored_context, followup_with_synopsis
                    );
                    let (next, _streamed) = run_turn_for_mode(rt, cfg, mode, ui, &followup);
                    cache_read_file_from_tool_result(file_synopsis_cache, &next);
                    if prompt_mode_short_circuits_provider_error(mode)
                        && next.stop_reason == "provider_error"
                    {
                        current = next;
                        break;
                    }
                    extra_cost += next.turn_cost_usd;
                    current = next;
                    continue;
                }
            }
            confidence_gate_retries = 0;
        }

        if should_require_plan_handshake(strict_mode, &current.text, toolcall_count, steps)
            && !plan_handshake_done
        {
            let handshake_prompt = build_plan_handshake_prompt(&anchored_context);
            let (plan_turn, _streamed) = run_turn_for_mode(rt, cfg, mode, ui, &handshake_prompt);
            if plan_turn.stop_reason == "provider_error" {
                render_turn_output_for_mode(mode, ui, markdown_render, &plan_turn, false, false);
                current = plan_turn;
                break;
            }
            let plan_lines = collect_plan_lines(&plan_turn.text);
            if plan_lines.len() < 3 {
                let retry_prompt = format!(
                    "{}\n\nPlan Handshake validation failed (need 3-7 concise lines). Re-emit only the plan, no /toolcall lines.",
                    anchored_context
                );
                let retry = rt.run_turn(&retry_prompt);
                log_interaction_event(cfg, rt, &retry_prompt, &retry);
                let retry_lines = collect_plan_lines(&retry.text);
                if retry_lines.len() < 3 {
                    current = retry;
                    break;
                }
                current = retry;
            } else {
                current = plan_turn;
            }
            plan_handshake_done = true;
            continue;
        }

        if toolcall_count == 0
            && strict_mode
            && strict_forced_execution_attempts < 2
            && collect_plan_lines(&current.text).len() >= 3
            && !looks_like_execution_ready_text(&current.text)
        {
            let forced_execution_prompt = if strict_forced_execution_attempts == 0 {
                format!(
                    "{}\n\nPlan received. Execute now. Output ONLY /toolcall lines in this response. Do not restate the plan.",
                    anchored_context
                )
            } else {
                format!(
                    "{}\n\nExecution still missing. Output exactly ONE /toolcall bash line now (no prose), run it, then continue tool execution.",
                    anchored_context
                )
            };
            let (next, streamed) = run_turn_for_mode(rt, cfg, mode, ui, &forced_execution_prompt);
            cache_read_file_from_tool_result(file_synopsis_cache, &next);
            render_turn_output_for_mode(mode, ui, markdown_render, &next, streamed, true);
            if prompt_mode_short_circuits_provider_error(mode)
                && next.stop_reason == "provider_error"
            {
                current = next;
                break;
            }
            extra_cost += next.turn_cost_usd;
            collect_native_changed_files(&next.native_tool_calls, changed_files);
            steps += 1;
            strict_forced_execution_attempts += 1;
            current = next;
            if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
                break;
            }
            continue;
        }

        if toolcall_count == 0 {
            if should_enforce_bilingual_markdown_reports(task_input, changed_files)
                && bilingual_md_retries < BILINGUAL_MD_ENFORCEMENT_MAX_RETRIES
            {
                bilingual_md_retries += 1;
                let enforce_prompt = build_bilingual_markdown_artifact_prompt(
                    &anchored_context,
                    task_input,
                    strict_mode,
                );
                let (next, _streamed) = run_turn_for_mode(rt, cfg, mode, ui, &enforce_prompt);
                cache_read_file_from_tool_result(file_synopsis_cache, &next);
                if prompt_mode_short_circuits_provider_error(mode)
                    && next.stop_reason == "provider_error"
                {
                    current = next;
                    break;
                }
                extra_cost += next.turn_cost_usd;
                collect_native_changed_files(&next.native_tool_calls, changed_files);
                steps += 1;
                current = next;
                if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
                    break;
                }
                continue;
            }
            if should_attempt_zero_toolcall_nudge(zero_toolcall_nudge_attempted, steps, &current) {
                zero_toolcall_nudge_attempted = true;
                let nudge_prompt =
                    build_zero_toolcall_nudge_prompt(&anchored_context, task_input, strict_mode);
                let (nudged, streamed) = run_turn_for_mode(rt, cfg, mode, ui, &nudge_prompt);
                cache_read_file_from_tool_result(file_synopsis_cache, &nudged);
                render_turn_output_for_mode(mode, ui, markdown_render, &nudged, streamed, true);
                if nudged.stop_reason == "provider_error" {
                    current = nudged;
                    break;
                }
                extra_cost += nudged.turn_cost_usd;
                if matches!(mode, LoopMode::ReplVerbose) {
                    record_native_changed_files_for_mode(
                        mode,
                        &nudged.native_tool_calls,
                        changed_files,
                        change_events.as_deref_mut(),
                        ui,
                    );
                } else {
                    collect_native_changed_files(&nudged.native_tool_calls, changed_files);
                }
                steps += 1;
                current = nudged;
                if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
                    break;
                }
                continue;
            }
            // Mid-loop "promise-of-work" detector. Some provider models
            // (notably gpt-5.3-codex via third-party gateways) emit prose
            // like "If you allow, I'll do X next" without populating
            // `tool_calls`, then stop. The existing `zero_toolcall_nudge`
            // only fires at steps <= 1; this branch fires whenever we see
            // a clear pending-action promise with no actionable tool call
            // emitted. Capped at 2 attempts per loop to avoid infinite
            // back-and-forth.
            if pending_action_nudge_count < 2 && looks_like_pending_action_promise(&current.text) {
                pending_action_nudge_count += 1;
                loop_info(
                    mode,
                    ui,
                    "auto-agent: model promised action without tool_calls; nudging continue",
                );
                let nudge_prompt =
                    build_pending_action_continue_prompt(&anchored_context, task_input);
                let (nudged, streamed) = run_turn_for_mode(rt, cfg, mode, ui, &nudge_prompt);
                cache_read_file_from_tool_result(file_synopsis_cache, &nudged);
                render_turn_output_for_mode(mode, ui, markdown_render, &nudged, streamed, true);
                if nudged.stop_reason == "provider_error" {
                    current = nudged;
                    break;
                }
                extra_cost += nudged.turn_cost_usd;
                if matches!(mode, LoopMode::ReplVerbose) {
                    record_native_changed_files_for_mode(
                        mode,
                        &nudged.native_tool_calls,
                        changed_files,
                        change_events.as_deref_mut(),
                        ui,
                    );
                } else {
                    collect_native_changed_files(&nudged.native_tool_calls, changed_files);
                }
                steps += 1;
                current = nudged;
                if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
                    break;
                }
                continue;
            }
            if !malformed_repair_attempted && looks_like_malformed_toolcall_output(&current.text) {
                malformed_repair_attempted = true;
                loop_info(
                    mode,
                    ui,
                    "auto-agent: attempting one strict toolcall-format repair pass",
                );
                let repaired = run_repair_pass_for_mode(rt, cfg, mode, ui, strict_mode);
                if repaired.stop_reason == "provider_error" {
                    render_turn_output_for_mode(mode, ui, markdown_render, &repaired, false, false);
                    current = repaired;
                    break;
                }

                extra_cost += repaired.turn_cost_usd;
                if matches!(mode, LoopMode::ReplVerbose) {
                    record_native_changed_files_for_mode(
                        mode,
                        &repaired.native_tool_calls,
                        changed_files,
                        change_events.as_deref_mut(),
                        ui,
                    );
                } else {
                    collect_native_changed_files(&repaired.native_tool_calls, changed_files);
                }

                if repaired.text.trim() == "NO_TOOLCALLS" {
                    current = repaired;
                    break;
                }

                current = repaired;
                if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
                    break;
                }
                continue;
            }
            break;
        }

        loop_info(
            mode,
            ui,
            &format!("auto-agent: executing {} tool call(s)", toolcall_count),
        );

        for batch in batches {
            let can_run_parallel = batch.concurrency_safe
                && batch.calls.len() > 1
                && rt.next_permission_allow_rules.is_empty()
                && rt.next_additional_directories.is_empty()
                && !is_interactive_approval_mode(&rt.permission_mode);

            if can_run_parallel {
                let mut commands = Vec::new();
                for call in &batch.calls {
                    if let Some(reason) = engine.stop_reason(steps, consecutive_failures) {
                        loop_info(mode, ui, &format!("auto-agent stopped: {}", reason));
                        loop_stop_reason = Some(reason.to_string());
                        break;
                    }
                    commands.push(call.to_command());
                    steps += 1;
                }

                if !commands.is_empty() {
                    loop_info(
                        mode,
                        ui,
                        &format!(
                            "auto-agent: executing concurrent-safe batch in parallel size={}",
                            commands.len()
                        ),
                    );
                    for command in &commands {
                        loop_info(mode, ui, &format!("auto> {}", command));
                    }

                    let tool_results = run_parallel_batch_tool_results(rt, constraints, &commands);
                    let parallel_total = commands.len();
                    for (idx, tool_result) in tool_results.into_iter().enumerate() {
                        let command = commands
                            .get(idx)
                            .cloned()
                            .unwrap_or_else(|| "/toolcall <unknown>".to_string());
                        if let Some(reason) = record_tool_result_observation(
                            cfg,
                            rt,
                            &command,
                            &tool_result,
                            file_synopsis_cache,
                            &mut canonical_observations,
                            &mut failure_memory,
                            &mut consecutive_failures,
                            &mut last_failure_category,
                            &mut consecutive_constraint_blocks,
                            limits.max_consecutive_constraint_blocks,
                        ) {
                            loop_info(mode, ui, &format!("auto-agent stopped: {}", reason));
                            loop_stop_reason = Some(reason);
                            break;
                        }

                        record_changed_files_from_tool_result(
                            mode,
                            &command,
                            &tool_result,
                            changed_files,
                            change_events.as_deref_mut(),
                            ui,
                        );
                        render_turn_output_for_mode(
                            mode,
                            ui,
                            markdown_render,
                            &tool_result,
                            false,
                            false,
                        );
                        loop_emit_progress(mode, ui, idx + 1, parallel_total);
                    }
                }
            } else {
                if batch.concurrency_safe && batch.calls.len() > 1 {
                    loop_info(
                        mode,
                        ui,
                        &format!(
                            "auto-agent: planned concurrent-safe batch size={} (executing sequentially due next-only permissions)",
                            batch.calls.len()
                        ),
                    );
                }

                let sequential_total = batch.calls.len();
                let mut sequential_done = 0usize;
                for call in batch.calls {
                    if let Some(reason) = engine.stop_reason(steps, consecutive_failures) {
                        loop_info(mode, ui, &format!("auto-agent stopped: {}", reason));
                        loop_stop_reason = Some(reason.to_string());
                        break;
                    }

                    let command = call.to_command();
                    cache_read_file_from_command(file_synopsis_cache, &command);
                    steps += 1;
                    loop_info(mode, ui, &format!("auto> {}", command));

                    let (tool_result, stop_reason) = run_sequential_tool_call_with_observation(
                        rt,
                        cfg,
                        &command,
                        constraints,
                        file_synopsis_cache,
                        &mut canonical_observations,
                        &mut failure_memory,
                        &mut consecutive_failures,
                        &mut last_failure_category,
                        &mut consecutive_constraint_blocks,
                        limits.max_consecutive_constraint_blocks,
                    );
                    if let Some(reason) = stop_reason {
                        loop_info(mode, ui, &format!("auto-agent stopped: {}", reason));
                        loop_stop_reason = Some(reason);
                        break;
                    }

                    record_changed_files_from_tool_result(
                        mode,
                        &command,
                        &tool_result,
                        changed_files,
                        change_events.as_deref_mut(),
                        ui,
                    );
                    render_turn_output_for_mode(
                        mode,
                        ui,
                        markdown_render,
                        &tool_result,
                        false,
                        false,
                    );
                    sequential_done += 1;
                    loop_emit_progress(mode, ui, sequential_done, sequential_total);
                }
            }

            if let Some(reason) = engine.stop_reason(steps, consecutive_failures) {
                loop_info(mode, ui, &format!("auto-agent stopped: {}", reason));
                loop_stop_reason = Some(reason.to_string());
                break;
            }
        }

        if let Some(reason) = post_batch_stop_reason(
            &engine,
            steps,
            consecutive_failures,
            consecutive_constraint_blocks,
            limits.max_consecutive_constraint_blocks,
        ) {
            loop_info(mode, ui, &format!("auto-agent stopped: {}", reason));
            loop_stop_reason = Some(reason);
            break;
        }

        let followup = build_followup_prompt_for_loop(
            &engine,
            strict_mode,
            &anchored_context,
            last_failure_category,
            &failure_memory,
            &canonical_observations,
            file_synopsis_cache,
        );
        let (next, streamed) = run_turn_for_mode(rt, cfg, mode, ui, &followup);
        observe_assistant_followup_turn(
            file_synopsis_cache,
            &mut canonical_observations,
            &mut failure_memory,
            &next,
        );
        render_turn_output_for_mode(mode, ui, markdown_render, &next, streamed, true);

        if matches!(mode, LoopMode::ReplVerbose) {
            record_native_changed_files_for_mode(
                mode,
                &next.native_tool_calls,
                changed_files,
                change_events.as_deref_mut(),
                ui,
            );
        }
        if prompt_mode_short_circuits_provider_error(mode) && next.stop_reason == "provider_error" {
            current = next;
            break;
        }

        if let Some(reason) = apply_followup_turn_updates(
            &next,
            &mut extra_cost,
            changed_files,
            &mut last_progress_count,
            &mut no_progress_rounds,
            &mut last_failure_category,
            &mut consecutive_constraint_blocks,
            limits.max_consecutive_constraint_blocks,
        ) {
            loop_info(mode, ui, &format!("auto-agent stopped: {}", reason));
            loop_stop_reason = Some(reason);
            current = next;
            break;
        }
        current = next;

        // Auto-journal: throttled per-iteration checkpoint.
        journal_iterations_done += 1;
        if journal_enabled {
            let due = match journal_last_saved_at {
                None => true,
                Some(t) => t.elapsed() >= journal_interval,
            };
            if due {
                let _ = crate::save_in_loop_journal(
                    rt,
                    task_input,
                    journal_iterations_done,
                    changed_files,
                    change_events.as_deref().map(|v| v.as_slice()).unwrap_or(&[]),
                    journal_started_at_ms,
                    true,
                    None,
                    confidence_gate_stats,
                );
                journal_last_saved_at = Some(Instant::now());
            }
        }

        // Auto-test self-heal: if the iteration grew changed_files,
        // run the project's test command. On failure, inject a
        // user-role feedback message so the next iteration sees it.
        if auto_test_enabled
            && auto_test_attempts < auto_test_max_attempts
            && changed_files.len() > changed_files_len_at_last_test
        {
            let new_slice = changed_files[changed_files_len_at_last_test..].to_vec();
            let results = crate::run_auto_test_guards(&new_slice);
            changed_files_len_at_last_test = changed_files.len();
            if !results.is_empty() {
                loop_info(
                    mode,
                    ui,
                    &format!(
                        "auto_test={} passed={} failed={}",
                        results.len(),
                        results.iter().filter(|r| r.ok).count(),
                        results.iter().filter(|r| !r.ok).count()
                    ),
                );
                if let Some(panel) = ui {
                    for tr in &results {
                        let status = if tr.ok { "ok" } else { "error" };
                        let body = format!("command: {}\n{}", tr.command, tr.output);
                        println!("{}", panel.tool_panel("auto_test", status, &body));
                    }
                }
                let any_failed = results.iter().any(|r| !r.ok);
                if any_failed {
                    let feedback = crate::build_auto_test_feedback_message(&results);
                    rt.push_user_message(&feedback);
                    auto_test_attempts += 1;
                    if auto_test_attempts >= auto_test_max_attempts {
                        loop_info(
                            mode,
                            ui,
                            "auto-agent stopped: auto_test_max_attempts_reached",
                        );
                        loop_stop_reason =
                            Some("auto_test_max_attempts_reached".to_string());
                        break;
                    }
                }
            }
        }

        if !is_auto_loop_continuable_stop_reason(&current.stop_reason) {
            break;
        }
    }

    // A stop (steps, time, no progress) can land right after a tool round,
    // leaving the user with a raw tool result instead of an answer.
    // Spend one tools-disabled call to turn the gathered evidence into one.
    if let Some(reason) = loop_stop_reason.as_deref() {
        let ended_on_tool_output = current.is_tool_result || rt.last_message_is_tool_result();
        if ended_on_tool_output && current.stop_reason != "provider_error" {
            loop_info(
                mode,
                ui,
                "auto-agent: budget reached; writing final answer from gathered evidence (tools disabled)",
            );
            if let Some(answer) = rt.wrap_up_without_tools(task_input, reason) {
                render_turn_output_for_mode(mode, ui, markdown_render, &answer, false, false);
                extra_cost += answer.turn_cost_usd;
                current = answer;
            } else {
                eprintln!(
                    "auto-agent finalization failed; task completion is unconfirmed (stop reason: {}).",
                    reason
                );
            }
        }
    }

    // Final journal save with loop_running=false so the next REPL
    // launch's auto-resume detector skips this checkpoint (it would
    // otherwise see a stale "still running" snapshot and prompt to
    // resume a loop that already terminated normally).
    if journal_enabled {
        let _ = crate::save_in_loop_journal(
            rt,
            task_input,
            journal_iterations_done,
            changed_files,
            change_events.as_deref().map(|v| v.as_slice()).unwrap_or(&[]),
            journal_started_at_ms,
            false,
            loop_stop_reason.clone(),
            confidence_gate_stats,
        );
    }

    (current, extra_cost, steps, loop_stop_reason)
}

fn run_auto_tool_loop(
    rt: &mut Runtime,
    cfg: &AppConfig,
    ui: &Ui,
    task_input: &str,
    markdown_render: bool,
    initial_result: &runtime::TurnResult,
    _max_steps: usize,
    changed_files_session: &mut Vec<String>,
    change_events_session: &mut Vec<String>,
    strict_mode: bool,
    speed: ExecutionSpeed,
    constraints: ToolExecutionConstraints,
    limits: AutoLoopLimits,
    previous_loop_stop_reason: Option<&str>,
    file_synopsis_cache: &mut FileSynopsisCache,
    confidence_gate_stats: &mut ConfidenceGateStats,
) -> (runtime::TurnResult, f64, Option<String>) {
    let (current, extra_cost, _steps, loop_stop_reason) = run_tool_loop_core(
        rt,
        cfg,
        task_input,
        markdown_render,
        initial_result,
        changed_files_session,
        Some(change_events_session),
        strict_mode,
        speed,
        constraints,
        limits,
        previous_loop_stop_reason,
        file_synopsis_cache,
        confidence_gate_stats,
        LoopMode::ReplVerbose,
        Some(ui),
    );
    (current, extra_cost, loop_stop_reason)
}

fn run_prompt_auto_tool_loop(
    rt: &mut Runtime,
    cfg: &AppConfig,
    task_input: &str,
    initial_result: &runtime::TurnResult,
    changed_files: &mut Vec<String>,
    strict_mode: bool,
    speed: ExecutionSpeed,
    constraints: ToolExecutionConstraints,
    limits: AutoLoopLimits,
    previous_loop_stop_reason: Option<&str>,
    file_synopsis_cache: &mut FileSynopsisCache,
    confidence_gate_stats: &mut ConfidenceGateStats,
) -> (runtime::TurnResult, f64, usize, Option<String>) {
    run_tool_loop_core(
        rt,
        cfg,
        task_input,
        false,
        initial_result,
        changed_files,
        None,
        strict_mode,
        speed,
        constraints,
        limits,
        previous_loop_stop_reason,
        file_synopsis_cache,
        confidence_gate_stats,
        LoopMode::PromptCompact,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::{classify_round_progress, RoundProgress};

    #[test]
    fn progress_when_changed_files_grow() {
        // Even with no successful tool calls (e.g. native call ran but
        // returned ok=false), a growing changed_files set is real work.
        let got = classify_round_progress(3, 1, false);
        assert_eq!(got, RoundProgress::FilesChanged);
    }

    #[test]
    fn progress_when_only_read_only_tool_succeeds() {
        // No new file writes, but at least one tool call succeeded —
        // this is the regression case: prior logic would have called
        // this "no progress" and eventually tripped the circuit breaker
        // mid-investigation.
        let got = classify_round_progress(2, 2, true);
        assert_eq!(got, RoundProgress::ReadOnlyToolSuccess);
    }

    #[test]
    fn no_progress_when_all_calls_failed_and_no_files_changed() {
        // A round where every tool call errored AND nothing was written.
        // This is the only state that should advance the no_progress
        // counter toward the stop threshold.
        let got = classify_round_progress(0, 0, false);
        assert_eq!(got, RoundProgress::Nothing);
    }

    #[test]
    fn files_changed_wins_over_read_only_when_both_present() {
        // If a round both wrote a file AND had successful read-only
        // calls, classify as FilesChanged so last_progress_count is
        // updated correctly.
        let got = classify_round_progress(5, 4, true);
        assert_eq!(got, RoundProgress::FilesChanged);
    }
}
