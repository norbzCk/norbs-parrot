//! The event pipeline at the heart of every agent run.
//!
//! `stream_once` consumes a Rig stream and emits [`RunEvent`]s to a consumer.
//! Loop detection, Ctrl-C handling, token accounting and run logging live here
//! so the terminal UI, the scheduler and the eval harness all behave the same.

use crate::{checkpoint::CheckpointStore, policy::Mode, profile::ModelState, runlog};
use anyhow::{anyhow, Result};
use futures::StreamExt;
use rig::{
    agent::{Agent, AgentRunner, MultiTurnStreamItem},
    completion::Message,
    message::{AssistantContent, ToolResultContent},
    streaming::{Item, PartKind, StreamEvent},
};
use serde_json::{json, Map, Value};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// What a run is about; written to the run log.
#[derive(Clone)]
pub struct RunMeta {
    pub session: String,
    pub prompt: String,
    pub workspace: String,
    pub mode: String,
    pub model: String,
    pub profile: String,
    pub job: Option<String>,
    /// Session id of the parent run, for delegated subagents.
    pub parent: Option<String>,
}

impl RunMeta {
    pub fn log_fields(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("prompt".into(), json!(runlog::clip(&self.prompt, 4000)));
        m.insert("workspace".into(), json!(self.workspace));
        m.insert("mode".into(), json!(self.mode));
        m.insert("model".into(), json!(self.model));
        m.insert("profile".into(), json!(self.profile));
        if let Some(job) = &self.job {
            m.insert("job".into(), json!(job));
        }
        if let Some(parent) = &self.parent {
            m.insert("parent_session".into(), json!(parent));
        }
        m
    }
}

/// One observable step of a run.
#[derive(Debug, Clone)]
pub enum RunEvent {
    TextDelta(String),
    ReasoningDelta(String),
    TextEnded,
    ReasoningEnded,
    ToolStreamStarted { name: String },
    ToolStreamArgs { name: String, args: Map<String, Value> },
    ToolStarted { name: String, args: Map<String, Value> },
    ToolFinished { name: String, ok: bool, text: String },
    Usage { input: u64, output: u64 },
    Retry,
    Warning(String),
    ProfileChanged { profile: String, model: String },
    Final { output: String, messages: Vec<Message> },
    Stopped { reason: String },
}

pub trait RunConsumer {
    fn on_event(&mut self, event: &RunEvent);
    fn on_tick(&mut self, _frame: usize, _elapsed: f32) {}
}

#[derive(Default)]
pub struct SilentConsumer;

impl RunConsumer for SilentConsumer {
    fn on_event(&mut self, _event: &RunEvent) {}
}

#[derive(Clone)]
pub struct RunOptions {
    pub mode: Mode,
    pub nudge_on_no_tools: bool,
    pub max_turns: Option<usize>,
    pub checkpoints: Option<CheckpointStore>,
    pub model_state: Option<Arc<ModelState>>,
}

