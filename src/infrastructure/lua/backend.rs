//! Unified Telegram backend abstraction decoupling Lua APIs from the network layer.
//!
//! Provides `TelegramBackend` implemented by:
//! 1. `GrammersLiveBackend`: Live MTProto communication using `grammers-client`
//! 2. `SimulatorBackend`: Mock offline dry-run execution logging actions to terminal

use crate::errors::{OxideError, ScriptError};
use crate::infrastructure::NETWORK_TIMEOUT;
use crate::infrastructure::lua::stickers::{StickerCache, StickerTarget, resolve_and_send_sticker};
use crate::infrastructure::lua::transport::{
    apply_optional_delay, build_input_message, invoke_send_message, invoke_with_flood_wait,
    resolve_peer_ref,
};
use async_trait::async_trait;
use grammers_client::Client;
use grammers_client::message::InputMessage;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use tokio::sync::RwLock;

/// Summary information about a Telegram user or bot account.
#[derive(Debug, Clone)]
pub struct BotUserInfo {
    pub id: i64,
    pub first_name: String,
    pub username: Option<String>,
    pub phone: Option<String>,
}

/// Summary information about a Telegram chat or channel.
#[derive(Debug, Clone)]
pub struct BotChatInfo {
    pub id: i64,
    pub name: String,
    pub chat_type: String,
}

/// Result of clicking an inline button / answering a callback query.
#[derive(Debug, Clone, Default)]
pub struct BotCallbackResult {
    pub alert: bool,
    pub message: Option<String>,
    pub url: Option<String>,
}

/// Abstract contract for sending messages, media, and interacting with Telegram.
#[async_trait]
pub trait TelegramBackend: Send + Sync + 'static {
    /// Sends a text message, optionally replying to another message.
    async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i32>,
        parse_mode: Option<&str>,
        delay: Option<f64>,
    ) -> Result<i32, OxideError>;

    /// Sends a media file (image, document, audio, voice).
    #[allow(clippy::too_many_arguments)]
    async fn send_media(
        &self,
        chat_id: i64,
        media_type: &str,
        path: &str,
        caption: Option<&str>,
        reply_to: Option<i32>,
        parse_mode: Option<&str>,
        delay: Option<f64>,
    ) -> Result<i32, OxideError>;

    /// Sends a sticker by set/index, emoji, local file, or document pointer.
    async fn send_sticker(
        &self,
        chat_id: i64,
        target: &StickerTarget,
        reply_to: Option<i32>,
        delay: Option<f64>,
    ) -> Result<(), OxideError>;

    /// Edits an existing message text.
    async fn edit_message(
        &self,
        chat_id: i64,
        msg_id: i32,
        text: &str,
        parse_mode: Option<&str>,
        delay: Option<f64>,
    ) -> Result<(), OxideError>;

    /// Deletes one or more messages.
    async fn delete_messages(
        &self,
        chat_id: i64,
        msg_ids: &[i32],
        delay: Option<f64>,
    ) -> Result<(), OxideError>;

    /// Sends a reaction emoji to a message.
    async fn send_reaction(
        &self,
        chat_id: i64,
        msg_id: i32,
        emoji: &str,
        delay: Option<f64>,
    ) -> Result<(), OxideError>;

    /// Simulates clicking an inline or reply button.
    async fn click_button(
        &self,
        chat_id: i64,
        msg_id: i32,
        data: &[u8],
        text: Option<&str>,
        delay: Option<f64>,
    ) -> Result<BotCallbackResult, OxideError>;

    /// Pins a message in chat.
    async fn pin_message(
        &self,
        chat_id: i64,
        msg_id: i32,
        silent: bool,
        delay: Option<f64>,
    ) -> Result<(), OxideError>;

    /// Unpins a message in chat.
    async fn unpin_message(&self, chat_id: i64, msg_id: i32) -> Result<(), OxideError>;

    /// Forwards messages from one chat to another.
    async fn forward_messages(
        &self,
        to_chat_id: i64,
        from_chat_id: i64,
        msg_ids: &[i32],
        delay: Option<f64>,
    ) -> Result<(), OxideError>;

    /// Sends typing / action indicator to chat.
    async fn send_typing(&self, chat_id: i64, action: Option<&str>) -> Result<(), OxideError>;

    /// Retrieves current bot/user account details.
    async fn get_me(&self) -> Result<BotUserInfo, OxideError>;

    /// Retrieves chat details.
    async fn get_chat(&self, chat_id: i64) -> Result<BotChatInfo, OxideError>;

    /// Indicates whether this backend is an offline dry-run simulator.
    fn is_simulator(&self) -> bool;
}

