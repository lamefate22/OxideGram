//! Background timer scheduling and shutdown signal helpers for Lua bots.

use mlua::{Function, Lua, RegistryKey};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::watch;

/// Manager tracking active background interval and timeout timers.
pub struct TimerHub {
    next_id: std::sync::atomic::AtomicU64,
    cancel_txs: StdMutex<HashMap<u64, tokio::sync::oneshot::Sender<()>>>,
    event_tx: tokio::sync::mpsc::Sender<Arc<RegistryKey>>,
}

impl TimerHub {
    pub fn new(event_tx: tokio::sync::mpsc::Sender<Arc<RegistryKey>>) -> Self {
        Self {
            next_id: std::sync::atomic::AtomicU64::new(1),
            cancel_txs: StdMutex::new(HashMap::new()),
            event_tx,
        }
    }

    /// Spawns a background timer and schedules callback execution via the runner queue.
    pub fn add_timer(
        &self,
        key: RegistryKey,
        duration: std::time::Duration,
        is_interval: bool,
    ) -> u64 {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        if let Ok(mut lock) = self.cancel_txs.lock() {
            lock.insert(id, cancel_tx);
        }

        let event_tx = self.event_tx.clone();
        let key_arc = Arc::new(key);
        tokio::spawn(async move {
            if is_interval {
                let mut interval = tokio::time::interval(duration);
                interval.tick().await; // Initial tick
                loop {
                    tokio::select! {
                        _ = &mut cancel_rx => break,
                        _ = interval.tick() => {
                            if event_tx.send(Arc::clone(&key_arc)).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            } else {
                tokio::select! {
                    _ = &mut cancel_rx => {},
                    _ = tokio::time::sleep(duration) => {
                        let _ = event_tx.send(key_arc).await;
                    }
                }
            }
        });

        id
    }

    /// Cancels an active timer by identifier.
    pub fn clear_timer(&self, id: u64) -> bool {
        if let Ok(mut lock) = self.cancel_txs.lock()
            && let Some(tx) = lock.remove(&id)
        {
            let _ = tx.send(());
            return true;
        }
        false
    }

    /// Cancels all active timers.
    pub fn cancel_all(&self) {
        if let Ok(mut lock) = self.cancel_txs.lock() {
            for (_, tx) in lock.drain() {
                let _ = tx.send(());
            }
        }
    }
}

/// Helper function to create an idempotent Lua stop callback function.
pub fn create_stop_function(lua: &Lua, stop_tx: watch::Sender<bool>) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| {
        stop_tx.send_replace(true);
        Ok(())
    })
}
