//! Orchestration module managing multi-session and multi-bot cluster execution.

use crate::application::automation::BotRunnerInstance;
use crate::errors::{OxideError, format_error_chain};
use tokio::task::JoinSet;
use tracing::{error, info, warn};

/// Specification for an initialized bot instance running in the cluster.
pub struct BotInstance {
    /// Phone number identifying the Telegram account session.
    pub session_phone: String,
    /// Human-readable bot name.
    pub bot_name: String,
    /// Initialized bot runtime runner.
    pub runner: Box<dyn BotRunnerInstance>,
}

impl BotInstance {
    pub fn new(
        session_phone: impl Into<String>,
        bot_name: impl Into<String>,
        runner: Box<dyn BotRunnerInstance>,
    ) -> Self {
        Self {
            session_phone: session_phone.into(),
            bot_name: bot_name.into(),
            runner,
        }
    }
}

impl<R: BotRunnerInstance> From<(String, String, R)> for BotInstance {
    fn from((session_phone, bot_name, runner): (String, String, R)) -> Self {
        Self::new(session_phone, bot_name, Box::new(runner))
    }
}

impl From<(String, String, Box<dyn BotRunnerInstance>)> for BotInstance {
    fn from(
        (session_phone, bot_name, runner): (String, String, Box<dyn BotRunnerInstance>),
    ) -> Self {
        Self::new(session_phone, bot_name, runner)
    }
}

/// Cluster coordinator managing concurrent execution of multiple bot scripts across multiple sessions.
pub struct MultiBotCluster;

impl MultiBotCluster {
    /// Spawns and manages a collection of initialized `BotRunnerInstance` tasks concurrently.
    ///
    /// Each bot runs in an isolated task inside a `JoinSet`.
    /// If one bot fails or finishes, remaining instances continue operating until all exit.
    /// Pressing Ctrl+C broadcasts shutdown to all active instances and awaits graceful termination.
    pub async fn run_instances<I: Into<BotInstance>>(runners: Vec<I>) -> Result<(), OxideError> {
        let instances: Vec<BotInstance> = runners.into_iter().map(Into::into).collect();
        let total = instances.len();
        info!(total, "Starting multi-session bot cluster instances");

        let mut join_set: JoinSet<(String, String, Result<(), String>)> = JoinSet::new();
        let mut stop_senders = Vec::with_capacity(total);

        for instance in instances {
            let phone = instance.session_phone;
            let bot_name = instance.bot_name;
            let mut runner = instance.runner;
            stop_senders.push(runner.stop_sender());

            join_set.spawn(async move {
                let res = runner
                    .run_event_loop()
                    .await
                    .map_err(|e| format_error_chain(&e));
                (phone, bot_name, res)
            });
        }

        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);
        let mut shutdown_broadcast = false;

        loop {
            tokio::select! {
                signal = &mut ctrl_c, if !shutdown_broadcast => {
                    shutdown_broadcast = true;
                    match signal {
                        Ok(()) => info!("Multi-session cluster received Ctrl+C; shutting down all bots..."),
                        Err(e) => warn!(error = %e, "Failed to capture Ctrl+C signal"),
                    }
                    for tx in &stop_senders {
                        tx.send_replace(true);
                    }
                }
                joined = join_set.join_next() => {
                    match joined {
                        Some(Ok((phone, bot_name, Ok(())))) => {
                            info!(phone = %phone, bot = %bot_name, "Bot instance terminated gracefully");
                        }
                        Some(Ok((phone, bot_name, Err(err)))) => {
                            error!(phone = %phone, bot = %bot_name, error = %err, "Bot instance stopped with error");
                        }
                        Some(Err(join_err)) => {
                            error!(error = %join_err, "Bot instance task panicked or aborted");
                        }
                        None => break,
                    }
                }
            }
        }

        info!("All multi-session bot cluster instances stopped");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use tokio::sync::watch;

    struct InstantStopRunner {
        stop_tx: watch::Sender<bool>,
        delay_ms: u64,
    }

    impl InstantStopRunner {
        fn new(delay_ms: u64) -> Self {
            let (stop_tx, _) = watch::channel(false);
            Self { stop_tx, delay_ms }
        }
    }

    #[async_trait]
    impl BotRunnerInstance for InstantStopRunner {
        fn stop_sender(&self) -> watch::Sender<bool> {
            self.stop_tx.clone()
        }

        async fn run_event_loop(&mut self) -> Result<(), OxideError> {
            let mut rx = self.stop_tx.subscribe();
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)) => Ok(()),
                _ = rx.changed() => Ok(()),
            }
        }
    }

    #[tokio::test]
    async fn cluster_exits_automatically_when_all_runners_finish() {
        let runners = vec![
            (
                "+100".to_string(),
                "bot_a".to_string(),
                InstantStopRunner::new(20),
            ),
            (
                "+200".to_string(),
                "bot_b".to_string(),
                InstantStopRunner::new(40),
            ),
        ];

        let res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            MultiBotCluster::run_instances(runners),
        )
        .await;

        assert!(
            res.is_ok(),
            "Cluster hung instead of terminating when bots exited"
        );
        assert!(res.unwrap().is_ok());
    }
}
