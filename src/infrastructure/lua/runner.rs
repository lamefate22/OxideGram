//! Lua bot runner managing script evaluation, update streaming, and event dispatching.

use crate::application::automation::BotConsole;
use crate::domain::automation::{ChatType, FilterMatchResult, MessageContext, MessageMarkup};
use crate::domain::types::{ChatId, SenderId};
use crate::errors::{OxideError, ScriptError};
use crate::infrastructure::lua::api::{
    RegisteredHandler, TimerHub, create_event_table, register_ox_table, resolve_peer_ref,
};
use crate::infrastructure::lua::backend::{GrammersLiveBackend, TelegramBackend};
use crate::infrastructure::lua::buttons::{ReplyMarkupAction, parse_reply_markup_action};
use crate::infrastructure::lua::hot_reload::ScriptHotReloader;
use crate::infrastructure::{IO_TIMEOUT, NETWORK_TIMEOUT};
use grammers_client::Client;
use grammers_client::update::Update;
use grammers_mtsender::UpdatesConfiguration;
use grammers_session::types::{PeerKind, PeerRef};
use grammers_session::updates::UpdatesLike;
use mlua::{Function, Lua, RegistryKey};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::{Mutex, RwLock, watch};
use tracing::{debug, error, info, warn};

/// Runner responsible for binding Telegram methods to Lua, loading bot scripts, and handling updates.
pub struct LuaBotRunner {
    pub client: Client,
    pub updates: Option<mpsc::Receiver<UpdatesLike>>,
    pub lua: Lua,
    pub backend: Arc<dyn TelegramBackend>,
    pub message_handlers: Arc<Mutex<Vec<RegisteredHandler>>>,
    pub chat_markups: Arc<RwLock<HashMap<i64, MessageMarkup>>>,
    peer_refs: Arc<RwLock<HashMap<i64, PeerRef>>>,
    console: Arc<dyn BotConsole>,
    stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    timer_hub: Arc<TimerHub>,
    timer_rx: mpsc::Receiver<Arc<RegistryKey>>,
    script_path: Option<PathBuf>,
}

impl LuaBotRunner {
    /// Creates a new `LuaBotRunner` with an authorized Telegram client and updates channel.
    pub fn new(
        client: Client,
        updates: mpsc::Receiver<UpdatesLike>,
        console: Arc<dyn BotConsole>,
    ) -> Result<Self, OxideError> {
        let lua = Lua::new();
        let message_handlers = Arc::new(Mutex::new(Vec::new()));
        let peer_refs = Arc::new(RwLock::new(HashMap::new()));
        let chat_markups = Arc::new(RwLock::new(HashMap::new()));
        let sticker_cache = crate::infrastructure::lua::stickers::new_sticker_cache();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (timer_tx, timer_rx) = mpsc::channel(100);
        let timer_hub = Arc::new(TimerHub::new(timer_tx));
        let backend = Arc::new(GrammersLiveBackend::new(
            client.clone(),
            Arc::clone(&peer_refs),
            sticker_cache,
        ));

        Ok(Self {
            client,
            updates: Some(updates),
            lua,
            backend,
            message_handlers,
            chat_markups,
            peer_refs,
            console,
            stop_tx,
            stop_rx,
            timer_hub,
            timer_rx,
            script_path: None,
        })
    }

    /// Shared internal loader evaluating a script file into the runner's Lua state.
    async fn evaluate_script_file(&mut self, path: &Path) -> Result<usize, OxideError> {
        let content = tokio::time::timeout(IO_TIMEOUT, tokio::fs::read_to_string(path))
            .await
            .map_err(|_| ScriptError::Timeout("Read script file timed out".to_string()))?
            .map_err(|source| ScriptError::ScriptIo {
                path: path.to_path_buf(),
                source,
            })?;

        let script_stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("default");
        let storage =
            crate::infrastructure::lua::storage::BotStorage::open("data/storage", script_stem)
                .await;

        register_ox_table(
            &self.lua,
            Arc::clone(&self.backend),
            Arc::clone(&self.message_handlers),
            Arc::clone(&self.console),
            self.stop_tx.clone(),
            Arc::clone(&self.timer_hub),
            storage.clone(),
        )?;

        self.lua
            .load(&content)
            .exec()
            .map_err(ScriptError::LuaError)?;

        if let Err(e) = storage.flush_if_dirty().await {
            tracing::warn!(error = %e, "Failed to persist startup configuration presets");
        }

        Ok(self.message_handlers.lock().await.len())
    }

