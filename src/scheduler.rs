use crate::{
    agent,
    config::Config,
    policy::{Mode, Policy},
    runlog, session,
};
use anyhow::{anyhow, Result};
use serde_json::json;
use std::{
    io::Write,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Instant, SystemTime},
};
use tokio_cron_scheduler::{Job, JobScheduler};

/// Run every `[[jobs]]` entry on its cron schedule until Ctrl-C.
///
/// Scheduled runs are unattended, so nobody can approve anything. Each job has a
/// `mode` (default `plan`: read-only plus trusted test/check commands). Pushing is
/// always disabled. A job that is still running when its next tick arrives is skipped.
pub async fn run(cfg: Config) -> Result<()> {
    if cfg.jobs.is_empty() {
        anyhow::bail!("no [[jobs]] in the config file; add one first");
    }
    let cfg = Arc::new(cfg);
    let sched = JobScheduler::new().await?;

    for job in cfg.jobs.clone() {
        let mode: Mode = job
            .mode
            .as_deref()
            .unwrap_or("plan")
            .parse()
            .map_err(|e: String| anyhow!("job '{}': {e}", job.name))?;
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
                    if running.swap(true, Ordering::SeqCst) {
                        println!("[{}] previous run still in progress; skipping this tick", job.name);
                        return;
                    }
                    let workspace = job.workspace.clone().unwrap_or_else(|| cfg.agent.workspace.clone());
                    let session_id = session::new_session_id();
                    println!("[{}] starting", job.name);
                    runlog::event(
                        "run_start",
                        &session_id,
                        json!({
                            "job": job.name,
                            "prompt": runlog::clip(&job.prompt, 4000),
                            "workspace": workspace,
                            "mode": mode.as_str(),
                            "model": cfg.llm.model,
                        }),
                    );

                    let started = Instant::now();
                    let policy = Arc::new(Policy::new(mode, false, cfg.agent.auto_approve_commands.clone()));
                    let (status, result) = match agent::build(&cfg, &workspace, policy) {
                        Ok(agent) => match agent.prompt(job.prompt.as_str()).await {
                            Ok(resp) => ("ok", resp.output()),
                            Err(e) => ("error", format!("FAILED: {e}")),
                        },
                        Err(e) => ("error", format!("FAILED to build agent: {e}")),
                    };

                    runlog::event(
                        "run_end",
                        &session_id,
                        json!({
                            "job": job.name,
                            "status": status,
                            "secs": started.elapsed().as_secs_f32(),
                            "answer": runlog::clip(&result, 4000),
                        }),
                    );
                    println!("[{}] finished:\n{}\n", job.name, result);
                    log_run(&job.name, &result);
                    running.store(false, Ordering::SeqCst);
                })
            })?)
            .await?;
    }

    sched.start().await?;
    println!("scheduler running; press Ctrl-C to stop");
    tokio::signal::ctrl_c().await?;
    Ok(())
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
