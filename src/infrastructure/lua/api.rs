//! Registration and bindings for global `ox.*` Lua API methods.

use crate::application::automation::BotConsole;
use crate::domain::automation::{
    ButtonKind, ChatType, FilterMatchResult, MessageFilter, MessageMarkup,
};
use crate::errors::{OxideError, ScriptError};
use crate::infrastructure::NETWORK_TIMEOUT;
use crate::infrastructure::lua::backend::TelegramBackend;
use crate::infrastructure::lua::buttons::markup_to_lua_table;
use crate::infrastructure::lua::filters::parse_message_filter;
use grammers_client::Client;
use grammers_client::message::InputMessage;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use mlua::{Function, Lua, RegistryKey, Table, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex, RwLock, watch};

/// Registered message handler containing callback key and optional filter.
#[derive(Clone)]
pub struct RegisteredHandler {
    pub callback_key: Arc<RegistryKey>,
    pub filter: Option<MessageFilter>,
}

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

/// Helper function to asynchronously sleep for the given delay with subtle jitter (to humanize requests).
pub async fn apply_optional_delay(delay: Option<f64>) {
    if let Some(d) = delay
        && d > 0.0
    {
        let jitter_factor = (rand::random::<f64>() - 0.5) * 0.2;
        let final_delay = (d + d * jitter_factor).max(0.01);
        tokio::time::sleep(std::time::Duration::from_secs_f64(final_delay)).await;
    }
}

/// Helper function to build an `InputMessage` applying Markdown or HTML parsing if configured.
pub fn build_input_message(text: &str, parse_mode: Option<&str>) -> InputMessage {
    match parse_mode.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("markdown") | Some("md") => InputMessage::new().markdown(text),
        Some("html") => InputMessage::new().html(text),
        _ => InputMessage::new().text(text),
    }
}

/// Options parsed from an optional Lua table argument.
pub struct MessageOptions {
    pub delay: Option<f64>,
    pub parse_mode: Option<String>,
}

/// Parses message options from either a number (delay) or a table ({ delay = 1.0, parse_mode = "markdown" }).
pub fn parse_message_options(val: Option<Value>) -> Result<MessageOptions, mlua::Error> {
    match val {
        Some(Value::Number(n)) => Ok(MessageOptions {
            delay: Some(n),
            parse_mode: None,
        }),
        Some(Value::Integer(i)) => Ok(MessageOptions {
            delay: Some(i as f64),
            parse_mode: None,
        }),
        Some(Value::Table(t)) => {
            let delay: Option<f64> = t.get("delay").ok();
            let parse_mode: Option<String> = t.get("parse_mode").ok();
            Ok(MessageOptions { delay, parse_mode })
        }
        _ => Ok(MessageOptions {
            delay: None,
            parse_mode: None,
        }),
    }
}

/// Parses `send_message` / `reply` arguments supporting both positional and single-table named argument forms.
pub fn parse_send_message_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
) -> Result<(i64, String, MessageOptions), mlua::Error> {
    if let Value::Table(tbl) = &arg1
        && (tbl.contains_key("text")? || tbl.contains_key("message")?)
    {
        let chat_id = tbl
            .get::<i64>("chat_id")
            .or_else(|_| tbl.get::<i64>("chat"))
            .or_else(|_| tbl.get::<i64>("to"))
            .map_err(|_| {
                mlua::Error::RuntimeError(
                    "send_message named table argument requires 'chat_id'".into(),
                )
            })?;
        let text = tbl
            .get::<String>("text")
            .or_else(|_| tbl.get::<String>("message"))
            .map_err(|_| {
                mlua::Error::RuntimeError(
                    "send_message named table argument requires 'text'".into(),
                )
            })?;
        let delay: Option<f64> = tbl.get("delay").ok();
        let parse_mode: Option<String> = tbl.get("parse_mode").ok();
        return Ok((chat_id, text, MessageOptions { delay, parse_mode }));
    }

    let chat_id = match arg1 {
        Value::Integer(i) => i,
        Value::Number(n) => n as i64,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "send_message expects chat_id (number) or table with named parameters".into(),
            ));
        }
    };
    let text = match arg2 {
        Some(Value::String(s)) => s.to_str()?.to_string(),
        Some(Value::Integer(i)) => i.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "send_message expects text (string) as second parameter".into(),
            ));
        }
    };
    let opts = parse_message_options(arg3)?;
    Ok((chat_id, text, opts))
}

/// Parses `edit_message` arguments supporting both positional and single-table named argument forms.
pub fn parse_edit_message_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
    arg4: Option<Value>,
) -> Result<(i64, i32, String, MessageOptions), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("text")? || t.contains_key("message")?)
    {
        let chat_id = t
            .get::<i64>("chat_id")
            .or_else(|_| t.get::<i64>("chat"))
            .map_err(|_| {
                mlua::Error::RuntimeError(
                    "edit_message named table argument requires 'chat_id'".into(),
                )
            })?;
        let message_id = t
            .get::<i32>("message_id")
            .or_else(|_| t.get::<i32>("id"))
            .map_err(|_| {
                mlua::Error::RuntimeError(
                    "edit_message named table argument requires 'message_id'".into(),
                )
            })?;
        let text = t
            .get::<String>("text")
            .or_else(|_| t.get::<String>("message"))
            .map_err(|_| {
                mlua::Error::RuntimeError(
                    "edit_message named table argument requires 'text'".into(),
                )
            })?;
        let delay: Option<f64> = t.get("delay").ok();
        let parse_mode: Option<String> = t.get("parse_mode").ok();
        return Ok((
            chat_id,
            message_id,
            text,
            MessageOptions { delay, parse_mode },
        ));
    }

    let chat_id = match arg1 {
        Value::Integer(i) => i,
        Value::Number(n) => n as i64,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "edit_message expects chat_id (number) or table".into(),
            ));
        }
    };
    let message_id = match arg2 {
        Some(Value::Integer(i)) => i as i32,
        Some(Value::Number(n)) => n as i32,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "edit_message expects message_id (number) as second parameter".into(),
            ));
        }
    };
    let text = match arg3 {
        Some(Value::String(s)) => s.to_str()?.to_string(),
        Some(Value::Integer(i)) => i.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "edit_message expects new text as third parameter".into(),
            ));
        }
    };
    let opts = parse_message_options(arg4)?;
    Ok((chat_id, message_id, text, opts))
}

