use crate::{
    agent,
    checkpoint::CheckpointStore,
    config::{Config, JobConfig},
    delivery,
    mcp::McpHub,
    policy::{Mode, Policy},
    profile::ModelState,
    run, runlog, session,
    tools::todo,
};
use anyhow::{anyhow, Result};
use serde_json::json;
use std::{
    io::Write,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::SystemTime,
};
use tokio_cron_scheduler::{Job, JobScheduler};

struct RunningGuard(Arc<AtomicBool>);
impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn try_acquire(running: &Arc<AtomicBool>) -> Option<RunningGuard> {
    if running.swap(true, Ordering::SeqCst) {
        None
    } else {
        Some(RunningGuard(running.clone()))
    }
}

fn job_mode(job: &JobConfig) -> Result<Mode> {
    job.mode
        .as_deref()
        .unwrap_or("plan")
        .parse()
        .map_err(|e: String| anyhow!("job '{}': {e}", job.name))
}

/// Run every `[[jobs]]` entry on its cron schedule until Ctrl-C, or run each
/// job exactly once with `once = true`.
///
/// Scheduled runs are unattended, so nobody can approve anything. Each job has a
/// `mode` (default `plan`: read-only plus trusted test/check commands). Pushing is
/// always disabled. A job that is still running when its next tick arrives is skipped.
pub async fn run(cfg: Config, once: bool) -> Result<()> {
    if cfg.jobs.is_empty() {
        anyhow::bail!("no [[jobs]] in the config file; add one first");
    }
    let cfg = Arc::new(cfg);
    if once {
        for job in cfg.jobs.clone() {
            let mode = job_mode(&job)?;
            let (result, ok, session_id) = execute_job(&cfg, &job, mode).await;
            finish_job(&cfg, &job, &session_id, result, ok).await;
        }
        return Ok(());
    }

    let sched = JobScheduler::new().await?;
    for job in cfg.jobs.clone() {
        let mode = job_mode(&job)?;
        let cron = job.cron.clone();
        println!("scheduled '{}' ({}) in {} mode", job.name, cron, mode.as_str());

        let cfg = cfg.clone();
        let running = Arc::new(AtomicBool::new(false));

        sched
            .add(Job::new_async(cron.as_str(), move |_id, _lock| {
                let cfg = cfg.clone();
                let job = job.clone();
                let running = running.clone();
                Box::pin(async move {
                    let Some(_guard) = try_acquire(&running) else {
                        println!("[{}] previous run still in progress; skipping this tick", job.name);
                        return;
                    };
                    let (result, ok, session_id) = execute_job(&cfg, &job, mode).await;
                    finish_job(&cfg, &job, &session_id, result, ok).await;
                })
            })?)
            .await?;
    }

    sched.start().await?;
    println!("scheduler running; press Ctrl-C to stop");
    tokio::signal::ctrl_c().await?;
    Ok(())
}

async fn execute_job(cfg: &Config, job: &JobConfig, mode: Mode) -> (String, bool, String) {
    let workspace = crate::config::expand_tilde(
        &job.workspace.clone().unwrap_or_else(|| cfg.agent.workspace.clone()),
    );
    let session_id = session::new_session_id();
    println!("[{}] starting", job.name);
    let policy = Arc::new(Policy::new(mode, false, cfg.agent.auto_approve_commands.clone()));
    policy.set_web_allow(cfg.web.allow.clone(), cfg.web.allow_localhost);
    policy.set_allow_unattended_escalation(job.allow_escalation);
    let model_state = match ModelState::new(cfg, None) {
        Ok(s) => Arc::new(s),
        Err(e) => return (format!("FAILED to build profile state: {e}"), false, session_id),
    };
    let active = model_state.active_profile();
    let checkpoints = CheckpointStore::new(std::path::Path::new(&workspace));
    let mcp_hub = McpHub::connect_all(&cfg.mcp_servers, &policy).await;
    let output = match agent::build(
        cfg,
        &workspace,
        policy,
        todo::new_store(Vec::new()),
        checkpoints.clone(),
        model_state.clone(),
        mcp_hub.tools(),
    ) {
        Ok(agent) => {
            let meta = run::RunMeta {
                session: session_id.clone(),
                prompt: job.prompt.clone(),
                workspace: workspace.clone(),
                mode: mode.as_str().to_string(),
                model: active.model.clone(),
                profile: active.name.clone(),
                job: Some(job.name.clone()),
                parent: None,
            };
            let mut consumer = run::SilentConsumer;
            let opts = run::RunOptions {
                mode,
                nudge_on_no_tools: cfg.agent.nudge_on_no_tools,
                max_turns: None,
                checkpoints: Some(checkpoints),
                model_state: Some(model_state),
            };
            match run::execute(&agent, &job.prompt, Vec::new(), &meta, &mut consumer, &opts).await {
                Ok(resp) => (resp.output, true),
                Err(e) => (format!("FAILED: {e}"), false),
            }
        }
        Err(e) => (format!("FAILED to build agent: {e}"), false),
    };
    mcp_hub.close_all().await;
    let (result, ok) = output;
    (crate::redact::scrub_str(&result), ok, session_id)
}

async fn finish_job(
    cfg: &Config,
    job: &JobConfig,
    session_id: &str,
    result: String,
    ok: bool,
) {
    println!("[{}] finished:\n{}\n", job.name, result);
    log_run(&job.name, &result);
    let reports = delivery::deliver_job(cfg, job, &result, ok).await;
    for report in reports {
        let mark = if report.ok { "sent" } else { "FAILED" };
        println!("[{}] delivery {} {}: {}", job.name, report.channel, mark, report.detail);
        runlog::event(
            "delivery",
            session_id,
            json!({
                "job": job.name,
                "channel": report.channel,
                "ok": report.ok,
                "detail": report.detail,
            }),
        );
    }
}

/// Append each run's result to `norbs-parrot-runs.log` in the current directory
/// (a human-readable companion to the structured JSONL log).
fn log_run(name: &str, result: &str) {
    let ts = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("norbs-parrot-runs.log")
    {
        let _ = writeln!(f, "=== {name} @ unix {ts} ===\n{result}\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_guard_skips_second_and_resets_on_drop() {
        let running = Arc::new(AtomicBool::new(false));
        let first = try_acquire(&running);
        assert!(first.is_some());
        assert!(try_acquire(&running).is_none());
        drop(first);
        let second = try_acquire(&running);
        assert!(second.is_some());
        drop(second);
        assert!(!running.load(Ordering::SeqCst));
    }
}
