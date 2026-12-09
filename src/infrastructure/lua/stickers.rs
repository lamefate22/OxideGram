//! Telegram sticker resolution, caching, and sending module for Lua automation.

use crate::infrastructure::NETWORK_TIMEOUT;
use crate::infrastructure::lua::args::{parse_delay_val, table_delay};
use crate::infrastructure::lua::transport::{
    apply_optional_delay, invoke_send_message, invoke_with_flood_wait,
};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use grammers_client::Client;
use grammers_client::message::InputMessage;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use mlua::{Table, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;

/// In-memory cache of fetched Telegram sticker sets.
pub type StickerCache = Arc<RwLock<HashMap<String, tl::types::messages::StickerSet>>>;

/// Creates a new empty thread-safe sticker cache.
pub fn new_sticker_cache() -> StickerCache {
    Arc::new(RwLock::new(HashMap::new()))
}

/// Identifies the destination sticker to transmit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StickerTarget {
    /// Sticker from a Telegram Sticker Set (Pack) by name and index or emoji.
    Pack {
        set_name: String,
        index: Option<usize>,
        emoji: Option<String>,
    },
    /// Local sticker file on the filesystem (.webp, .tgs, .webm).
    LocalFile { path: String, emoji: Option<String> },
    /// Direct Telegram document pointer (id, access_hash, file_reference).
    Document {
        id: i64,
        access_hash: i64,
        file_reference: Vec<u8>,
    },
}

/// Extracts and normalizes the short name of a sticker set from raw strings or URLs.
///
/// Supports:
/// - `"HotCherry"` -> `"HotCherry"`
/// - `"https://t.me/addstickers/HotCherry"` -> `"HotCherry"`
/// - `"t.me/addstickers/HotCherry#3"` -> `"HotCherry"`
/// - `"tg://addstickers?set=HotCherry"` -> `"HotCherry"`
/// - `"HotCherry:2"` -> `"HotCherry"`
pub fn clean_sticker_set_name(raw: &str) -> String {
    let s = raw.trim();
    let name = if let Some(pos) = s.find("/addstickers/") {
        let rest = &s[pos + "/addstickers/".len()..];
        rest.split(['/', '?', '#', ':']).next().unwrap_or(rest)
    } else if let Some(pos) = s.find("set=") {
        let rest = &s[pos + "set=".len()..];
        rest.split(['&', '#', ':']).next().unwrap_or(rest)
    } else {
        s.split(['#', ':']).next().unwrap_or(s)
    };
    name.trim().to_string()
}