/// Parses `delete_message` arguments supporting both positional and single-table named argument forms.
pub fn parse_delete_message_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
) -> Result<(i64, Vec<i32>, Option<f64>), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("chat_id")? || t.contains_key("chat")?)
    {
        let chat_id = t.get::<i64>("chat_id").or_else(|_| t.get::<i64>("chat"))?;
        let delay: Option<f64> = t.get("delay").ok();
        let ids = if let Ok(id) = t.get::<i32>("message_id") {
            vec![id]
        } else if let Ok(id) = t.get::<i32>("id") {
            vec![id]
        } else if let Ok(ids_tbl) = t.get::<Table>("ids") {
            let mut list = Vec::new();
            for id in ids_tbl.sequence_values::<i32>().flatten() {
                list.push(id);
            }
            list
        } else {
            return Err(mlua::Error::RuntimeError(
                "delete_message requires 'message_id' or 'ids'".into(),
            ));
        };
        return Ok((chat_id, ids, delay));
    }

    let chat_id = match arg1 {
        Value::Integer(i) => i,
        Value::Number(n) => n as i64,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "delete_message expects chat_id (number) or table".into(),
            ));
        }
    };

    let ids = match arg2 {
        Some(Value::Integer(i)) => vec![i as i32],
        Some(Value::Number(n)) => vec![n as i32],
        Some(Value::Table(t)) => {
            let mut list = Vec::new();
            for id in t.sequence_values::<i32>().flatten() {
                list.push(id);
            }
            list
        }
        _ => {
            return Err(mlua::Error::RuntimeError(
                "delete_message expects message_id or array of IDs".into(),
            ));
        }
    };

    let delay = match arg3 {
        Some(Value::Number(n)) => Some(n),
        Some(Value::Integer(i)) => Some(i as f64),
        _ => None,
    };

    Ok((chat_id, ids, delay))
}

/// Parses `send_reaction` arguments supporting both positional and single-table named argument forms.
pub fn parse_react_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
    arg4: Option<Value>,
) -> Result<(i64, i32, String, Option<f64>), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("reaction")? || t.contains_key("emoji")?)
    {
        let chat_id = t
            .get::<i64>("chat_id")
            .or_else(|_| t.get::<i64>("chat"))
            .map_err(|_| {
                mlua::Error::RuntimeError("send_reaction named table requires 'chat_id'".into())
            })?;
        let message_id = t
            .get::<i32>("message_id")
            .or_else(|_| t.get::<i32>("id"))
            .map_err(|_| {
                mlua::Error::RuntimeError("send_reaction named table requires 'message_id'".into())
            })?;
        let reaction = t
            .get::<String>("reaction")
            .or_else(|_| t.get::<String>("emoji"))
            .map_err(|_| {
                mlua::Error::RuntimeError(
                    "send_reaction named table requires 'reaction' or 'emoji'".into(),
                )
            })?;
        let delay: Option<f64> = t.get("delay").ok();
        return Ok((chat_id, message_id, reaction, delay));
    }

    let chat_id = match arg1 {
        Value::Integer(i) => i,
        Value::Number(n) => n as i64,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "send_reaction expects chat_id (number) or table".into(),
            ));
        }
    };
    let message_id = match arg2 {
        Some(Value::Integer(i)) => i as i32,
        Some(Value::Number(n)) => n as i32,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "send_reaction expects message_id as second argument".into(),
            ));
        }
    };
    let emoji = match arg3 {
        Some(Value::String(s)) => s.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "send_reaction expects emoji string as third argument".into(),
            ));
        }
    };
    let delay = match arg4 {
        Some(Value::Number(n)) => Some(n),
        Some(Value::Integer(i)) => Some(i as f64),
        _ => None,
    };
    Ok((chat_id, message_id, emoji, delay))
}

/// Parses `pin_message` arguments supporting both positional and single-table named argument forms.
pub fn parse_pin_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
) -> Result<(i64, i32, Option<f64>), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("message_id")? || t.contains_key("id")?)
    {
        let chat_id = t
            .get::<i64>("chat_id")
            .or_else(|_| t.get::<i64>("chat"))
            .map_err(|_| {
                mlua::Error::RuntimeError("pin_message table requires 'chat_id'".into())
            })?;
        let message_id = t
            .get::<i32>("message_id")
            .or_else(|_| t.get::<i32>("id"))
            .map_err(|_| {
                mlua::Error::RuntimeError("pin_message table requires 'message_id'".into())
            })?;
        let delay: Option<f64> = t.get("delay").ok();
        return Ok((chat_id, message_id, delay));
    }

    let chat_id = match arg1 {
        Value::Integer(i) => i,
        Value::Number(n) => n as i64,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "pin_message expects chat_id (number) or table".into(),
            ));
        }
    };
    let message_id = match arg2 {
        Some(Value::Integer(i)) => i as i32,
        Some(Value::Number(n)) => n as i32,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "pin_message expects message_id as second parameter".into(),
            ));
        }
    };
    let delay = match arg3 {
        Some(Value::Number(n)) => Some(n),
        Some(Value::Integer(i)) => Some(i as f64),
        _ => None,
    };

    Ok((chat_id, message_id, delay))
}

/// Parses `forward_message` arguments supporting both positional and single-table named argument forms.
pub fn parse_forward_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
) -> Result<(i64, i64, i32), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("message_id")? || t.contains_key("id")?)
    {
        let to_chat = t
            .get::<i64>("to_chat_id")
            .or_else(|_| t.get::<i64>("to"))
            .map_err(|_| {
                mlua::Error::RuntimeError(
                    "forward_message table requires 'to_chat_id' or 'to'".into(),
                )
            })?;
        let from_chat = t
            .get::<i64>("from_chat_id")
            .or_else(|_| t.get::<i64>("from"))
            .map_err(|_| {
                mlua::Error::RuntimeError(
                    "forward_message table requires 'from_chat_id' or 'from'".into(),
                )
            })?;
        let message_id = t
            .get::<i32>("message_id")
            .or_else(|_| t.get::<i32>("id"))
            .map_err(|_| {
                mlua::Error::RuntimeError(
                    "forward_message table requires 'message_id' or 'id'".into(),
                )
            })?;
        return Ok((to_chat, from_chat, message_id));
    }

    let to_chat = match arg1 {
        Value::Integer(i) => i,
        Value::Number(n) => n as i64,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "forward_message expects to_chat_id (number) or table".into(),
            ));
        }
    };
    let from_chat = match arg2 {
        Some(Value::Integer(i)) => i,
        Some(Value::Number(n)) => n as i64,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "forward_message expects from_chat_id (number) as second parameter".into(),
            ));
        }
    };
    let message_id = match arg3 {
        Some(Value::Integer(i)) => i as i32,
        Some(Value::Number(n)) => n as i32,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "forward_message expects message_id as third parameter".into(),
            ));
        }
    };

    Ok((to_chat, from_chat, message_id))
}