#[derive(Default, Debug, Clone)]
pub struct RunResult {
    pub output: String,
    pub messages: Vec<Message>,
    pub tool_calls: usize,
    pub turns: usize,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

#[derive(Default)]
struct Counters {
    tool_calls: usize,
    turns: usize,
    tokens_in: u64,
    tokens_out: u64,
}

struct TurnResult {
    output: String,
    messages: Vec<Message>,
}

const LOOP_LIMIT: usize = 3;
const NUDGE_PROMPT: &str = "You did not call any tool. Apply the change with edit_file or write_file now.";
const NO_ACTION_WARNING: &str = "The model replied with code but changed nothing";

fn result_text(content: &[ToolResultContent]) -> String {
    content
        .iter()
        .map(|c| match c {
            ToolResultContent::Text(t) => t.text.clone(),
            ToolResultContent::Json { value } => value.to_string(),
            _ => "[non-text result]".to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Heuristic: does this reply look like the model wrote code or described a
/// file change in prose instead of calling an edit tool?
pub fn reply_looks_unapplied(answer: &str) -> bool {
    let lower = answer.to_ascii_lowercase();
    if lower.matches("```").count() >= 2 {
        return true;
    }
    const PHRASES: &[&str] = &[
        "here is the code",
        "here's the code",
        "here is the updated",
        "here's the updated",
        "here is the fix",
        "here's the fix",
        "create a new file",
        "create the file",
        "save this as",
        "save it as",
        "write the following",
        "add the following",
        "replace the",
        "you can use the following",
        "i would edit",
        "i would change",
        "the file should be",
    ];
    PHRASES.iter().any(|p| lower.contains(p))
}

/// Should the run send the one allowed "you did not call a tool" follow-up?
pub fn should_nudge(mode: Mode, tool_calls: usize, answer: &str, already_nudged: bool) -> bool {
    mode != Mode::Plan
        && !already_nudged
        && tool_calls == 0
        && reply_looks_unapplied(answer)
}

fn make_runner(
    agent: &Agent,
    prompt: &str,
    history: Vec<Message>,
    opts: &RunOptions,
) -> AgentRunner {
    let mut runner = agent.prompt(prompt);
    if !history.is_empty() {
        runner = runner.history(history);
    }
    if let Some(max_turns) = opts.max_turns {
        runner = runner.max_turns(max_turns);
    }
    runner
}

/// Run one user request through the agent, including the no-action nudge.
/// Logs `run_start`, `tool_call`, `tool_result`, `nudge` and `run_end`.
pub async fn execute<C: RunConsumer>(
    agent: &Agent,
    prompt: &str,
    history: Vec<Message>,
    meta: &RunMeta,
    consumer: &mut C,
    opts: &RunOptions,
) -> Result<RunResult> {
    let mut start_fields = meta.log_fields();
    if let Some(job) = &meta.job {
        start_fields.insert("job".into(), json!(job));
    }
    if let Some(state) = &opts.model_state {
        state.set_session(&meta.session);
        state.reset_run_signals();
    }
    runlog::event("run_start", &meta.session, Value::Object(start_fields));
    if let Some(cp) = &opts.checkpoints {
        cp.begin_run(&meta.session);
    }
    let started = Instant::now();
    let mut counters = Counters::default();

    let first = match stream_once(
        make_runner(agent, prompt, history.clone(), opts),
        meta,
        consumer,
        &mut counters,
        opts.model_state.as_deref(),
    )
    .await
    {
        Ok(turn) => turn,
        Err(e) => {
            log_end(meta, &counters, started, Err(&e), None);
            return Err(e);
        }
    };

    let mut final_output = first.output.clone();
    let mut messages = first.messages.clone();
    let mut nudge_error = None;

    if should_nudge(opts.mode, counters.tool_calls, &first.output, false) {
        consumer.on_event(&RunEvent::Warning(NO_ACTION_WARNING.to_string()));
        if opts.nudge_on_no_tools {
            runlog::event(
                "nudge",
                &meta.session,
                json!({ "reason": NO_ACTION_WARNING, "prompt": NUDGE_PROMPT }),
            );
            let mut nudge_history = history;
            nudge_history.extend(first.messages.iter().cloned());
            match stream_once(
                make_runner(agent, NUDGE_PROMPT, nudge_history, opts),
                meta,
                consumer,
                &mut counters,
                opts.model_state.as_deref(),
            )
            .await
            {
                Ok(second) => {
                    final_output = second.output;
                    messages.extend(second.messages);
                }
                Err(e) => nudge_error = Some(e),
            }
        }
    }

    if let Some(e) = nudge_error {
        log_end(meta, &counters, started, Err(&e), None);
        return Err(e);
    }

    let result = RunResult {
        output: final_output,
        messages,
        tool_calls: counters.tool_calls,
        turns: counters.turns,
        tokens_in: counters.tokens_in,
        tokens_out: counters.tokens_out,
    };
    consumer.on_event(&RunEvent::Final {
        output: result.output.clone(),
        messages: result.messages.clone(),
    });
    log_end(meta, &counters, started, Ok(()), Some(&result.output));
    Ok(result)
}

fn status_of(e: &anyhow::Error) -> &'static str {
    match e.to_string().as_str() {
        "interrupted" => "interrupted",
        "loop detected" => "loop",
        _ => "error",
    }
}

fn log_end(
    meta: &RunMeta,
    counters: &Counters,
    started: Instant,
    outcome: std::result::Result<(), &anyhow::Error>,
    answer: Option<&str>,
) {
    let mut fields = Map::new();
    fields.insert("secs".into(), json!(started.elapsed().as_secs_f32()));
    fields.insert("tool_calls".into(), json!(counters.tool_calls));
    fields.insert("turns".into(), json!(counters.turns));
    fields.insert("tokens_in".into(), json!(counters.tokens_in));
    fields.insert("tokens_out".into(), json!(counters.tokens_out));
    if let Some(job) = &meta.job {
        fields.insert("job".into(), json!(job));
    }
    match outcome {
        Ok(()) => {
            fields.insert("status".into(), json!("ok"));
            fields.insert("error".into(), Value::Null);
            fields.insert(
                "answer".into(),
                json!(answer.map(|a| runlog::clip(a, 4000))),
            );
        }
        Err(e) => {
            fields.insert("status".into(), json!(status_of(e)));
            fields.insert("error".into(), json!(e.to_string()));
            fields.insert("answer".into(), Value::Null);
        }
    }
    runlog::event("run_end", &meta.session, Value::Object(fields));
}

async fn stream_once<C: RunConsumer>(
    runner: AgentRunner,
    meta: &RunMeta,
    consumer: &mut C,
    counters: &mut Counters,
    model_state: Option<&ModelState>,
) -> Result<TurnResult> {
    let started = Instant::now();
    let mut recent_calls: Vec<String> = Vec::new();
    let mut consecutive_errors = 0usize;
    let mut current_profile = meta.profile.clone();
    let mut stream = Box::pin(runner.stream());
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut ticker = tokio::time::interval(Duration::from_millis(90));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut draft_name: Option<String> = None;
    let mut draft_json = String::new();
    let mut frame = 0usize;

    loop {
        tokio::select! {
            item = stream.next() => {
                let Some(item) = item else {
                    return Err(anyhow!("the run ended without a final response"));
                };
                let item = item.map_err(|e| anyhow!("{e}"))?;
                if let Some(state) = model_state {
                    let now = state.active_name();
                    if now != current_profile {
                        let model = state.profile(&now).map(|p| p.model).unwrap_or_default();
                        current_profile = now.clone();
                        consumer.on_event(&RunEvent::ProfileChanged { profile: now, model });
                    }
                }

                match item {
                    MultiTurnStreamItem::StreamAssistantItem(Item::Event(ev)) => match ev {
                        StreamEvent::Start { kind: PartKind::ToolCall, name: Some(name), .. } => {
                            draft_name = Some(name.as_str().to_string());
                            draft_json.clear();
                            consumer.on_event(&RunEvent::ToolStreamStarted {
                                name: name.as_str().to_string(),
                            });
                        }
                        StreamEvent::Arguments { json, .. } => {
                            draft_json.push_str(&json);
                            if let Some(name) = &draft_name {
                                let partial = rig::streaming::parse_partial_arguments(&draft_json);
                                consumer.on_event(&RunEvent::ToolStreamArgs {
                                    name: name.clone(),
                                    args: partial,
                                });
                            }
                        }
                        StreamEvent::End { content: AssistantContent::Text(_), .. } => {
                            consumer.on_event(&RunEvent::TextEnded);
                        }
                        StreamEvent::End { content: AssistantContent::Reasoning(_), .. } => {
                            consumer.on_event(&RunEvent::ReasoningEnded);
                        }
                        StreamEvent::Text { text, .. } => {
                            draft_name = None;
                            draft_json.clear();
                            consumer.on_event(&RunEvent::TextDelta(text));
                        }
                        StreamEvent::Reasoning { text, .. } => {
                            draft_name = None;
                            draft_json.clear();
                            consumer.on_event(&RunEvent::ReasoningDelta(text));
                        }
                        _ => {}
                    },
                    MultiTurnStreamItem::ToolExecutionStarted { tool_call } => {
                        counters.tool_calls += 1;
                        let name = tool_call.function.name.clone();
                        let args = tool_call.function.arguments.clone();
                        let args_value = Value::Object(args.clone());
                        runlog::event(
                            "tool_call",
                            &meta.session,
                            json!({
                                "name": &name,
                                "args": runlog::clip(&args_value.to_string(), 1500),
                            }),
                        );
                        let signature = format!("{name}:{args_value}");
                        recent_calls.push(signature);
                        if recent_calls.len() > LOOP_LIMIT {
                            recent_calls.remove(0);
                        }
                        if recent_calls.len() == LOOP_LIMIT
                            && recent_calls.iter().all(|c| c == &recent_calls[0])
                        {
                            let can_escalate = model_state.is_some_and(|state| {
                                state.escalation().is_enabled()
                                    && state.escalation().has_trigger("loop_guard")
                                    && state.escalation().profile.as_deref() != Some(state.active_name().as_str())
                            });
                            if can_escalate {
                                if let Some(state) = model_state {
                                    state.set_loop_guard(true);
                                }
                                recent_calls.clear();
                                consumer.on_event(&RunEvent::Warning(
                                    "repeated tool call detected; escalating to the configured profile".into(),
                                ));
                            } else {
                                consumer.on_event(&RunEvent::Stopped {
                                    reason: "loop".into(),
                                });
                                return Err(anyhow!("loop detected"));
                            }
                        }
                        consumer.on_event(&RunEvent::ToolStarted {
                            name: name.to_string(),
                            args,
                        });
                    }
                    MultiTurnStreamItem::ToolResult { tool_result } => {
                        let text = result_text(&tool_result.content);
                        let ok = !(tool_result.is_error
                            || text.trim_start().starts_with("ERROR"));
                        if ok {
                            consecutive_errors = 0;
                        } else {
                            consecutive_errors += 1;
                        }
                        if let Some(state) = model_state {
                            state.set_tool_errors(consecutive_errors);
                        }
                        runlog::event(
                            "tool_result",
                            &meta.session,
                            json!({
                                "name": tool_result.name.to_string(),
                                "ok": ok,
                                "text": runlog::clip(&text, 2000),
                            }),
                        );
                        consumer.on_event(&RunEvent::ToolFinished {
                            name: tool_result.name.to_string(),
                            ok,
                            text,
                        });
                    }
                    MultiTurnStreamItem::CompletionCall(call) => {
                        let input = call.usage.input_tokens.unwrap_or(0);
                        let output = call.usage.output_tokens.unwrap_or(0);
                        counters.turns += 1;
                        counters.tokens_in += input;
                        counters.tokens_out += output;
                        consumer.on_event(&RunEvent::Usage { input, output });
                    }
                    MultiTurnStreamItem::ModelTurnRetried { .. } => {
                        consumer.on_event(&RunEvent::Retry);
                    }
                    MultiTurnStreamItem::FinalResponse(resp) => {
                        let output = resp.output();
                        let messages = resp.messages().to_vec();
                        return Ok(TurnResult { output, messages });
                    }
                    _ => {}
                }
            }
            _ = ticker.tick() => {
                frame = frame.wrapping_add(1);
                consumer.on_tick(frame, started.elapsed().as_secs_f32());
            }
            _ = &mut ctrl_c => {
                consumer.on_event(&RunEvent::Stopped {
                    reason: "interrupted".into(),
                });
                return Err(anyhow!("interrupted"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heuristic_detects_code_and_file_phrases() {
        assert!(reply_looks_unapplied("Here is the code:\n```python\nprint(1)\n```"));
        assert!(reply_looks_unapplied("Create a new file and paste this in."));
        assert!(reply_looks_unapplied("Here's the updated function."));
        assert!(!reply_looks_unapplied("I read the file and it looks fine."));
        assert!(!reply_looks_unapplied("The tests pass."));
    }

    #[test]
    fn nudge_respects_plan_mode_tools_and_single_shot() {
        let code = "```python\nx = 1\n```";
        assert!(should_nudge(Mode::Ask, 0, code, false));
        assert!(should_nudge(Mode::Auto, 0, code, false));
        assert!(!should_nudge(Mode::Plan, 0, code, false));
        assert!(!should_nudge(Mode::Ask, 1, code, false));
        assert!(!should_nudge(Mode::Ask, 0, code, true));
        assert!(!should_nudge(Mode::Ask, 0, "Done.", false));
    }
}