impl StickerTarget {
    /// Parses a `StickerTarget` from a standalone Lua string.
    pub fn from_string(raw: &str) -> Result<Self, mlua::Error> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(mlua::Error::RuntimeError(
                "Sticker target string cannot be empty".into(),
            ));
        }

        // Check if pointing to a local file (extension match or an actual file on disk, never a directory)
        let path = Path::new(s);
        let is_ext_match = s.ends_with(".webp") || s.ends_with(".tgs") || s.ends_with(".webm");
        if is_ext_match || path.is_file() {
            return Ok(Self::LocalFile {
                path: s.to_string(),
                emoji: None,
            });
        }

        let set_name = clean_sticker_set_name(s);
        if set_name.is_empty() {
            return Err(mlua::Error::RuntimeError(
                "Sticker pack name cannot be empty".into(),
            ));
        }

        // Check for "URL#Index" or "Pack#Index"
        if let Some((_, right)) = s.rsplit_once('#')
            && let Ok(idx) = right.trim().parse::<usize>()
        {
            return Ok(Self::Pack {
                set_name,
                index: Some(idx),
                emoji: None,
            });
        }

        // Check for "Pack:Index", "Pack:Emoji", or "URL:Index" (ignoring URL protocol colons like "https://")
        if let Some((_, right)) = s.rsplit_once(':') {
            let right_trimmed = right.trim();
            if !right_trimmed.starts_with("//") {
                if let Ok(idx) = right_trimmed.parse::<usize>() {
                    return Ok(Self::Pack {
                        set_name,
                        index: Some(idx),
                        emoji: None,
                    });
                } else if !right_trimmed.is_empty() {
                    return Ok(Self::Pack {
                        set_name,
                        index: None,
                        emoji: Some(right_trimmed.to_string()),
                    });
                }
            }
        }

        // Default: Sticker set name, defaults to first sticker
        Ok(Self::Pack {
            set_name,
            index: Some(1),
            emoji: None,
        })
    }

    /// Parses a `StickerTarget` from a Lua table.
    pub fn from_table(t: &Table) -> Result<Self, mlua::Error> {
        // 1. Direct document pointer (supports both `id` and `doc_id` aliases)
        if let (Ok(id), Ok(access_hash)) = (
            t.get::<i64>("id").or_else(|_| t.get::<i64>("doc_id")),
            t.get::<i64>("access_hash"),
        ) {
            let file_ref: Vec<u8> = match t.get::<Value>("file_reference") {
                Ok(Value::String(s)) => {
                    let s_bytes = s.as_bytes();
                    if let Ok(text) = std::str::from_utf8(&s_bytes) {
                        URL_SAFE_NO_PAD
                            .decode(text)
                            .or_else(|_| STANDARD.decode(text))
                            .unwrap_or_else(|_| s_bytes.to_vec())
                    } else {
                        s_bytes.to_vec()
                    }
                }
                Ok(Value::Table(arr)) => arr
                    .sequence_values::<u8>()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            return Ok(Self::Document {
                id,
                access_hash,
                file_reference: file_ref,
            });
        }

        // 2. Local file
        if let Ok(path) = t.get::<String>("path").or_else(|_| t.get::<String>("file")) {
            let emoji: Option<String> = t.get("emoji").or_else(|_| t.get("emoticon")).ok();
            return Ok(Self::LocalFile { path, emoji });
        }

        // 3. Sticker set / pack / source string (named keys or positional element [1])
        let named_set: Option<String> = t
            .get("set")
            .or_else(|_| t.get("pack"))
            .or_else(|_| t.get("sticker_set"))
            .or_else(|_| t.get("sticker"))
            .or_else(|_| t.get("name"))
            .or_else(|_| t.get("source"))
            .or_else(|_| t.get("url"))
            .or_else(|_| t.get("target"))
            .ok();

        let (raw_source, sub_pos_idx) = if let Some(named) = named_set {
            (Some(named), 1usize)
        } else if let Ok(Value::String(s)) = t.raw_get::<Value>(1) {
            (Some(s.to_str()?.to_string()), 2usize)
        } else {
            (None, 1usize)
        };

        if let Some(raw) = raw_source {
            let mut index: Option<usize> = t.get("index").or_else(|_| t.get("id")).ok();
            let mut emoji: Option<String> = t.get("emoji").or_else(|_| t.get("emoticon")).ok();

            if index.is_none() && emoji.is_none() {
                match t.raw_get::<Value>(sub_pos_idx) {
                    Ok(Value::Integer(i)) if i >= 1 => index = Some(i as usize),
                    Ok(Value::Integer(i)) => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "Sticker index must be >= 1, got {i}"
                        )));
                    }
                    Ok(Value::Number(n)) if n >= 1.0 => index = Some(n as usize),
                    Ok(Value::Number(n)) => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "Sticker index must be >= 1, got {n}"
                        )));
                    }
                    Ok(Value::String(s)) => {
                        let txt = s.to_str()?.trim().to_string();
                        if !txt.is_empty() {
                            emoji = Some(txt);
                        }
                    }
                    _ => {}
                }
            }

            if index == Some(0) {
                return Err(mlua::Error::RuntimeError(
                    "Sticker index must be >= 1, got 0".into(),
                ));
            }

            if index.is_none() && emoji.is_none() {
                return Self::from_string(&raw);
            }

            let set_name = clean_sticker_set_name(&raw);
            if set_name.is_empty() {
                return Err(mlua::Error::RuntimeError(
                    "Sticker pack name cannot be empty".into(),
                ));
            }
            return Ok(Self::Pack {
                set_name,
                index,
                emoji,
            });
        }

        Err(mlua::Error::RuntimeError(
            "Sticker table requires 'set' (pack name), 'path' (file path), or 'id' + 'access_hash'"
                .into(),
        ))
    }

    /// Combines a pack name string with an extra configuration table.
    pub fn from_string_and_table(set_str: &str, t: &Table) -> Result<Self, mlua::Error> {
        let set_name = clean_sticker_set_name(set_str);
        let index: Option<usize> = t.get("index").or_else(|_| t.get("id")).ok();
        let emoji: Option<String> = t.get("emoji").or_else(|_| t.get("emoticon")).ok();
        Ok(Self::Pack {
            set_name,
            index,
            emoji,
        })
    }
}