/// Parses media sending arguments (`send_image`, `send_document`, `send_audio`, `send_voice`).
pub fn parse_media_send_args(
    fn_name: &str,
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
    arg4: Option<Value>,
) -> Result<(i64, String, Option<String>, MessageOptions), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("path")? || t.contains_key("file")?)
    {
        let chat_id = t
            .get::<i64>("chat_id")
            .or_else(|_| t.get::<i64>("chat"))
            .or_else(|_| t.get::<i64>("to"))
            .map_err(|_| {
                mlua::Error::RuntimeError(format!("{fn_name} table argument requires 'chat_id'"))
            })?;
        let path = t
            .get::<String>("path")
            .or_else(|_| t.get::<String>("file"))
            .map_err(|_| {
                mlua::Error::RuntimeError(format!("{fn_name} table argument requires 'path'"))
            })?;
        let caption: Option<String> = t.get("caption").ok();
        let delay: Option<f64> = t.get("delay").ok();
        let parse_mode: Option<String> = t.get("parse_mode").ok();
        return Ok((chat_id, path, caption, MessageOptions { delay, parse_mode }));
    }

    let chat_id = match arg1 {
        Value::Integer(i) => i,
        Value::Number(n) => n as i64,
        _ => {
            return Err(mlua::Error::RuntimeError(format!(
                "{fn_name} expects chat_id (number) or table with named parameters"
            )));
        }
    };

    let path = match arg2 {
        Some(Value::String(s)) => s.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(format!(
                "{fn_name} expects path (string) as second parameter"
            )));
        }
    };

    let (caption, opts) = match (arg3, arg4) {
        (Some(Value::String(c)), fourth) => {
            let opts = parse_message_options(fourth)?;
            (Some(c.to_str()?.to_string()), opts)
        }
        (Some(Value::Table(t)), _) => {
            let opts = parse_message_options(Some(Value::Table(t)))?;
            (None, opts)
        }
        (Some(Value::Number(n)), _) => {
            let opts = parse_message_options(Some(Value::Number(n)))?;
            (None, opts)
        }
        (Some(Value::Integer(i)), _) => {
            let opts = parse_message_options(Some(Value::Integer(i)))?;
            (None, opts)
        }
        _ => (None, parse_message_options(None)?),
    };

    Ok((chat_id, path, caption, opts))
}

/// Parses `click_button` arguments.
pub fn parse_click_button_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
) -> Result<(i64, i32, String), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("data")? || t.contains_key("query")?)
    {
        let chat_id = t
            .get::<i64>("chat_id")
            .or_else(|_| t.get::<i64>("chat"))
            .map_err(|_| {
                mlua::Error::RuntimeError("click_button table requires 'chat_id'".into())
            })?;
        let message_id = t
            .get::<i32>("message_id")
            .or_else(|_| t.get::<i32>("id"))
            .map_err(|_| {
                mlua::Error::RuntimeError("click_button table requires 'message_id'".into())
            })?;
        let data = t
            .get::<String>("data")
            .or_else(|_| t.get::<String>("query"))
            .map_err(|_| mlua::Error::RuntimeError("click_button table requires 'data'".into()))?;
        return Ok((chat_id, message_id, data));
    }

    let chat_id = match arg1 {
        Value::Integer(i) => i,
        Value::Number(n) => n as i64,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "click_button expects chat_id as first argument".into(),
            ));
        }
    };
    let message_id = match arg2 {
        Some(Value::Integer(i)) => i as i32,
        Some(Value::Number(n)) => n as i32,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "click_button expects message_id as second argument".into(),
            ));
        }
    };
    let data = match arg3 {
        Some(Value::String(s)) => s.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "click_button expects data (string) as third argument".into(),
            ));
        }
    };

    Ok((chat_id, message_id, data))
}

/// Return type for `parse_file_args`.
pub type FileArgs = (String, Option<String>, bool, Option<Vec<String>>);

/// Parses `file` arguments supporting both positional and single-table forms.
pub fn parse_file_args(arg1: Value, arg2: Option<Value>) -> Result<FileArgs, mlua::Error> {
    if let Value::Table(t) = &arg1
        && t.contains_key("prompt")?
    {
        let prompt: String = t.get("prompt")?;
        let default: Option<String> = t.get("default").ok();
        let must_exist: bool = t.get("must_exist").unwrap_or(true);
        let extensions = match t.get::<Value>("extensions").ok() {
            Some(Value::Table(ext_tbl)) => {
                let mut list = Vec::new();
                for item in ext_tbl.sequence_values::<String>().flatten() {
                    list.push(item);
                }
                Some(list)
            }
            Some(Value::String(s)) => {
                let s_str = s.to_str()?.to_string();
                Some(
                    s_str
                        .split(',')
                        .map(|x| x.trim().trim_start_matches('.').to_string())
                        .collect(),
                )
            }
            _ => None,
        };
        return Ok((prompt, default, must_exist, extensions));
    }

    let prompt = match arg1 {
        Value::String(s) => s.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "file requires prompt (string) or table with named parameters".into(),
            ));
        }
    };

    let mut default = None;
    let mut must_exist = true;
    let mut extensions = None;

    if let Some(second) = arg2 {
        match second {
            Value::String(s) => {
                default = Some(s.to_str()?.to_string());
            }
            Value::Table(t) => {
                default = t.get("default").ok();
                must_exist = t.get("must_exist").unwrap_or(true);
                extensions = match t.get::<Value>("extensions").ok() {
                    Some(Value::Table(ext_tbl)) => {
                        let mut list = Vec::new();
                        for item in ext_tbl.sequence_values::<String>().flatten() {
                            list.push(item);
                        }
                        Some(list)
                    }
                    Some(Value::String(s)) => {
                        let s_str = s.to_str()?.to_string();
                        Some(
                            s_str
                                .split(',')
                                .map(|x| x.trim().trim_start_matches('.').to_string())
                                .collect(),
                        )
                    }
                    _ => None,
                };
            }
            _ => {}
        }
    }

    Ok((prompt, default, must_exist, extensions))
}

/// Helper to parse select options from a Lua table.
pub fn parse_select_options(val: &Value) -> Result<(Vec<String>, Vec<String>), mlua::Error> {
    let t = match val {
        Value::Table(t) => t,
        _ => return Err(mlua::Error::RuntimeError("Options must be a table".into())),
    };

    let mut labels = Vec::new();
    let mut values = Vec::new();

    for pair in t.sequence_values::<Value>() {
        let item =
            pair.map_err(|e| mlua::Error::RuntimeError(format!("Invalid select option: {e}")))?;
        match item {
            Value::String(s) => {
                let s_str = s
                    .to_str()
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?
                    .to_string();
                labels.push(s_str.clone());
                values.push(s_str);
            }
            Value::Table(item_table) => {
                let label: String = item_table
                    .get("label")
                    .or_else(|_| item_table.get("name"))
                    .or_else(|_| item_table.get("text"))
                    .map_err(|_| {
                        mlua::Error::RuntimeError(
                            "Select option table must have 'label' or 'name'".into(),
                        )
                    })?;
                let val: String = item_table.get("value").unwrap_or_else(|_| label.clone());
                labels.push(label);
                values.push(val);
            }
            other => {
                let s = other
                    .to_string()
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                labels.push(s.clone());
                values.push(s);
            }
        }
    }

    if labels.is_empty() {
        return Err(mlua::Error::RuntimeError(
            "Select options array cannot be empty".into(),
        ));
    }

    Ok((labels, values))
}