/// Live Telegram backend transmitting MTProto requests via `grammers-client`.
pub struct GrammersLiveBackend {
    client: Client,
    peer_refs: Arc<RwLock<HashMap<i64, PeerRef>>>,
    sticker_cache: StickerCache,
}

impl GrammersLiveBackend {
    pub fn new(
        client: Client,
        peer_refs: Arc<RwLock<HashMap<i64, PeerRef>>>,
        sticker_cache: StickerCache,
    ) -> Self {
        Self {
            client,
            peer_refs,
            sticker_cache,
        }
    }
}

#[async_trait]
impl TelegramBackend for GrammersLiveBackend {
    async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i32>,
        parse_mode: Option<&str>,
        delay: Option<f64>,
    ) -> Result<i32, OxideError> {
        apply_optional_delay(delay).await;
        let peer_ref = resolve_peer_ref(&self.client, &self.peer_refs, chat_id)
            .await
            .map_err(ScriptError::LuaError)?;
        let mut input_msg = build_input_message(text, parse_mode);
        if let Some(reply_id) = reply_to {
            input_msg = input_msg.reply_to(Some(reply_id));
        }

        let sent = invoke_send_message(&self.client, peer_ref, input_msg)
            .await
            .map_err(ScriptError::LuaError)?;
        Ok(sent.id())
    }

    async fn send_media(
        &self,
        chat_id: i64,
        media_type: &str,
        path: &str,
        caption: Option<&str>,
        reply_to: Option<i32>,
        parse_mode: Option<&str>,
        delay: Option<f64>,
    ) -> Result<i32, OxideError> {
        // Validate media_type and resolve target peer BEFORE uploading potentially large files
        if !matches!(media_type, "image" | "document" | "audio" | "voice") {
            return Err(OxideError::from(ScriptError::Runtime(format!(
                "Unknown media type: {media_type}"
            ))));
        }

        apply_optional_delay(delay).await;
        let peer_ref = resolve_peer_ref(&self.client, &self.peer_refs, chat_id)
            .await
            .map_err(ScriptError::LuaError)?;

        let uploaded = tokio::time::timeout(NETWORK_TIMEOUT, self.client.upload_file(path))
            .await
            .map_err(|_| ScriptError::Timeout(format!("Upload {media_type} timed out")))?
            .map_err(|e| ScriptError::Runtime(format!("Upload {media_type} error: {e}")))?;

        let mut input_msg = match media_type {
            "image" => {
                if let Some(c) = caption {
                    build_input_message(c, parse_mode).photo(uploaded)
                } else {
                    InputMessage::new().photo(uploaded)
                }
            }
            "document" => {
                if let Some(c) = caption {
                    build_input_message(c, parse_mode).document(uploaded)
                } else {
                    InputMessage::new().document(uploaded)
                }
            }
            "audio" => {
                if let Some(c) = caption {
                    build_input_message(c, parse_mode).file(uploaded)
                } else {
                    InputMessage::new().file(uploaded)
                }
            }
            "voice" => InputMessage::new().file(uploaded).mime_type("audio/ogg"),
            _ => unreachable!("media_type validated above"),
        };

        if let Some(reply_id) = reply_to {
            input_msg = input_msg.reply_to(Some(reply_id));
        }

        let sent = invoke_send_message(&self.client, peer_ref, input_msg)
            .await
            .map_err(ScriptError::LuaError)?;
        Ok(sent.id())
    }

    async fn send_sticker(
        &self,
        chat_id: i64,
        target: &StickerTarget,
        reply_to: Option<i32>,
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        let peer_ref = resolve_peer_ref(&self.client, &self.peer_refs, chat_id)
            .await
            .map_err(ScriptError::LuaError)?;

        resolve_and_send_sticker(
            &self.client,
            peer_ref,
            target,
            reply_to,
            delay,
            &self.sticker_cache,
        )
        .await
        .map_err(|e| ScriptError::Runtime(e.to_string()))?;
        Ok(())
    }

    async fn edit_message(
        &self,
        chat_id: i64,
        msg_id: i32,
        text: &str,
        parse_mode: Option<&str>,
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        apply_optional_delay(delay).await;
        let peer_ref = resolve_peer_ref(&self.client, &self.peer_refs, chat_id)
            .await
            .map_err(ScriptError::LuaError)?;
        let input_msg = build_input_message(text, parse_mode);

        tokio::time::timeout(
            NETWORK_TIMEOUT,
            self.client.edit_message(peer_ref, msg_id, input_msg),
        )
        .await
        .map_err(|_| ScriptError::Timeout("Edit message timed out".into()))?
        .map_err(|e| ScriptError::Runtime(format!("Edit message error: {e}")))?;

        Ok(())
    }

    async fn delete_messages(
        &self,
        chat_id: i64,
        msg_ids: &[i32],
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        apply_optional_delay(delay).await;
        let peer_ref = resolve_peer_ref(&self.client, &self.peer_refs, chat_id)
            .await
            .map_err(ScriptError::LuaError)?;

        tokio::time::timeout(
            NETWORK_TIMEOUT,
            self.client.delete_messages(peer_ref, msg_ids),
        )
        .await
        .map_err(|_| ScriptError::Timeout("Delete messages timed out".into()))?
        .map_err(|e| ScriptError::Runtime(format!("Delete messages error: {e}")))?;

        Ok(())
    }

    async fn send_reaction(
        &self,
        chat_id: i64,
        msg_id: i32,
        emoji: &str,
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        apply_optional_delay(delay).await;
        let peer_ref = resolve_peer_ref(&self.client, &self.peer_refs, chat_id)
            .await
            .map_err(ScriptError::LuaError)?;
        let input_peer = tl::enums::InputPeer::from(&peer_ref);

        let req = tl::functions::messages::SendReaction {
            big: false,
            add_to_recent: true,
            peer: input_peer,
            msg_id,
            reaction: Some(vec![tl::enums::Reaction::Emoji(tl::types::ReactionEmoji {
                emoticon: emoji.to_string(),
            })]),
        };

        invoke_with_flood_wait(&self.client, &req)
            .await
            .map_err(ScriptError::LuaError)?;
        Ok(())
    }

    async fn click_button(
        &self,
        chat_id: i64,
        msg_id: i32,
        data: &[u8],
        _text: Option<&str>,
        delay: Option<f64>,
    ) -> Result<BotCallbackResult, OxideError> {
        apply_optional_delay(delay).await;
        let peer_ref = resolve_peer_ref(&self.client, &self.peer_refs, chat_id)
            .await
            .map_err(ScriptError::LuaError)?;
        let input_peer = tl::enums::InputPeer::from(&peer_ref);

        let req = tl::functions::messages::GetBotCallbackAnswer {
            game: false,
            peer: input_peer,
            msg_id,
            data: Some(data.to_vec()),
            password: None,
        };

        let answer = invoke_with_flood_wait(&self.client, &req)
            .await
            .map_err(ScriptError::LuaError)?;
        let tl::enums::messages::BotCallbackAnswer::Answer(ans) = answer;
        Ok(BotCallbackResult {
            alert: ans.alert,
            message: ans.message,
            url: ans.url,
        })
    }

    async fn pin_message(
        &self,
        chat_id: i64,
        msg_id: i32,
        silent: bool,
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        apply_optional_delay(delay).await;
        let peer_ref = resolve_peer_ref(&self.client, &self.peer_refs, chat_id)
            .await
            .map_err(ScriptError::LuaError)?;
        let input_peer = tl::enums::InputPeer::from(&peer_ref);

        let req = tl::functions::messages::UpdatePinnedMessage {
            silent,
            unpin: false,
            pm_oneside: false,
            peer: input_peer,
            id: msg_id,
        };

        invoke_with_flood_wait(&self.client, &req)
            .await
            .map_err(ScriptError::LuaError)?;
        Ok(())
    }

    async fn unpin_message(&self, chat_id: i64, msg_id: i32) -> Result<(), OxideError> {
        let peer_ref = resolve_peer_ref(&self.client, &self.peer_refs, chat_id)
            .await
            .map_err(ScriptError::LuaError)?;
        let input_peer = tl::enums::InputPeer::from(&peer_ref);

        let req = tl::functions::messages::UpdatePinnedMessage {
            silent: true,
            unpin: true,
            pm_oneside: false,
            peer: input_peer,
            id: msg_id,
        };

        invoke_with_flood_wait(&self.client, &req)
            .await
            .map_err(ScriptError::LuaError)?;
        Ok(())
    }

    async fn forward_messages(
        &self,
        to_chat_id: i64,
        from_chat_id: i64,
        msg_ids: &[i32],
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        apply_optional_delay(delay).await;
        let to_peer = resolve_peer_ref(&self.client, &self.peer_refs, to_chat_id)
            .await
            .map_err(ScriptError::LuaError)?;
        let from_peer = resolve_peer_ref(&self.client, &self.peer_refs, from_chat_id)
            .await
            .map_err(ScriptError::LuaError)?;

        tokio::time::timeout(
            NETWORK_TIMEOUT,
            self.client.forward_messages(to_peer, msg_ids, from_peer),
        )
        .await
        .map_err(|_| ScriptError::Timeout("Forward messages timed out".into()))?
        .map_err(|e| ScriptError::Runtime(format!("Forward messages error: {e}")))?;

        Ok(())
    }

    async fn send_typing(&self, chat_id: i64, action: Option<&str>) -> Result<(), OxideError> {
        let peer_ref = resolve_peer_ref(&self.client, &self.peer_refs, chat_id)
            .await
            .map_err(ScriptError::LuaError)?;
        let input_peer = tl::enums::InputPeer::from(&peer_ref);

        let tl_action = match action.map(str::to_ascii_lowercase).as_deref() {
            None | Some("typing") => tl::enums::SendMessageAction::SendMessageTypingAction,
            Some("cancel") => tl::enums::SendMessageAction::SendMessageCancelAction,
            Some("record_video") => tl::enums::SendMessageAction::SendMessageRecordVideoAction,
            Some("upload_video") => tl::enums::SendMessageAction::SendMessageUploadVideoAction(
                tl::types::SendMessageUploadVideoAction { progress: 0 },
            ),
            Some("record_voice") | Some("record_audio") => {
                tl::enums::SendMessageAction::SendMessageRecordAudioAction
            }
            Some("upload_voice") | Some("upload_audio") => {
                tl::enums::SendMessageAction::SendMessageUploadAudioAction(
                    tl::types::SendMessageUploadAudioAction { progress: 0 },
                )
            }
            Some("upload_photo") => tl::enums::SendMessageAction::SendMessageUploadPhotoAction(
                tl::types::SendMessageUploadPhotoAction { progress: 0 },
            ),
            Some("upload_document") => {
                tl::enums::SendMessageAction::SendMessageUploadDocumentAction(
                    tl::types::SendMessageUploadDocumentAction { progress: 0 },
                )
            }
            Some("choose_sticker") => tl::enums::SendMessageAction::SendMessageChooseStickerAction,
            Some(other) => {
                return Err(
                    ScriptError::Runtime(format!("Unknown send_typing action '{other}'")).into(),
                );
            }
        };

        let req = tl::functions::messages::SetTyping {
            peer: input_peer,
            top_msg_id: None,
            action: tl_action,
        };

        let _ = invoke_with_flood_wait(&self.client, &req).await;
        Ok(())
    }

    async fn get_me(&self) -> Result<BotUserInfo, OxideError> {
        let me = tokio::time::timeout(NETWORK_TIMEOUT, self.client.get_me())
            .await
            .map_err(|_| ScriptError::Timeout("get_me timed out".into()))?
            .map_err(|e| ScriptError::Runtime(format!("get_me error: {e}")))?;

        Ok(BotUserInfo {
            id: me.id().bare_id().unwrap_or(0),
            first_name: me.first_name().unwrap_or_default().to_string(),
            username: me.username().map(str::to_string),
            phone: me.phone().map(str::to_string),
        })
    }

    async fn get_chat(&self, chat_id: i64) -> Result<BotChatInfo, OxideError> {
        let mut dialogs = self.client.iter_dialogs();
        while let Ok(Some(dialog)) = tokio::time::timeout(NETWORK_TIMEOUT, dialogs.next())
            .await
            .map_err(|_| ScriptError::Timeout("get_chat timed out".into()))?
        {
            if let Some(id) = dialog.peer_id().bare_id() {
                self.peer_refs.write().await.insert(id, dialog.peer_ref());
                if id == chat_id {
                    let peer = dialog.peer();
                    let chat_type = match peer {
                        grammers_client::peer::Peer::User(_) => "private",
                        grammers_client::peer::Peer::Group(_) => "group",
                        grammers_client::peer::Peer::Channel(_) => "channel",
                        grammers_client::peer::Peer::Community(_) => "community",
                    };
                    return Ok(BotChatInfo {
                        id,
                        name: peer.name().unwrap_or_default().to_string(),
                        chat_type: chat_type.to_string(),
                    });
                }
            }
        }

        Ok(BotChatInfo {
            id: chat_id,
            name: format!("Chat_{chat_id}"),
            chat_type: "unknown".to_string(),
        })
    }

    fn is_simulator(&self) -> bool {
        false
    }
}