/// Helper to parse optional numeric or range delay from Lua value.
fn parse_delay(val: Option<Value>) -> Result<Option<f64>, mlua::Error> {
    match val {
        Some(Value::Table(ref t)) => {
            if t.contains_key("delay")? {
                table_delay(t)
            } else {
                parse_delay_val(&Value::Table(t.clone()))
            }
        }
        Some(v) => parse_delay_val(&v),
        None => Ok(None),
    }
}

/// Parses arguments for `ox.send_sticker(...)`.
///
/// Supports:
/// - `ox.send_sticker { chat_id = ..., set = "...", index = 1, delay = 0.5 }`
/// - `ox.send_sticker(chat_id, "Animals:1", 0.5)`
/// - `ox.send_sticker(chat_id, "Animals", 2, 0.5)`
/// - `ox.send_sticker(chat_id, "Animals", "🐱", 0.5)`
/// - `ox.send_sticker(chat_id, { set = "Animals", index = 1 }, 0.5)`
/// - `ox.send_sticker(chat_id, "data/stickers/cat.webp")`
pub fn parse_send_sticker_args(
    a1: Value,
    a2: Option<Value>,
    a3: Option<Value>,
    a4: Option<Value>,
) -> Result<(i64, StickerTarget, Option<f64>), mlua::Error> {
    // 1. Single named options table
    if let Value::Table(ref t) = a1
        && (t.contains_key("chat_id")? || t.contains_key("chat")? || t.contains_key("to")?)
    {
        let chat_id = t
            .get::<i64>("chat_id")
            .or_else(|_| t.get::<i64>("chat"))
            .or_else(|_| t.get::<i64>("to"))
            .map_err(|_| {
                mlua::Error::RuntimeError("send_sticker options table requires 'chat_id'".into())
            })?;
        let delay = table_delay(t)?;
        let target = StickerTarget::from_table(t)?;
        return Ok((chat_id, target, delay));
    }

    // 2. Positional chat_id
    let chat_id = match a1 {
        Value::Integer(i) => i,
        Value::Number(n) => n as i64,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "send_sticker expects chat_id as first argument or named table".into(),
            ));
        }
    };

    let Some(arg2) = a2 else {
        return Err(mlua::Error::RuntimeError(
            "send_sticker requires a sticker destination as second argument".into(),
        ));
    };

    match arg2 {
        Value::Table(ref t) => {
            let target = StickerTarget::from_table(t)?;
            let delay = parse_delay(a3)?;
            Ok((chat_id, target, delay))
        }
        Value::String(ref s) => {
            let raw_str = s.to_str()?;
            match a3 {
                Some(Value::Integer(idx)) => {
                    if idx < 1 {
                        return Err(mlua::Error::RuntimeError(format!(
                            "Sticker index must be >= 1, got {idx}"
                        )));
                    }
                    let set_name = clean_sticker_set_name(&raw_str);
                    let target = StickerTarget::Pack {
                        set_name,
                        index: Some(idx as usize),
                        emoji: None,
                    };
                    let delay = parse_delay(a4)?;
                    Ok((chat_id, target, delay))
                }
                Some(Value::String(ref emoji_s)) => {
                    let set_name = clean_sticker_set_name(&raw_str);
                    let target = StickerTarget::Pack {
                        set_name,
                        index: None,
                        emoji: Some(emoji_s.to_str()?.to_string()),
                    };
                    let delay = parse_delay(a4)?;
                    Ok((chat_id, target, delay))
                }
                Some(Value::Table(ref opt_t)) => {
                    let target = StickerTarget::from_string_and_table(&raw_str, opt_t)?;
                    let delay = table_delay(opt_t)?;
                    Ok((chat_id, target, delay))
                }
                _ => {
                    let target = StickerTarget::from_string(&raw_str)?;
                    let delay = parse_delay(a3)?;
                    Ok((chat_id, target, delay))
                }
            }
        }
        _ => Err(mlua::Error::RuntimeError(
            "send_sticker destination must be a pack string, file path, or table".into(),
        )),
    }
}

