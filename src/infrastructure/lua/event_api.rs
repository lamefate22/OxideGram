//! Event context table builder and method bindings (`event:reply`, `event:click`, etc.).

use crate::domain::automation::{ButtonKind, ChatType, FilterMatchResult, MessageMarkup};
use crate::errors::{OxideError, ScriptError};
use crate::infrastructure::lua::args::{
    extract_optional_delay, is_event_table, parse_delay_val, parse_event_text_and_options,
    shift_event_args, table_delay, value_to_f64,
};
use crate::infrastructure::lua::backend::TelegramBackend;
use crate::infrastructure::lua::buttons::markup_to_lua_table;
use crate::infrastructure::lua::stickers::parse_reply_sticker_args;
use mlua::{Lua, Table, Value};
use std::sync::Arc;

/// Constructs the Lua `event` table and attaches helper methods.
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

    let buttons_table = markup_to_lua_table(lua, markup).map_err(ScriptError::LuaError)?;
    event_table
        .set("buttons", buttons_table)
        .map_err(ScriptError::LuaError)?;

    bind_reply_and_edit(lua, &event_table, &backend, chat_id, message_id)?;
    bind_delete_pin_unpin_react(lua, &event_table, &backend, chat_id, message_id)?;
    bind_click_and_sticker(lua, &event_table, &backend, chat_id, message_id, markup)?;

    Ok(event_table)
}

fn bind_reply_and_edit(
    lua: &Lua,
    event_table: &Table,
    backend: &Arc<dyn TelegramBackend>,
    chat_id: i64,
    message_id: i32,
) -> Result<(), OxideError> {
    let b = Arc::clone(backend);
    let reply_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (arg1, opt_val, _) = shift_event_args(a1, a2, a3);
                    let (reply_text, opts) = parse_event_text_and_options("reply", arg1, opt_val)?;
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

    let b = Arc::clone(backend);
    let edit_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (arg1, opt_val, _) = shift_event_args(a1, a2, a3);
                    let (new_text, opts) = parse_event_text_and_options("edit", arg1, opt_val)?;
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

    Ok(())
}

fn bind_delete_pin_unpin_react(
    lua: &Lua,
    event_table: &Table,
    backend: &Arc<dyn TelegramBackend>,
    chat_id: i64,
    message_id: i32,
) -> Result<(), OxideError> {
    let b = Arc::clone(backend);
    let delete_fn = lua
        .create_async_function(move |_, (a1, a2): (Option<Value>, Option<Value>)| {
            let b = Arc::clone(&b);
            async move {
                let delay = if a1.as_ref().is_some_and(is_event_table) {
                    extract_optional_delay(a2)?
                } else {
                    extract_optional_delay(a1)?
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

    let b = Arc::clone(backend);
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
                        let d = table_delay(t)?;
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
                        (e, value_to_f64(delay_val)?)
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

    let b = Arc::clone(backend);
    let pin_fn = lua
        .create_async_function(move |_, (a1, a2): (Option<Value>, Option<Value>)| {
            let b = Arc::clone(&b);
            async move {
                let delay = if a1.as_ref().is_some_and(is_event_table) {
                    extract_optional_delay(a2)?
                } else {
                    extract_optional_delay(a1)?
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

    let b = Arc::clone(backend);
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

    Ok(())
}

fn bind_click_and_sticker(
    lua: &Lua,
    event_table: &Table,
    backend: &Arc<dyn TelegramBackend>,
    chat_id: i64,
    message_id: i32,
    markup: &MessageMarkup,
) -> Result<(), OxideError> {
    let b = Arc::clone(backend);
    let markup_click = markup.clone();
    let click_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                let markup = markup_click.clone();
                async move {
                    let (arg1, delay_val, _) = shift_event_args(a1, a2, a3);
                    let (query_val, explicit_data, delay) = if let Value::Table(ref t) = arg1 {
                        let explicit_d: Option<String> = t.get("data")?;
                        let q: Value = t
                            .get("query")
                            .or_else(|_| t.get("text"))
                            .or_else(|_| t.get("index"))
                            .or_else(|_| t.get("data"))
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        let delay = table_delay(t)?;
                        (q, explicit_d, delay)
                    } else {
                        (arg1, None, value_to_f64(delay_val)?)
                    };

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
                            let query_str = s.to_str()?;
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
                        let text = s.to_str()?.to_string();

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

    let b = Arc::clone(backend);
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
                    let (target, delay) = parse_reply_sticker_args(arg1, arg2, arg3)?;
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

    let markup_has = markup.clone();
    let has_button_fn = lua
        .create_function(move |_, (a1, a2): (Value, Option<Value>)| {
            let (query_val, _, _) = shift_event_args(a1, a2, None);
            let query = match query_val {
                Value::String(s) => s.to_str()?.to_string(),
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "has_button expects query string".into(),
                    ));
                }
            };
            Ok(markup_has.find_button(&query).is_some())
        })
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("has_button", has_button_fn)
        .map_err(ScriptError::LuaError)?;

    let b = Arc::clone(backend);
    let typing_fn = lua
        .create_async_function(
            move |_, (a1, a2, a3): (Value, Option<Value>, Option<Value>)| {
                let b = Arc::clone(&b);
                async move {
                    let (arg1, arg2, _) = shift_event_args(a1, a2, a3);
                    let (delay_opt, action): (Option<f64>, Option<String>) = match arg1 {
                        Value::Nil => (None, None),
                        Value::String(s) => {
                            let act = s.to_str()?.to_string();
                            let d = match arg2 {
                                Some(v) => parse_delay_val(&v)?,
                                None => None,
                            };
                            (d, Some(act))
                        }
                        Value::Table(ref t)
                            if t.contains_key("action")? || t.contains_key("delay")? =>
                        {
                            let act: Option<String> = t.get("action")?;
                            let d = table_delay(t)?;
                            (d, act)
                        }
                        other => {
                            let d = parse_delay_val(&other)?;
                            let act = match arg2 {
                                Some(Value::String(s)) => Some(s.to_str()?.to_string()),
                                _ => None,
                            };
                            (d, act)
                        }
                    };
                    b.send_typing(chat_id, action.as_deref())
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    if let Some(secs) = delay_opt
                        && secs > 0.0
                    {
                        tokio::time::sleep(std::time::Duration::from_secs_f64(secs)).await;
                    }
                    Ok(())
                }
            },
        )
        .map_err(ScriptError::LuaError)?;
    event_table
        .set("typing", typing_fn)
        .map_err(ScriptError::LuaError)?;

    Ok(())
}