/// Offline dry-run backend intercepting calls and rendering styled logs to console.
pub struct SimulatorBackend {
    next_msg_id: AtomicI32,
}

impl Default for SimulatorBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl SimulatorBackend {
    pub fn new() -> Self {
        Self {
            next_msg_id: AtomicI32::new(100),
        }
    }
}

#[async_trait]
impl TelegramBackend for SimulatorBackend {
    async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i32>,
        _parse_mode: Option<&str>,
        delay: Option<f64>,
    ) -> Result<i32, OxideError> {
        apply_optional_delay(delay).await;
        let id = self.next_msg_id.fetch_add(1, Ordering::SeqCst);
        let reply_str = reply_to
            .map(|r| format!(" [reply to #{r}]"))
            .unwrap_or_default();
        let delay_str = delay
            .map(|d| format!(" (delay: {d:.1}s)"))
            .unwrap_or_default();
        println!(
            "  \x1b[32m[BOT SEND]\x1b[0m Chat: {chat_id}{reply_str} | Text: \"{text}\"{delay_str}"
        );
        Ok(id)
    }

    async fn send_media(
        &self,
        chat_id: i64,
        media_type: &str,
        path: &str,
        caption: Option<&str>,
        reply_to: Option<i32>,
        _parse_mode: Option<&str>,
        delay: Option<f64>,
    ) -> Result<i32, OxideError> {
        apply_optional_delay(delay).await;
        let id = self.next_msg_id.fetch_add(1, Ordering::SeqCst);
        let reply_str = reply_to
            .map(|r| format!(" [reply to #{r}]"))
            .unwrap_or_default();
        let cap_str = caption
            .map(|c| format!(" | Caption: \"{c}\""))
            .unwrap_or_default();
        println!(
            "  \x1b[32m[BOT {}]\x1b[0m Chat: {chat_id}{reply_str} | Path: \"{path}\"{cap_str}",
            media_type.to_uppercase()
        );
        Ok(id)
    }

    async fn send_sticker(
        &self,
        chat_id: i64,
        target: &StickerTarget,
        reply_to: Option<i32>,
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        apply_optional_delay(delay).await;
        let reply_str = reply_to
            .map(|r| format!(" [reply to #{r}]"))
            .unwrap_or_default();
        let delay_str = delay
            .map(|d| format!(" (delay: {d:.1}s)"))
            .unwrap_or_default();

        match target {
            StickerTarget::Pack {
                set_name,
                index,
                emoji,
            } => {
                let spec = if let Some(i) = index {
                    format!("index {i}")
                } else if let Some(e) = emoji {
                    format!("emoji {e}")
                } else {
                    "first sticker".to_string()
                };
                println!(
                    "  \x1b[32m[BOT STICKER]\x1b[0m Chat: {chat_id}{reply_str} | Pack: \"{set_name}\" ({spec}){delay_str}"
                );
            }
            StickerTarget::LocalFile { path, emoji } => {
                let e_str = emoji
                    .as_deref()
                    .map(|e| format!(" (emoji: {e})"))
                    .unwrap_or_default();
                println!(
                    "  \x1b[32m[BOT STICKER]\x1b[0m Chat: {chat_id}{reply_str} | File: \"{path}\"{e_str}{delay_str}"
                );
            }
            StickerTarget::Document { id: doc_id, .. } => {
                println!(
                    "  \x1b[32m[BOT STICKER]\x1b[0m Chat: {chat_id}{reply_str} | Doc ID: {doc_id}{delay_str}"
                );
            }
        }

        Ok(())
    }

    async fn edit_message(
        &self,
        chat_id: i64,
        msg_id: i32,
        text: &str,
        _parse_mode: Option<&str>,
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        apply_optional_delay(delay).await;
        println!("  \x1b[33m[BOT EDIT]\x1b[0m Chat: {chat_id} | Msg #{msg_id} -> \"{text}\"");
        Ok(())
    }

    async fn delete_messages(
        &self,
        chat_id: i64,
        msg_ids: &[i32],
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        apply_optional_delay(delay).await;
        println!("  \x1b[31m[BOT DELETE]\x1b[0m Chat: {chat_id} | Messages: {msg_ids:?}");
        Ok(())
    }

    async fn send_reaction(
        &self,
        chat_id: i64,
        msg_id: i32,
        emoji: &str,
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        apply_optional_delay(delay).await;
        println!(
            "  \x1b[35m[BOT REACT]\x1b[0m Chat: {chat_id} | Msg #{msg_id} -> Reaction: {emoji}"
        );
        Ok(())
    }

    async fn click_button(
        &self,
        chat_id: i64,
        msg_id: i32,
        data: &[u8],
        text: Option<&str>,
        delay: Option<f64>,
    ) -> Result<BotCallbackResult, OxideError> {
        apply_optional_delay(delay).await;
        let data_str = String::from_utf8_lossy(data);
        let btn_desc = text
            .map(|t| format!("\"{t}\" [data: {data_str}]"))
            .unwrap_or_else(|| format!("[data: {data_str}]"));

        println!(
            "  \x1b[36m[BOT CLICK]\x1b[0m Chat: {chat_id} | Msg #{msg_id} | Button: {btn_desc}"
        );
        let msg = if !data_str.is_empty() {
            data_str.into_owned()
        } else {
            format!("Simulated callback answered for {btn_desc}")
        };
        Ok(BotCallbackResult {
            alert: false,
            message: Some(msg),
            url: None,
        })
    }

    async fn pin_message(
        &self,
        chat_id: i64,
        msg_id: i32,
        silent: bool,
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        apply_optional_delay(delay).await;
        let silent_str = if silent { " (silent)" } else { "" };
        println!("  \x1b[33m[BOT PIN]\x1b[0m Chat: {chat_id} | Msg #{msg_id}{silent_str}");
        Ok(())
    }

    async fn unpin_message(&self, chat_id: i64, msg_id: i32) -> Result<(), OxideError> {
        println!("  \x1b[33m[BOT UNPIN]\x1b[0m Chat: {chat_id} | Msg #{msg_id}");
        Ok(())
    }

    async fn forward_messages(
        &self,
        to_chat_id: i64,
        from_chat_id: i64,
        msg_ids: &[i32],
        delay: Option<f64>,
    ) -> Result<(), OxideError> {
        apply_optional_delay(delay).await;
        println!(
            "  \x1b[36m[BOT FORWARD]\x1b[0m From: {from_chat_id} | To: {to_chat_id} | Messages: {msg_ids:?}"
        );
        Ok(())
    }

    async fn send_typing(&self, chat_id: i64, action: Option<&str>) -> Result<(), OxideError> {
        let act = action.unwrap_or("typing");
        println!("  \x1b[34m[BOT ACTION]\x1b[0m Chat: {chat_id} | Action: {act}...");
        Ok(())
    }

    async fn get_me(&self) -> Result<BotUserInfo, OxideError> {
        Ok(BotUserInfo {
            id: 123456789,
            first_name: "OxideSimulatorUserbot".to_string(),
            username: Some("oxide_sim_bot".to_string()),
            phone: Some("+10000000000".to_string()),
        })
    }

    async fn get_chat(&self, chat_id: i64) -> Result<BotChatInfo, OxideError> {
        Ok(BotChatInfo {
            id: chat_id,
            name: format!("SimulatedChat_{chat_id}"),
            chat_type: "private".to_string(),
        })
    }

    fn is_simulator(&self) -> bool {
        true
    }
}