/// Parses arguments for `event:reply_sticker(...)`.
///
/// Supports:
/// - `event:reply_sticker { set = "Animals", index = 1, delay = 0.5 }`
/// - `event:reply_sticker("Animals:1", 0.5)`
/// - `event:reply_sticker("Animals", 2, 0.5)`
/// - `event:reply_sticker("Animals", "🐱", 0.5)`
/// - `event:reply_sticker({ set = "Animals", index = 1 }, 0.5)`
/// - `event:reply_sticker("data/stickers/cat.webp")`
pub fn parse_reply_sticker_args(
    a1: Value,
    a2: Option<Value>,
    a3: Option<Value>,
) -> Result<(StickerTarget, Option<f64>), mlua::Error> {
    match a1 {
        Value::Table(ref t) => {
            let target = StickerTarget::from_table(t)?;
            let delay = match table_delay(t)? {
                Some(d) => Some(d),
                None => parse_delay(a2)?,
            };
            Ok((target, delay))
        }
        Value::String(ref s) => {
            let raw_str = s.to_str()?;
            match a2 {
                Some(Value::Integer(idx)) => {
                    if idx < 1 {
                        return Err(mlua::Error::RuntimeError(format!(
                            "Sticker index must be >= 1, got {idx}"
                        )));
                    }
                    let set_name = clean_sticker_set_name(&raw_str);
                    let target = StickerTarget::Pack {
                        set_name,
                        index: Some(idx as usize),
                        emoji: None,
                    };
                    let delay = parse_delay(a3)?;
                    Ok((target, delay))
                }
                Some(Value::String(ref emoji_s)) => {
                    let set_name = clean_sticker_set_name(&raw_str);
                    let target = StickerTarget::Pack {
                        set_name,
                        index: None,
                        emoji: Some(emoji_s.to_str()?.to_string()),
                    };
                    let delay = parse_delay(a3)?;
                    Ok((target, delay))
                }
                Some(Value::Table(ref opt_t)) => {
                    let target = StickerTarget::from_string_and_table(&raw_str, opt_t)?;
                    let delay = table_delay(opt_t)?;
                    Ok((target, delay))
                }
                _ => {
                    let target = StickerTarget::from_string(&raw_str)?;
                    let delay = parse_delay(a2)?;
                    Ok((target, delay))
                }
            }
        }
        _ => Err(mlua::Error::RuntimeError(
            "reply_sticker requires a pack string, file path, or options table".into(),
        )),
    }
}