/// Helper to parse `ox.select` arguments, supporting both positional:
/// `(prompt, options, default)`
/// and single-table named form:
/// `{ prompt = "...", options = { ... }, default = "..." }`.
pub fn parse_select_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
) -> Result<(String, Value, Option<String>), mlua::Error> {
    if let Value::Table(ref t) = arg1
        && t.contains_key("prompt")?
        && (t.contains_key("options")? || t.contains_key("choices")?)
    {
        let p: String = t.get("prompt")?;
        let opts: Value = t
            .get("options")
            .or_else(|_| t.get("choices"))
            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
        let def: Option<String> = t.get("default").ok();
        return Ok((p, opts, def));
    }

    let p = match arg1 {
        Value::String(s) => s.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "select requires prompt string or options table".into(),
            ));
        }
    };
    let opts =
        arg2.ok_or_else(|| mlua::Error::RuntimeError("select requires options table".into()))?;
    let def = match arg3 {
        Some(Value::String(s)) => Some(s.to_str()?.to_string()),
        Some(Value::Integer(i)) => Some(i.to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    Ok((p, opts, def))
}

/// Helper to parse `ox.confirm` arguments, supporting both positional:
/// `(prompt, default)`
/// and single-table named form:
/// `{ prompt = "...", default = true }`.
pub fn parse_confirm_args(
    arg1: Value,
    arg2: Option<bool>,
) -> Result<(String, Option<bool>), mlua::Error> {
    match arg1 {
        Value::Table(ref t) if t.contains_key("prompt")? => {
            let p: String = t.get("prompt")?;
            let def: Option<bool> = t.get("default").ok();
            Ok((p, def))
        }
        Value::String(s) => Ok((s.to_str()?.to_string(), arg2)),
        _ => Err(mlua::Error::RuntimeError(
            "confirm requires prompt string or table with 'prompt'".into(),
        )),
    }
}

/// Helper to extract formatted log message supporting both `ox.log.info("msg")`
/// and `ox.log:info("msg")`.
pub fn extract_log_msg(a1: Value, a2: Option<Value>) -> Result<String, mlua::Error> {
    let val = match (a1, a2) {
        (Value::Table(_), Some(v)) => v,
        (v, _) => v,
    };
    match val {
        Value::String(s) => Ok(s.to_str()?.to_string()),
        Value::Integer(i) => Ok(i.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Boolean(b) => Ok(b.to_string()),
        _ => Ok(format!("{val:?}")),
    }
}

/// Invokes a raw MTProto request with automatic backoff retry on FloodWait.
pub async fn invoke_with_flood_wait<R: tl::RemoteCall>(
    client: &Client,
    request: &R,
) -> Result<R::Return, mlua::Error> {
    let mut attempts = 0;
    loop {
        attempts += 1;
        let res = tokio::time::timeout(NETWORK_TIMEOUT, client.invoke(request)).await;
        match res {
            Ok(Ok(val)) => return Ok(val),
            Ok(Err(grammers_client::InvocationError::Rpc(rpc_err))) => {
                if rpc_err.name == "FLOOD_WAIT" && attempts <= 3 {
                    let wait_secs = rpc_err.value.unwrap_or(1);
                    tracing::warn!(
                        wait_secs,
                        "Telegram FloodWait detected, backing off and retrying..."
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(wait_secs as u64 + 1)).await;
                    continue;
                }
                return Err(mlua::Error::RuntimeError(format!(
                    "Telegram RPC error: {rpc_err}"
                )));
            }
            Ok(Err(e)) => {
                return Err(mlua::Error::RuntimeError(format!(
                    "Telegram invoke error: {e}"
                )));
            }
            Err(_) => {
                return Err(mlua::Error::RuntimeError(
                    "Telegram request timed out".into(),
                ));
            }
        }
    }
}

/// Sends a message with automatic backoff retry on FloodWait.
pub async fn invoke_send_message(
    client: &Client,
    peer_ref: PeerRef,
    msg: InputMessage,
) -> Result<grammers_client::message::Message, mlua::Error> {
    let mut attempts = 0;
    loop {
        attempts += 1;
        let res =
            tokio::time::timeout(NETWORK_TIMEOUT, client.send_message(peer_ref, msg.clone())).await;
        match res {
            Ok(Ok(m)) => return Ok(m),
            Ok(Err(grammers_client::InvocationError::Rpc(rpc_err))) => {
                if rpc_err.name == "FLOOD_WAIT" && attempts <= 3 {
                    let wait_secs = rpc_err.value.unwrap_or(1);
                    tracing::warn!(
                        wait_secs,
                        "Telegram FloodWait detected on send_message, backing off..."
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(wait_secs as u64 + 1)).await;
                    continue;
                }
                return Err(mlua::Error::RuntimeError(format!(
                    "Telegram send error: {rpc_err}"
                )));
            }
            Ok(Err(e)) => {
                return Err(mlua::Error::RuntimeError(format!(
                    "Telegram send error: {e}"
                )));
            }
            Err(_) => {
                return Err(mlua::Error::RuntimeError(
                    "Telegram send message timed out".into(),
                ));
            }
        }
    }
}

/// Helper function to resolve a `PeerRef` from cache or fallback to dialog iteration.
pub async fn resolve_peer_ref(
    client: &Client,
    peer_refs: &Arc<RwLock<HashMap<i64, PeerRef>>>,
    chat_id: i64,
) -> Result<PeerRef, mlua::Error> {
    if let Some(&cached) = peer_refs.read().await.get(&chat_id) {
        return Ok(cached);
    }

    let mut dialogs = client.iter_dialogs();
    while let Ok(Some(dialog)) = tokio::time::timeout(NETWORK_TIMEOUT, dialogs.next())
        .await
        .map_err(|_| mlua::Error::RuntimeError("Dialog resolution timed out".into()))?
    {
        if let Some(id) = dialog.peer_id().bare_id() {
            let p_ref = dialog.peer_ref();
            peer_refs.write().await.insert(id, p_ref);
            if id == chat_id {
                return Ok(p_ref);
            }
        }
    }

    Err(mlua::Error::RuntimeError(format!(
        "Telegram peer {chat_id} is unknown; receive a message from it first"
    )))
}

/// Helper function to create a stop callback function.
pub fn create_stop_function(lua: &Lua, stop_tx: watch::Sender<bool>) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| {
        stop_tx.send_replace(true);
        Ok(())
    })
}

