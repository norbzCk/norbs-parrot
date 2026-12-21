use crate::{agent, config::Config};
use anyhow::Result;
use std::{io::Write, sync::Arc, time::SystemTime};
use tokio_cron_scheduler::{Job, JobScheduler};

/// Run every `[[jobs]]` entry on its cron schedule until Ctrl-C.
/// Scheduled runs are unattended: the agent can edit, test and commit on a
/// feature branch, but pushing is disabled.
pub async fn run(cfg: Config) -> Result<()> {
    if cfg.jobs.is_empty() {
        anyhow::bail!("no [[jobs]] in the config file; add one first");
    }
    let cfg = Arc::new(cfg);
    let sched = JobScheduler::new().await?;

    for job in cfg.jobs.clone() {
        let cfg = cfg.clone();
        let cron = job.cron.clone();
        println!("scheduled '{}' ({})", job.name, cron);

        sched
            .add(Job::new_async(cron.as_str(), move |_id, _lock| {
                let cfg = cfg.clone();
                let job = job.clone();
                Box::pin(async move {
                    let workspace = job.workspace.clone().unwrap_or_else(|| cfg.agent.workspace.clone());
                    println!("[{}] starting", job.name);
                    let result = match agent::build(&cfg, &workspace, false) {
                        Ok(agent) => match agent.prompt(job.prompt.as_str()).await {
                            Ok(resp) => resp.output(),
                            Err(e) => format!("FAILED: {e}"),
                        },
                        Err(e) => format!("FAILED to build agent: {e}"),
                    };
                    println!("[{}] finished:\n{}\n", job.name, result);
                    log_run(&job.name, &result);
                })
            })?)
            .await?;
    }

    sched.start().await?;
    println!("scheduler running; press Ctrl-C to stop");
    tokio::signal::ctrl_c().await?;
    Ok(())
}

/// Append each run's result to `devagent-runs.log` in the current directory.
fn log_run(name: &str, result: &str) {
    let ts = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open("devagent-runs.log") {
        let _ = writeln!(f, "=== {name} @ unix {ts} ===\n{result}\n");
    }
}