/// Resolves a sticker from cache or Telegram MTProto and dispatches it to the peer.
pub async fn resolve_and_send_sticker(
    client: &Client,
    peer_ref: PeerRef,
    target: &StickerTarget,
    reply_to: Option<i32>,
    delay: Option<f64>,
    cache: &StickerCache,
) -> Result<(), mlua::Error> {
    apply_optional_delay(delay).await;

    match target {
        StickerTarget::Pack {
            set_name,
            index,
            emoji,
        } => {
            let clean_name = clean_sticker_set_name(set_name);
            if clean_name.is_empty() {
                return Err(mlua::Error::RuntimeError(
                    "Sticker pack name cannot be empty".into(),
                ));
            }

            let mut retried = false;
            loop {
                // Check in-memory cache first
                let cached_set = {
                    let guard = cache.read().await;
                    guard.get(&clean_name).cloned()
                };

                let set_data = match cached_set {
                    Some(set) => set,
                    None => {
                        let req = tl::functions::messages::GetStickerSet {
                            stickerset: tl::enums::InputStickerSet::ShortName(
                                tl::types::InputStickerSetShortName {
                                    short_name: clean_name.clone(),
                                },
                            ),
                            hash: 0,
                        };
                        let res = invoke_with_flood_wait(client, &req).await?;
                        match res {
                            tl::enums::messages::StickerSet::Set(set) => {
                                let mut guard = cache.write().await;
                                guard.insert(clean_name.clone(), set.clone());
                                set
                            }
                            tl::enums::messages::StickerSet::NotModified => {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "Sticker set '{clean_name}' not modified"
                                )));
                            }
                        }
                    }
                };

                // Select document from sticker set
                let doc_tl = if let Some(target_emoji) = emoji {
                    let target_doc_id = set_data.packs.iter().find_map(|p| {
                        let tl::enums::StickerPack::Pack(pack) = p;
                        if !pack.emoticon.is_empty()
                            && (pack.emoticon == *target_emoji
                                || pack.emoticon.contains(target_emoji.as_str())
                                || target_emoji.contains(&pack.emoticon))
                        {
                            pack.documents.first().copied()
                        } else {
                            None
                        }
                    });

                    match target_doc_id {
                        Some(doc_id) => set_data.documents.iter().find(|d| {
                            if let tl::enums::Document::Document(doc) = d {
                                doc.id == doc_id
                            } else {
                                false
                            }
                        }),
                        None => {
                            return Err(mlua::Error::RuntimeError(format!(
                                "Emoji '{target_emoji}' not found in sticker pack '{clean_name}'"
                            )));
                        }
                    }
                } else {
                    let idx = index.unwrap_or(1);
                    if idx == 0 || idx > set_data.documents.len() {
                        return Err(mlua::Error::RuntimeError(format!(
                            "Sticker index {idx} out of bounds: pack '{clean_name}' has {} stickers",
                            set_data.documents.len()
                        )));
                    }
                    set_data.documents.get(idx - 1)
                };

                let doc_tl = doc_tl.ok_or_else(|| {
                    mlua::Error::RuntimeError(format!("Sticker not found in pack '{clean_name}'"))
                })?;

                let (doc_id, access_hash, file_reference) = match doc_tl {
                    tl::enums::Document::Document(d) => {
                        (d.id, d.access_hash, d.file_reference.clone())
                    }
                    tl::enums::Document::Empty(_) => {
                        return Err(mlua::Error::RuntimeError(
                            "Encountered empty document in sticker set".into(),
                        ));
                    }
                };

                let input_doc = tl::types::InputDocument {
                    id: doc_id,
                    access_hash,
                    file_reference,
                };
                let input_media = tl::types::InputMediaDocument {
                    spoiler: false,
                    id: tl::enums::InputDocument::Document(input_doc),
                    ttl_seconds: None,
                    query: None,
                    video_cover: None,
                    video_timestamp: None,
                };

                let mut msg = InputMessage::new().media(input_media);
                if let Some(r_id) = reply_to {
                    msg = msg.reply_to(Some(r_id));
                }

                match invoke_send_message(client, peer_ref, msg).await {
                    Ok(_) => {
                        info!(target: "oxidegram", "[STICKER] Sent sticker from pack \"{}\"", clean_name);
                        return Ok(());
                    }
                    Err(err) if !retried && err.to_string().contains("FILE_REFERENCE_EXPIRED") => {
                        retried = true;
                        cache.write().await.remove(&clean_name);
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        StickerTarget::LocalFile { path, emoji } => {
            let uploaded = tokio::time::timeout(NETWORK_TIMEOUT, client.upload_file(path))
                .await
                .map_err(|_| mlua::Error::RuntimeError("Upload sticker file timed out".into()))?
                .map_err(|e| {
                    mlua::Error::RuntimeError(format!("Failed to upload sticker '{path}': {e}"))
                })?;

            let file_name = Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("sticker.webp")
                .to_string();

            let mime_type = if path.ends_with(".tgs") {
                "application/x-tgsticker"
            } else if path.ends_with(".webm") {
                "video/webm"
            } else {
                "image/webp"
            };

            let input_media = tl::types::InputMediaUploadedDocument {
                nosound_video: false,
                force_file: false,
                spoiler: false,
                file: uploaded.raw,
                thumb: None,
                mime_type: mime_type.to_string(),
                attributes: vec![
                    tl::enums::DocumentAttribute::Sticker(tl::types::DocumentAttributeSticker {
                        mask: false,
                        alt: emoji.clone().unwrap_or_default(),
                        stickerset: tl::enums::InputStickerSet::Empty,
                        mask_coords: None,
                    }),
                    tl::enums::DocumentAttribute::Filename(tl::types::DocumentAttributeFilename {
                        file_name,
                    }),
                ],
                stickers: None,
                ttl_seconds: None,
                video_cover: None,
                video_timestamp: None,
            };

            let mut msg = InputMessage::new().media(input_media);
            if let Some(r_id) = reply_to {
                msg = msg.reply_to(Some(r_id));
            }

            invoke_send_message(client, peer_ref, msg).await?;
            info!(target: "oxidegram", "[STICKER] Uploaded and sent custom sticker \"{}\"", path);
            Ok(())
        }
        StickerTarget::Document {
            id,
            access_hash,
            file_reference,
        } => {
            let input_doc = tl::types::InputDocument {
                id: *id,
                access_hash: *access_hash,
                file_reference: file_reference.clone(),
            };
            let input_media = tl::types::InputMediaDocument {
                spoiler: false,
                id: tl::enums::InputDocument::Document(input_doc),
                ttl_seconds: None,
                query: None,
                video_cover: None,
                video_timestamp: None,
            };
            let mut msg = InputMessage::new().media(input_media);
            if let Some(r_id) = reply_to {
                msg = msg.reply_to(Some(r_id));
            }
            invoke_send_message(client, peer_ref, msg).await?;
            info!(target: "oxidegram", "[STICKER] Sent sticker document {id}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlua::Lua;

    #[test]
    fn test_clean_sticker_set_name() {
        assert_eq!(clean_sticker_set_name("Animals"), "Animals");
        assert_eq!(
            clean_sticker_set_name("https://t.me/addstickers/HotCherry"),
            "HotCherry"
        );
        assert_eq!(
            clean_sticker_set_name("t.me/addstickers/HotCherry#3"),
            "HotCherry"
        );
        assert_eq!(
            clean_sticker_set_name("tg://addstickers?set=HotCherry"),
            "HotCherry"
        );
        assert_eq!(clean_sticker_set_name("Animals:2"), "Animals");
        assert_eq!(clean_sticker_set_name("Animals:🐱"), "Animals");
    }

    #[test]
    fn test_parse_sticker_target_from_string() {
        // Simple pack
        assert_eq!(
            StickerTarget::from_string("HotCherry").unwrap(),
            StickerTarget::Pack {
                set_name: "HotCherry".into(),
                index: Some(1),
                emoji: None,
            }
        );

        // Pack with index
        assert_eq!(
            StickerTarget::from_string("HotCherry:5").unwrap(),
            StickerTarget::Pack {
                set_name: "HotCherry".into(),
                index: Some(5),
                emoji: None,
            }
        );

        // Pack with emoji
        assert_eq!(
            StickerTarget::from_string("Animals:🐱").unwrap(),
            StickerTarget::Pack {
                set_name: "Animals".into(),
                index: None,
                emoji: Some("🐱".into()),
            }
        );

        // URL with hash index
        assert_eq!(
            StickerTarget::from_string("https://t.me/addstickers/Animals#7").unwrap(),
            StickerTarget::Pack {
                set_name: "Animals".into(),
                index: Some(7),
                emoji: None,
            }
        );

        // File path
        assert_eq!(
            StickerTarget::from_string("stickers/smile.webp").unwrap(),
            StickerTarget::LocalFile {
                path: "stickers/smile.webp".into(),
                emoji: None,
            }
        );
    }

    #[test]
    fn test_parse_send_sticker_args_table() {
        let lua = Lua::new();
        let table = lua.create_table().unwrap();
        table.set("chat_id", 12345i64).unwrap();
        table.set("set", "Animals").unwrap();
        table.set("index", 3usize).unwrap();
        table.set("delay", 0.5f64).unwrap();

        let (chat_id, target, delay) =
            parse_send_sticker_args(Value::Table(table), None, None, None).unwrap();
        assert_eq!(chat_id, 12345);
        assert_eq!(delay, Some(0.5));
        assert_eq!(
            target,
            StickerTarget::Pack {
                set_name: "Animals".into(),
                index: Some(3),
                emoji: None,
            }
        );
    }

    #[test]
    fn test_parse_send_sticker_args_positional() {
        let lua = Lua::new();
        let s_val = Value::String(lua.create_string("Animals").unwrap());
        let (chat_id, target, delay) = parse_send_sticker_args(
            Value::Integer(999),
            Some(s_val),
            Some(Value::Integer(4)),
            Some(Value::Number(1.0)),
        )
        .unwrap();

        assert_eq!(chat_id, 999);
        assert_eq!(delay, Some(1.0));
        assert_eq!(
            target,
            StickerTarget::Pack {
                set_name: "Animals".into(),
                index: Some(4),
                emoji: None,
            }
        );
    }

    #[test]
    fn test_parse_reply_sticker_args_positional_emoji() {
        let lua = Lua::new();
        let s_val = Value::String(lua.create_string("Animals").unwrap());
        let emoji_val = Value::String(lua.create_string("🔥").unwrap());
        let (target, delay) =
            parse_reply_sticker_args(s_val, Some(emoji_val), Some(Value::Number(0.2))).unwrap();

        assert_eq!(delay, Some(0.2));
        assert_eq!(
            target,
            StickerTarget::Pack {
                set_name: "Animals".into(),
                index: None,
                emoji: Some("🔥".into()),
            }
        );
    }

    #[test]
    fn test_sticker_zero_index_is_rejected_and_doc_id_alias_works() {
        let lua = Lua::new();
        let s_val = Value::String(lua.create_string("Animals").unwrap());
        let err = parse_send_sticker_args(
            Value::Integer(1),
            Some(s_val),
            Some(Value::Integer(0)),
            None,
        );
        assert!(err.is_err());

        let tbl = lua.create_table().unwrap();
        tbl.set("doc_id", 123456i64).unwrap();
        tbl.set("access_hash", 999i64).unwrap();
        tbl.set("file_reference", STANDARD.encode(b"ref_bytes"))
            .unwrap();
        let target = StickerTarget::from_table(&tbl).unwrap();
        assert_eq!(
            target,
            StickerTarget::Document {
                id: 123456,
                access_hash: 999,
                file_reference: b"ref_bytes".to_vec(),
            }
        );
    }

    #[test]
    fn test_send_sticker_table_with_positional_url_and_pack_index() {
        let lua = Lua::new();

        // Mixed named chat_id + positional URL#index:
        // ox.send_sticker { chat_id = 5368542790, "https://t.me/addstickers/UkrainianSuperior_by_fStikBot#2" }
        let tbl_url: Table = lua
            .load(r#"return { chat_id = 5368542790, "https://t.me/addstickers/UkrainianSuperior_by_fStikBot#2" }"#)
            .eval()
            .unwrap();
        let (chat_id, target, delay) =
            parse_send_sticker_args(Value::Table(tbl_url), None, None, None).unwrap();
        assert_eq!(chat_id, 5368542790);
        assert_eq!(delay, None);
        assert_eq!(
            target,
            StickerTarget::Pack {
                set_name: "UkrainianSuperior_by_fStikBot".into(),
                index: Some(2),
                emoji: None,
            }
        );

        // Mixed named chat_id + positional pack + positional index + delay:
        let tbl_pair: Table = lua
            .load(r#"return { chat_id = 5368542790, "HotCherry", 3, delay = 0.5 }"#)
            .eval()
            .unwrap();
        let (chat_id2, target2, delay2) =
            parse_send_sticker_args(Value::Table(tbl_pair), None, None, None).unwrap();
        assert_eq!(chat_id2, 5368542790);
        assert_eq!(delay2, Some(0.5));
        assert_eq!(
            target2,
            StickerTarget::Pack {
                set_name: "HotCherry".into(),
                index: Some(3),
                emoji: None,
            }
        );

        // Named `set` containing full URL#index:
        let tbl_set_url: Table = lua
            .load(
                r#"return { chat_id = 5368542790, set = "https://t.me/addstickers/HotCherry#4" }"#,
            )
            .eval()
            .unwrap();
        let (_, target3, _) =
            parse_send_sticker_args(Value::Table(tbl_set_url), None, None, None).unwrap();
        assert_eq!(
            target3,
            StickerTarget::Pack {
                set_name: "HotCherry".into(),
                index: Some(4),
                emoji: None,
            }
        );

        // reply_sticker { "Pack#2" }
        let reply_tbl: Table = lua
            .load(r#"return { "https://t.me/addstickers/UkrainianSuperior_by_fStikBot#2", delay = 0.25 }"#)
            .eval()
            .unwrap();
        let (reply_target, reply_delay) =
            parse_reply_sticker_args(Value::Table(reply_tbl), None, None).unwrap();
        assert_eq!(reply_delay, Some(0.25));
        assert_eq!(
            reply_target,
            StickerTarget::Pack {
                set_name: "UkrainianSuperior_by_fStikBot".into(),
                index: Some(2),
                emoji: None,
            }
        );
    }
}