/// Builds and registers the `ox` global table in the given Lua state.
#[allow(clippy::too_many_arguments)]
pub fn register_ox_table(
    lua: &Lua,
    backend: Arc<dyn TelegramBackend>,
    handlers: Arc<Mutex<Vec<RegisteredHandler>>>,
    console: Arc<dyn BotConsole>,
    stop_tx: watch::Sender<bool>,
    timer_hub: Arc<TimerHub>,
    storage: crate::infrastructure::lua::storage::BotStorage,
) -> Result<(), ScriptError> {
    let ox_table = lua.create_table().map_err(ScriptError::LuaError)?;

    // Register string extensions and global string helpers
    crate::infrastructure::lua::stdlib::register_stdlib(lua, Some(&ox_table))
        .map_err(ScriptError::LuaError)?;

    // Register randomization utilities
    crate::infrastructure::lua::stdlib::register_random_helpers(lua, &ox_table)
        .map_err(ScriptError::LuaError)?;

    // Register persistent key-value storage
    crate::infrastructure::lua::storage::register_storage_api(lua, &ox_table, storage)
        .map_err(ScriptError::LuaError)?;

    // ox.send_message(chat_id, text, [options_or_delay]) OR ox.send_message { ... }
    let b = Arc::clone(&backend);
    let send_msg_fn = lua
        .create_async_function(
            move |_, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (chat_id, text, opts) = parse_send_message_args(arg1, arg2, arg3)?;
                    b.send_message(chat_id, &text, None, opts.parse_mode.as_deref(), opts.delay)
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("send_message", send_msg_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.click_button(chat_id, message_id, data) OR ox.click_button { ... }
    let b = Arc::clone(&backend);
    let click_btn_fn = lua
        .create_async_function(
            move |lua_ctx, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (chat_id, message_id, data) = parse_click_button_args(arg1, arg2, arg3)?;
                    let ans = b
                        .click_button(chat_id, message_id, data.as_bytes(), None, None)
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;

                    let res = lua_ctx.create_table()?;
                    res.set("alert", ans.alert)?;
                    res.set("message", ans.message)?;
                    res.set("url", ans.url)?;
                    Ok(res)
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("click_button", click_btn_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.edit_message(chat_id, message_id, new_text, [options]) OR ox.edit_message { ... }
    let b = Arc::clone(&backend);
    let edit_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3, a4): (Value, Option<Value>, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (chat_id, message_id, new_text, opts) =
                        parse_edit_message_args(a1, a2, a3, a4)?;
                    b.edit_message(
                        chat_id,
                        message_id,
                        &new_text,
                        opts.parse_mode.as_deref(),
                        opts.delay,
                    )
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("edit_message", edit_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.delete_message(chat_id, message_id_or_table, [delay]) OR ox.delete_message { ... }
    let b = Arc::clone(&backend);
    let del_fn = lua
        .create_async_function(
            move |_, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (chat_id, ids, delay) = parse_delete_message_args(arg1, arg2, arg3)?;
                    b.delete_messages(chat_id, &ids, delay)
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("delete_message", del_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.react(chat_id, message_id, emoji, [delay]) OR ox.react { ... }
    let b = Arc::clone(&backend);
    let react_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3, a4): (Value, Option<Value>, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (chat_id, message_id, emoji, delay) = parse_react_args(a1, a2, a3, a4)?;
                    b.send_reaction(chat_id, message_id, &emoji, delay)
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("react", react_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.pin_message(chat_id, message_id, [delay]) OR ox.pin_message { ... }
    let b = Arc::clone(&backend);
    let pin_fn = lua
        .create_async_function(
            move |_, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (chat_id, message_id, delay) = parse_pin_args(arg1, arg2, arg3)?;
                    b.pin_message(chat_id, message_id, false, delay)
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("pin_message", pin_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.unpin_message(chat_id, message_id)
    let b = Arc::clone(&backend);
    let unpin_fn = lua
        .create_async_function(move |_, (chat_id, message_id): (i64, i32)| {
            let b = Arc::clone(&b);
            async move {
                b.unpin_message(chat_id, message_id)
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            }
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("unpin_message", unpin_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.is_simulator() -> bool
    let b = Arc::clone(&backend);
    let is_sim_fn = lua
        .create_function(move |_, ()| Ok(b.is_simulator()))
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("is_simulator", is_sim_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.forward_message(to_chat_id, from_chat_id, message_id) OR ox.forward_message { ... }
    let b = Arc::clone(&backend);
    let fwd_fn = lua
        .create_async_function(
            move |_, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (to_chat_id, from_chat_id, message_id) =
                        parse_forward_args(arg1, arg2, arg3)?;
                    b.forward_messages(to_chat_id, from_chat_id, &[message_id], None)
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("forward_message", fwd_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.send_image(chat_id, path, [caption], [options]) OR ox.send_image { ... }
    let b = Arc::clone(&backend);
    let send_image_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3, a4): (Value, Option<Value>, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (chat_id, path, caption, opts) =
                        parse_media_send_args("send_image", a1, a2, a3, a4)?;
                    b.send_media(
                        chat_id,
                        "image",
                        &path,
                        caption.as_deref(),
                        None,
                        opts.parse_mode.as_deref(),
                        opts.delay,
                    )
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("send_image", send_image_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.send_document(chat_id, path, [caption], [options]) OR ox.send_document { ... }
    let b = Arc::clone(&backend);
    let send_doc_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3, a4): (Value, Option<Value>, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (chat_id, path, caption, opts) =
                        parse_media_send_args("send_document", a1, a2, a3, a4)?;
                    b.send_media(
                        chat_id,
                        "document",
                        &path,
                        caption.as_deref(),
                        None,
                        opts.parse_mode.as_deref(),
                        opts.delay,
                    )
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("send_document", send_doc_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.send_audio(chat_id, path, [caption], [options]) OR ox.send_audio { ... }
    let b = Arc::clone(&backend);
    let send_audio_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3, a4): (Value, Option<Value>, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (chat_id, path, caption, opts) =
                        parse_media_send_args("send_audio", a1, a2, a3, a4)?;
                    b.send_media(
                        chat_id,
                        "audio",
                        &path,
                        caption.as_deref(),
                        None,
                        opts.parse_mode.as_deref(),
                        opts.delay,
                    )
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("send_audio", send_audio_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.send_voice(chat_id, path, [delay]) OR ox.send_voice { ... }
    let b = Arc::clone(&backend);
    let send_voice_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (chat_id, path, _, opts) =
                        parse_media_send_args("send_voice", a1, a2, None, a3)?;
                    b.send_media(chat_id, "voice", &path, None, None, None, opts.delay)
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("send_voice", send_voice_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.send_sticker(chat_id, target, [sub_or_delay], [delay]) OR ox.send_sticker { ... }
    let b = Arc::clone(&backend);
    let send_sticker_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3, a4): (Value, Option<Value>, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (chat_id, target, delay) =
                        crate::infrastructure::lua::stickers::parse_send_sticker_args(
                            a1, a2, a3, a4,
                        )?;
                    b.send_sticker(chat_id, &target, None, delay)
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("send_sticker", send_sticker_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.send_typing(chat_id)
    let b = Arc::clone(&backend);
    let typing_fn = lua
        .create_async_function(move |_, chat_id: i64| {
            let b = Arc::clone(&b);
            async move {
                b.send_typing(chat_id)
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            }
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("send_typing", typing_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.get_me()
    let b = Arc::clone(&backend);
    let get_me_fn = lua
        .create_async_function(move |lua_ctx, ()| {
            let b = Arc::clone(&b);
            async move {
                let me = b
                    .get_me()
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                let tbl = lua_ctx.create_table()?;
                tbl.set("id", me.id)?;
                tbl.set("first_name", me.first_name)?;
                tbl.set("username", me.username)?;
                tbl.set("phone", me.phone)?;
                Ok(tbl)
            }
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("get_me", get_me_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.get_chat(chat_id)
    let b = Arc::clone(&backend);
    let get_chat_fn = lua
        .create_async_function(move |lua_ctx, chat_id: i64| {
            let b = Arc::clone(&b);
            async move {
                let chat = b
                    .get_chat(chat_id)
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                let tbl = lua_ctx.create_table()?;
                tbl.set("id", chat.id)?;
                tbl.set("name", chat.name)?;
                tbl.set("type", chat.chat_type)?;
                Ok(tbl)
            }
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("get_chat", get_chat_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.set_interval(seconds, callback)
    let timer_hub_clone = Arc::clone(&timer_hub);
    let set_interval_fn = lua
        .create_function(move |lua_ctx, (seconds, callback): (f64, Function)| {
            let key = lua_ctx.create_registry_value(callback)?;
            let duration = std::time::Duration::from_secs_f64(seconds.max(0.1));
            let id = timer_hub_clone.add_timer(key, duration, true);
            Ok(id)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("set_interval", set_interval_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.set_timeout(seconds, callback)
    let timer_hub_clone = Arc::clone(&timer_hub);
    let set_timeout_fn = lua
        .create_function(move |lua_ctx, (seconds, callback): (f64, Function)| {
            let key = lua_ctx.create_registry_value(callback)?;
            let duration = std::time::Duration::from_secs_f64(seconds.max(0.01));
            let id = timer_hub_clone.add_timer(key, duration, false);
            Ok(id)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("set_timeout", set_timeout_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.clear_timer(timer_id)
    let timer_hub_clone = Arc::clone(&timer_hub);
    let clear_timer_fn = lua
        .create_function(move |_, id: u64| {
            let cleared = timer_hub_clone.clear_timer(id);
            Ok(cleared)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("clear_timer", clear_timer_fn.clone())
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("clear_interval", clear_timer_fn.clone())
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("clear_timeout", clear_timer_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.sleep(seconds)
    let sleep_fn = lua
        .create_async_function(|_, secs: f64| async move {
            tokio::time::sleep(std::time::Duration::from_secs_f64(secs.max(0.0))).await;
            Ok(())
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("sleep", sleep_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.log table
    let log_table = lua.create_table().map_err(ScriptError::LuaError)?;

    let log_info = lua
        .create_function(move |_, (a1, a2): (Value, Option<Value>)| {
            let msg = extract_log_msg(a1, a2)?;
            tracing::info!(target: "lua", "[LUA] {msg}");
            Ok(())
        })
        .map_err(ScriptError::LuaError)?;
    let log_warn = lua
        .create_function(move |_, (a1, a2): (Value, Option<Value>)| {
            let msg = extract_log_msg(a1, a2)?;
            tracing::warn!(target: "lua", "[LUA] {msg}");
            Ok(())
        })
        .map_err(ScriptError::LuaError)?;
    let log_error = lua
        .create_function(move |_, (a1, a2): (Value, Option<Value>)| {
            let msg = extract_log_msg(a1, a2)?;
            tracing::error!(target: "lua", "[LUA] {msg}");
            Ok(())
        })
        .map_err(ScriptError::LuaError)?;
    let log_debug = lua
        .create_function(move |_, (a1, a2): (Value, Option<Value>)| {
            let msg = extract_log_msg(a1, a2)?;
            tracing::debug!(target: "lua", "[LUA] {msg}");
            Ok(())
        })
        .map_err(ScriptError::LuaError)?;

    log_table
        .set("info", log_info)
        .map_err(ScriptError::LuaError)?;
    log_table
        .set("warn", log_warn)
        .map_err(ScriptError::LuaError)?;
    log_table
        .set("error", log_error)
        .map_err(ScriptError::LuaError)?;
    log_table
        .set("debug", log_debug)
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("log", log_table)
        .map_err(ScriptError::LuaError)?;

    // ox.select(prompt, options_table, [default]) OR ox.select { prompt = ..., options = ..., default = ... }
    let console_clone = Arc::clone(&console);
    let select_fn = lua
        .create_function(
            move |_, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
                let (prompt, options_val, default) = parse_select_args(arg1, arg2, arg3)?;
                let (labels, values) = parse_select_options(&options_val)?;

                let default_label = default.as_ref().and_then(|def| {
                    values
                        .iter()
                        .position(|v| v.eq_ignore_ascii_case(def))
                        .or_else(|| labels.iter().position(|l| l.eq_ignore_ascii_case(def)))
                        .map(|idx| labels[idx].clone())
                });

                let selected_label = console_clone
                    .ask_select(&prompt, labels.clone(), default_label.as_deref())
                    .map_err(mlua::Error::RuntimeError)?;

                let idx = labels
                    .iter()
                    .position(|l| l == &selected_label)
                    .unwrap_or(0);
                Ok(values[idx].clone())
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("select", select_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.confirm(prompt, [default]) OR ox.confirm { prompt = ..., default = ... }
    let console_clone = Arc::clone(&console);
    let confirm_fn = lua
        .create_function(move |_, (arg1, arg2): (Value, Option<bool>)| {
            let (prompt, default) = parse_confirm_args(arg1, arg2)?;
            console_clone
                .ask_confirm(&prompt, default)
                .map_err(mlua::Error::RuntimeError)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("confirm", confirm_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.input(prompt, [default]) OR ox.input { prompt = ..., default = ... }
    let console_clone = Arc::clone(&console);
    let input_fn = lua
        .create_function(move |lua, (arg1, second_arg): (Value, Option<Value>)| {
            let (prompt, opt_arg) = match arg1 {
                Value::Table(ref t) if t.contains_key("prompt")? => {
                    let p: String = t.get("prompt")?;
                    let def: Option<String> = t.get("default").ok();
                    let def_val = match def {
                        Some(s) => Some(Value::String(lua.create_string(&s)?)),
                        None => None,
                    };
                    (p, def_val)
                }
                Value::String(s) => (s.to_str()?.to_string(), second_arg),
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "input requires prompt string or table with 'prompt'".into(),
                    ));
                }
            };

            let default_str = match opt_arg {
                Some(Value::String(s)) => Some(
                    s.to_str()
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?
                        .to_string(),
                ),
                Some(Value::Integer(i)) => Some(i.to_string()),
                Some(Value::Number(n)) => Some(n.to_string()),
                _ => None,
            };

            console_clone
                .ask_input(&prompt, default_str.as_deref())
                .map_err(mlua::Error::RuntimeError)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("input", input_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.file(prompt, [default_or_options]) OR ox.file { ... }
    let console_clone = Arc::clone(&console);
    let file_fn = lua
        .create_function(move |_, (arg1, arg2): (Value, Option<Value>)| {
            let (prompt, default, must_exist, extensions) = parse_file_args(arg1, arg2)?;
            console_clone
                .ask_file(&prompt, default.as_deref(), must_exist, extensions)
                .map_err(mlua::Error::RuntimeError)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("file", file_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.stop()
    let stop_fn = create_stop_function(lua, stop_tx).map_err(ScriptError::LuaError)?;
    ox_table
        .set("stop", stop_fn)
        .map_err(ScriptError::LuaError)?;

    // ox.on_message(filters_or_func, optional_func)
    let register_handler_fn = lua
        .create_function(move |lua_ctx, (arg1, arg2): (Value, Option<Function>)| {
            let (filter, func) = match (arg1, arg2) {
                (Value::Table(t), Some(f)) => {
                    let parsed_filter = parse_message_filter(&t)?;
                    (Some(parsed_filter), f)
                }
                (Value::Function(f), _) => (None, f),
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "Invalid arguments for ox.on_message".into(),
                    ));
                }
            };

            let key = lua_ctx.create_registry_value(func)?;
            handlers
                .try_lock()
                .map_err(|_| {
                    mlua::Error::RuntimeError(
                        "Cannot register a message handler while handlers are running".into(),
                    )
                })?
                .push(RegisteredHandler {
                    callback_key: Arc::new(key),
                    filter,
                });
            Ok(())
        })
        .map_err(ScriptError::LuaError)?;

    ox_table
        .set("on_message", register_handler_fn)
        .map_err(ScriptError::LuaError)?;

    // Register FSM dialog flow constructor
    crate::infrastructure::lua::flow::register_flow_api(lua, &ox_table)
        .map_err(ScriptError::LuaError)?;

    let globals = lua.globals();
    globals.set("ox", ox_table).map_err(ScriptError::LuaError)?;

    Ok(())
}

/// Helper to check whether a Lua value represents an event table.
pub fn is_event_table(val: &Value) -> bool {
    if let Value::Table(t) = val {
        t.contains_key("incoming").unwrap_or(false) && t.contains_key("chat_id").unwrap_or(false)
    } else {
        false
    }
}

/// Helper to shift Lua arguments when invoked with colon notation `event:method(...)`.
pub fn shift_event_args(
    a1: Value,
    a2: Option<Value>,
    a3: Option<Value>,
) -> (Value, Option<Value>, Option<Value>) {
    if is_event_table(&a1) {
        (a2.unwrap_or(Value::Nil), a3, None)
    } else {
        (a1, a2, a3)
    }
}

/// Helper to convert optional Lua number/integer to f64.
pub fn value_to_f64(val: Option<Value>) -> Option<f64> {
    match val {
        Some(Value::Number(n)) => Some(n),
        Some(Value::Integer(i)) => Some(i as f64),
        _ => None,
    }
}

/// Constructs the Lua event table and binds helper methods.
#[allow(clippy::too_many_arguments)]
pub fn create_event_table(
    lua: &Lua,
    backend: Arc<dyn TelegramBackend>,
    message_id: i32,
    text: &str,
    chat_id: i64,
    sender_id: i64,
    incoming: bool,
    outgoing: bool,
    chat_type: ChatType,
    markup: &MessageMarkup,
    match_result: &FilterMatchResult,
) -> Result<Table, OxideError> {
    let event_table = lua.create_table().map_err(ScriptError::LuaError)?;

    event_table
        .set("id", message_id)
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("message_id", message_id)
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("text", text)
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("chat_id", chat_id)
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("sender_id", sender_id)
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("incoming", incoming)
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("outgoing", outgoing)
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("is_private", chat_type == ChatType::Private)
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("is_group", chat_type == ChatType::Group)
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("is_channel", chat_type == ChatType::Channel)
        .map_err(ScriptError::LuaError)?;

    // Regex matches and named captures
    let matches_table = lua.create_table().map_err(ScriptError::LuaError)?;
    for (i, m) in match_result.matches.iter().enumerate() {
        matches_table
            .raw_set(i + 1, m.clone())
            .map_err(ScriptError::LuaError)?;
    }
    for (k, v) in &match_result.captures {
        matches_table
            .raw_set(k.as_str(), v.clone())
            .map_err(ScriptError::LuaError)?;
    }
    event_table
        .set("matches", matches_table.clone())
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("captures", matches_table)
        .map_err(ScriptError::LuaError)?;

    // Parsed inline/reply buttons
    let buttons_table = markup_to_lua_table(lua, markup).map_err(ScriptError::LuaError)?;
    event_table
        .set("buttons", buttons_table)
        .map_err(ScriptError::LuaError)?;

    // event.reply(reply_text, [options_or_delay]) OR event:reply { text = ..., delay = ... }
    let b = Arc::clone(&backend);
    let reply_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (arg1, opt_val, _) = shift_event_args(a1, a2, a3);
                    let (reply_text, opts) = if let Value::Table(ref t) = arg1 {
                        if t.contains_key("text")? || t.contains_key("message")? {
                            let text: String = t
                                .get("text")
                                .or_else(|_| t.get("message"))
                                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                            let delay: Option<f64> = t.get("delay").ok();
                            let parse_mode: Option<String> = t.get("parse_mode").ok();
                            (text, MessageOptions { delay, parse_mode })
                        } else {
                            return Err(mlua::Error::RuntimeError(
                                "reply named table requires 'text'".into(),
                            ));
                        }
                    } else {
                        let text = match arg1 {
                            Value::String(s) => s.to_str()?.to_string(),
                            Value::Integer(i) => i.to_string(),
                            Value::Number(n) => n.to_string(),
                            _ => {
                                return Err(mlua::Error::RuntimeError(
                                    "reply expects text message or table".into(),
                                ));
                            }
                        };
                        let opts = parse_message_options(opt_val)?;
                        (text, opts)
                    };

                    b.send_message(
                        chat_id,
                        &reply_text,
                        Some(message_id),
                        opts.parse_mode.as_deref(),
                        opts.delay,
                    )
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;

                    let clean = reply_text.replace(['\r', '\n'], " ");
                    let snippet = if clean.chars().count() > 40 {
                        let s: String = clean.chars().take(40).collect();
                        format!("{s}...")
                    } else {
                        clean
                    };
                    tracing::info!(target: "oxidegram", "[REPLY] [{chat_id}] \"{snippet}\"");
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("reply", reply_fn)
        .map_err(ScriptError::LuaError)?;

    // event.edit(new_text, [options_or_delay]) OR event:edit { text = ..., delay = ... }
    let b = Arc::clone(&backend);
    let edit_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (arg1, opt_val, _) = shift_event_args(a1, a2, a3);
                    let (new_text, opts) = if let Value::Table(ref t) = arg1 {
                        if t.contains_key("text")? || t.contains_key("message")? {
                            let text: String = t
                                .get("text")
                                .or_else(|_| t.get("message"))
                                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                            let delay: Option<f64> = t.get("delay").ok();
                            let parse_mode: Option<String> = t.get("parse_mode").ok();
                            (text, MessageOptions { delay, parse_mode })
                        } else {
                            return Err(mlua::Error::RuntimeError(
                                "edit named table requires 'text'".into(),
                            ));
                        }
                    } else {
                        let text = match arg1 {
                            Value::String(s) => s.to_str()?.to_string(),
                            Value::Integer(i) => i.to_string(),
                            Value::Number(n) => n.to_string(),
                            _ => {
                                return Err(mlua::Error::RuntimeError(
                                    "edit expects new text as first argument".into(),
                                ));
                            }
                        };
                        let opts = parse_message_options(opt_val)?;
                        (text, opts)
                    };

                    b.edit_message(
                        chat_id,
                        message_id,
                        &new_text,
                        opts.parse_mode.as_deref(),
                        opts.delay,
                    )
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("edit", edit_fn)
        .map_err(ScriptError::LuaError)?;

    // event.delete([delay]) OR event:delete { delay = ... }
    let b = Arc::clone(&backend);
    let delete_fn = lua
        .create_async_function(move |_, (a1, a2): (Option<Value>, Option<Value>)| {
            let b = Arc::clone(&b);
            async move {
                let delay = if a1.as_ref().map(is_event_table).unwrap_or(false) {
                    if let Some(Value::Table(ref t)) = a2 {
                        t.get::<Option<f64>>("delay").unwrap_or(None)
                    } else {
                        value_to_f64(a2)
                    }
                } else if let Some(Value::Table(ref t)) = a1 {
                    t.get::<Option<f64>>("delay").unwrap_or(None)
                } else {
                    value_to_f64(a1)
                };

                b.delete_messages(chat_id, &[message_id], delay)
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            }
        })
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("delete", delete_fn)
        .map_err(ScriptError::LuaError)?;

    // event.react(emoji, [delay]) OR event:react { emoji = ..., delay = ... }
    let b = Arc::clone(&backend);
    let react_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (arg1, delay_val, _) = shift_event_args(a1, a2, a3);
                    let (emoji, delay) = if let Value::Table(ref t) = arg1 {
                        let e: String = t
                            .get("reaction")
                            .or_else(|_| t.get("emoji"))
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        let d: Option<f64> = t.get("delay").ok();
                        (e, d)
                    } else {
                        let e = match arg1 {
                            Value::String(s) => s.to_str()?.to_string(),
                            _ => {
                                return Err(mlua::Error::RuntimeError(
                                    "react expects emoji string or table".into(),
                                ));
                            }
                        };
                        (e, value_to_f64(delay_val))
                    };

                    b.send_reaction(chat_id, message_id, &emoji, delay)
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("react", react_fn)
        .map_err(ScriptError::LuaError)?;

    // event.pin([delay]) OR event:pin { delay = ... }
    let b = Arc::clone(&backend);
    let pin_fn = lua
        .create_async_function(move |_, (a1, a2): (Option<Value>, Option<Value>)| {
            let b = Arc::clone(&b);
            async move {
                let delay = if a1.as_ref().map(is_event_table).unwrap_or(false) {
                    if let Some(Value::Table(ref t)) = a2 {
                        t.get::<Option<f64>>("delay").unwrap_or(None)
                    } else {
                        value_to_f64(a2)
                    }
                } else if let Some(Value::Table(ref t)) = a1 {
                    t.get::<Option<f64>>("delay").unwrap_or(None)
                } else {
                    value_to_f64(a1)
                };

                b.pin_message(chat_id, message_id, false, delay)
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            }
        })
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("pin", pin_fn)
        .map_err(ScriptError::LuaError)?;

    // event.unpin() OR event:unpin()
    let b = Arc::clone(&backend);
    let unpin_fn = lua
        .create_async_function(move |_, ()| {
            let b = Arc::clone(&b);
            async move {
                b.unpin_message(chat_id, message_id)
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            }
        })
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("unpin", unpin_fn)
        .map_err(ScriptError::LuaError)?;

    // event.click(query_or_index, [delay]) / event.click_button
    let b = Arc::clone(&backend);
    let markup_click = markup.clone();
    let click_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                let markup = markup_click.clone();
                async move {
                    let (arg1, delay_val, _) = shift_event_args(a1, a2, a3);
                    let (query_val, explicit_data, delay) = if let Value::Table(ref t) = arg1 {
                        let explicit_d: Option<String> = t.get("data").ok();
                        let q: Value = t
                            .get("query")
                            .or_else(|_| t.get("text"))
                            .or_else(|_| t.get("index"))
                            .or_else(|_| t.get("data"))
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        let d: Option<f64> = t.get("delay").ok();
                        (q, explicit_d, d)
                    } else {
                        (arg1, None, value_to_f64(delay_val))
                    };

                    // 1. If explicit callback data was provided:
                    if let Some(ref data_str) = explicit_data {
                        tracing::info!(target: "oxidegram", "[ACT] Sending inline callback data directly: \"{}\"", data_str);
                        let ans = b
                            .click_button(chat_id, message_id, data_str.as_bytes(), None, delay)
                            .await
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        return Ok(ans.message.unwrap_or_default());
                    }

                    let btn = match &query_val {
                        Value::Integer(i) if *i >= 1 => markup.flat_button_at((*i - 1) as usize),
                        Value::Number(n) if *n >= 1.0 => markup.flat_button_at((*n as usize) - 1),
                        Value::String(s) => {
                            let query_str = s
                                .to_str()
                                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                            markup.find_button(&query_str).map(|(_, _, b)| b)
                        }
                        _ => {
                            return Err(mlua::Error::RuntimeError(
                                "click expects button text, callback data, or 1-based index".into(),
                            ));
                        }
                    };

                    if let Some(button) = btn {
                        tracing::info!(target: "oxidegram", "[ACT] Clicked button: \"{}\"", button.text);
                        match &button.kind {
                            ButtonKind::Callback(data) => {
                                let ans = b
                                    .click_button(
                                        chat_id,
                                        message_id,
                                        data,
                                        Some(&button.text),
                                        delay,
                                    )
                                    .await
                                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                                Ok(ans.message.unwrap_or_default())
                            }
                            ButtonKind::Url(url) => Ok(url.clone()),
                            ButtonKind::Text => {
                                b.send_message(chat_id, &button.text, None, None, delay)
                                    .await
                                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                                Ok(button.text.clone())
                            }
                            _ => Ok(String::new()),
                        }
                    } else if let Value::String(s) = query_val {
                        let text = s
                            .to_str()
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?
                            .to_string();

                        if text.starts_with('{')
                            || text.starts_with("cb:")
                            || text.contains("\"com\"")
                            || text.contains("\"data\"")
                        {
                            tracing::info!(target: "oxidegram", "[ACT] Sending inline callback data directly: \"{}\"", text);
                            let ans = b
                                .click_button(chat_id, message_id, text.as_bytes(), None, delay)
                                .await
                                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                            return Ok(ans.message.unwrap_or_default());
                        }

                        tracing::info!(target: "oxidegram", "[ACT] Pressed reply button: \"{}\"", text);
                        b.send_message(chat_id, &text, None, None, delay)
                            .await
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(text)
                    } else {
                        Err(mlua::Error::RuntimeError(
                            "Button not found on message".into(),
                        ))
                    }
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("click", click_fn.clone())
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("click_button", click_fn)
        .map_err(ScriptError::LuaError)?;

    // event.reply_sticker(target, [sub_or_delay], [delay]) OR event:reply_sticker { ... }
    let b = Arc::clone(&backend);
    let reply_sticker_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3, a4): (Value, Option<Value>, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (arg1, arg2, arg3) = if is_event_table(&a1) {
                        (a2.unwrap_or(Value::Nil), a3, a4)
                    } else {
                        (a1, a2, a3)
                    };
                    let (target, delay) =
                        crate::infrastructure::lua::stickers::parse_reply_sticker_args(
                            arg1, arg2, arg3,
                        )?;
                    b.send_sticker(chat_id, &target, Some(message_id), delay)
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("reply_sticker", reply_sticker_fn)
        .map_err(ScriptError::LuaError)?;

    Ok(event_table)
}