    /// Loads and evaluates a `.lua` bot script file, exposing global `ox` table helper functions.
    pub async fn load_script<P: AsRef<Path>>(&mut self, script_path: P) -> Result<(), OxideError> {
        let path = script_path.as_ref().to_path_buf();
        self.script_path = Some(path.clone());
        let handler_count = self.evaluate_script_file(&path).await?;
        info!(path = %path.display(), handler_count, "Lua script loaded");
        Ok(())
    }

    /// Reloads the bot script without terminating the Telegram session or update connection.
    pub async fn reload_script(&mut self) -> Result<(), OxideError> {
        let Some(path) = self.script_path.clone() else {
            return Err(
                ScriptError::Runtime("No script path configured for hot reload".into()).into(),
            );
        };

        self.timer_hub.cancel_all();
        while self.timer_rx.try_recv().is_ok() {}
        self.message_handlers.lock().await.clear();
        self.lua = Lua::new();

        let handler_count = self.evaluate_script_file(&path).await?;
        info!(path = %path.display(), handler_count, "Lua script hot-reloaded successfully");
        Ok(())
    }

    /// Starts listening for incoming MTProto updates and invokes registered Lua handlers matching filters.
    ///
    pub async fn run_event_loop(&mut self) -> Result<(), OxideError> {
        let handler_count = self.message_handlers.lock().await.len();
        info!(handler_count, "Bot event loop started");
        let updates = self
            .updates
            .take()
            .ok_or_else(|| ScriptError::UpdateStream("Updates receiver already consumed".into()))?;
        let mut stop_rx = self.stop_rx.clone();
        let mut stream = tokio::time::timeout(
            NETWORK_TIMEOUT,
            self.client
                .stream_updates(updates, UpdatesConfiguration::default()),
        )
        .await
        .map_err(|_| ScriptError::Timeout("Stream updates timed out".into()))?
        .map_err(|e| ScriptError::UpdateStream(e.to_string()))?;

        let (update_tx, mut update_rx) = mpsc::channel::<Update>(100);
        let mut reader_stop_rx = stop_rx.clone();

        // Background reader task: continuously polls Telegram updates without being blocked by Lua handlers
        let reader_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    changed = reader_stop_rx.changed() => {
                        if changed.is_ok() && *reader_stop_rx.borrow() {
                            break;
                        }
                    }
                    next = stream.next() => {
                        match next {
                            Ok(update) => {
                                if update_tx.send(update).await.is_err() {
                                    break;
                                }
                            }
                            Err(error) => {
                                warn!(error = %error, "Telegram update stream error, retrying in 2 seconds...");
                                tokio::select! {
                                    _ = reader_stop_rx.changed() => break,
                                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => continue,
                                }
                            }
                        }
                    }
                }
            }

            // Synchronize updates state with session before shutdown
            if let Err(error) =
                tokio::time::timeout(NETWORK_TIMEOUT, stream.sync_update_state()).await
            {
                warn!(error = %error, "Failed to synchronize update state with session");
            }
        });

        // Setup filesystem watcher for hot reload if a script file was specified
        let mut hot_reloader = ScriptHotReloader::watch(self.script_path.as_deref());

        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);

        let loop_res: Result<(), OxideError> = async {
            loop {
                if *stop_rx.borrow() {
                    info!("Bot event loop stopped by shutdown signal");
                    break;
                }

                tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_ok() && *stop_rx.borrow() {
                            info!("Bot event loop stopped by Lua script or cluster");
                            break;
                        }
                        continue;
                    }
                    signal = &mut ctrl_c => {
                        match signal {
                            Ok(()) => info!("Bot event loop stopped by Ctrl+C"),
                            Err(error) => warn!(error = %error, "Failed to listen for Ctrl+C"),
                        }
                        self.stop_tx.send_replace(true);
                        break;
                    }
                    Some(timer_key) = self.timer_rx.recv() => {
                        if let Ok(func) = self.lua.registry_value::<Function>(&timer_key)
                            && let Err(err) = func.call_async::<()>(()).await
                        {
                            error!(error = %err, "Lua timer callback execution failed");
                        }
                    }
                    true = hot_reloader.wait_change() => {
                        info!("Script change detected. Initiating hot-reload...");
                        if let Err(err) = self.reload_script().await {
                            error!(error = %err, "Failed to hot-reload bot script");
                        }
                    }
                    update = update_rx.recv() => {
                        let Some(update) = update else {
                            warn!("Update receiver channel closed");
                            break;
                        };

                        if let Update::NewMessage(message) = update {
                            let mut dispatch_stop_rx = stop_rx.clone();
                            let dispatch_fut = self.dispatch_message(message, &stop_rx);
                            tokio::select! {
                                biased;
                                _ = dispatch_stop_rx.changed() => {
                                    if *dispatch_stop_rx.borrow() {
                                        info!("Bot event loop aborted mid-handler by stop signal");
                                        break;
                                    }
                                }
                                signal = &mut ctrl_c => {
                                    match signal {
                                        Ok(()) => info!("Bot event loop stopped by Ctrl+C during handler execution"),
                                        Err(error) => warn!(error = %error, "Failed to listen for Ctrl+C"),
                                    }
                                    self.stop_tx.send_replace(true);
                                    break;
                                }
                                res = dispatch_fut => {
                                    res?;
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        }.await;

        self.timer_hub.cancel_all();
        self.stop_tx.send_replace(true);
        let _ = reader_handle.await;
        loop_res
    }

    /// Dispatches a single incoming Telegram message to registered Lua handlers matching filters.
    async fn dispatch_message(
        &self,
        message: grammers_client::update::Message,
        stop_rx: &watch::Receiver<bool>,
    ) -> Result<(), OxideError> {
        let handlers_snapshot: Vec<RegisteredHandler> = {
            let handlers = self.message_handlers.lock().await;
            if handlers.is_empty() {
                return Ok(());
            }
            handlers.clone()
        };

        let Some(chat_id) = message.peer_id().bare_id() else {
            warn!("Skipping message with unresolved chat ID");
            return Ok(());
        };

        let text = message.text();
        let sender_id = message.sender_id().and_then(|id| id.bare_id()).unwrap_or(0);
        let outgoing = message.outgoing();
        let incoming = !outgoing;
        let chat_type = match message.peer_id().kind() {
            PeerKind::User => ChatType::Private,
            PeerKind::Chat => ChatType::Group,
            PeerKind::Channel => ChatType::Channel,
        };

        let chat_id_typed = ChatId::new(chat_id);
        let context = MessageContext {
            text,
            chat_id: chat_id_typed,
            sender_id: SenderId::new(sender_id),
            incoming,
            chat_type,
        };

        // Fast-Reject Phase 1 (pure CPU, zero network calls): check registered filters first
        let matching_handlers: Vec<(&RegisteredHandler, FilterMatchResult)> = handlers_snapshot
            .iter()
            .filter_map(|item| {
                if let Some(ref filter) = item.filter {
                    filter.match_context(&context).map(|res| (item, res))
                } else {
                    Some((item, FilterMatchResult::default()))
                }
            })
            .collect();

        // Keep persistent reply keyboards up to date only for chats any handler might actually listen to
        let chat_potentially_watched = !matching_handlers.is_empty()
            || handlers_snapshot.iter().any(|h| {
                h.filter
                    .as_ref()
                    .and_then(|f| f.chats.as_ref())
                    .is_none_or(|ids| ids.contains(&chat_id_typed))
            });

        if matching_handlers.is_empty() {
            if chat_potentially_watched {
                match parse_reply_markup_action(message.reply_markup().as_ref()) {
                    ReplyMarkupAction::ReplyKeyboard(reply_markup) => {
                        self.chat_markups
                            .write()
                            .await
                            .insert(chat_id, reply_markup);
                    }
                    ReplyMarkupAction::HideKeyboard => {
                        self.chat_markups.write().await.remove(&chat_id);
                    }
                    _ => {}
                }
            }
            debug!(
                chat_id,
                sender_id, "No Lua message filters matched (fast-rejected)"
            );
            return Ok(());
        }

        // Fast-Reject passed: resolve and cache PeerRef only when a Lua handler will actually run
        let peer_ref_res = tokio::time::timeout(NETWORK_TIMEOUT, message.peer_ref()).await;
        let peer_ref = match peer_ref_res {
            Ok(Ok(Some(peer_ref))) => peer_ref,
            Ok(Ok(None)) => match resolve_peer_ref(&self.client, &self.peer_refs, chat_id).await {
                Ok(peer_ref) => peer_ref,
                Err(_) => {
                    warn!(chat_id, "Skipping message with unresolved Telegram peer");
                    return Ok(());
                }
            },
            Ok(Err(error)) => {
                warn!(chat_id, error = %error, "Failed to resolve Telegram peer");
                return Ok(());
            }
            Err(_) => {
                warn!(chat_id, "Resolving Telegram peer timed out");
                return Ok(());
            }
        };

        self.peer_refs.write().await.insert(chat_id, peer_ref);

        debug!(
            chat_id,
            sender_id,
            incoming,
            text_len = text.len(),
            "Telegram message matched"
        );

        let markup_action = parse_reply_markup_action(message.reply_markup().as_ref());
        let effective_markup = match markup_action {
            ReplyMarkupAction::Inline(inline_markup) => {
                let cached_opt = self.chat_markups.read().await.get(&chat_id).cloned();
                if let Some(cached) = cached_opt {
                    inline_markup.merge(&cached)
                } else {
                    inline_markup
                }
            }
            ReplyMarkupAction::ReplyKeyboard(reply_markup) => {
                self.chat_markups
                    .write()
                    .await
                    .insert(chat_id, reply_markup.clone());
                reply_markup
            }
            ReplyMarkupAction::HideKeyboard => {
                self.chat_markups.write().await.remove(&chat_id);
                MessageMarkup::default()
            }
            ReplyMarkupAction::None => self
                .chat_markups
                .read()
                .await
                .get(&chat_id)
                .cloned()
                .unwrap_or_default(),
        };

        let clean = text.replace(['\r', '\n'], " ");
        let snippet = if clean.chars().count() > 40 {
            let s: String = clean.chars().take(40).collect();
            format!("{s}...")
        } else {
            clean
        };

        for (item, match_result) in matching_handlers {
            let event_table = create_event_table(
                &self.lua,
                Arc::clone(&self.backend),
                message.id(),
                text,
                chat_id,
                sender_id,
                incoming,
                outgoing,
                chat_type,
                &effective_markup,
                &match_result,
            )?;

            debug!(target: "oxidegram", "[MSG] [{chat_id}] \"{snippet}\"");
            debug!(chat_id, sender_id, "Running Lua message handler");
            if let Ok(func) = self.lua.registry_value::<Function>(&item.callback_key)
                && let Err(err) = func.call_async::<()>(event_table).await
            {
                error!(chat_id, sender_id, error = %err, "Lua message handler failed");
            }
            if *stop_rx.borrow() {
                break;
            }
        }

        Ok(())
    }
}

#[async_trait::async_trait]
impl crate::application::automation::BotRunnerInstance for LuaBotRunner {
    fn stop_sender(&self) -> watch::Sender<bool> {
        self.stop_tx.clone()
    }

    async fn run_event_loop(&mut self) -> Result<(), OxideError> {
        self.run_event_loop().await
    }
}
