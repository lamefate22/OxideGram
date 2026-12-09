//! Registration and bindings for the global `ox.*` Lua API table.

use crate::application::automation::BotConsole;
use crate::domain::automation::MessageFilter;
use crate::errors::ScriptError;
use crate::infrastructure::lua::backend::TelegramBackend;
use crate::infrastructure::lua::filters::parse_message_filter;
use mlua::{Function, Lua, RegistryKey, Table, Value};
use std::sync::Arc;
use tokio::sync::{Mutex, watch};

// Focused submodule re-exports preserving compatibility for callers and tests.
#[cfg(test)]
pub use crate::infrastructure::lua::args::parse_message_options;
pub use crate::infrastructure::lua::args::{
    extract_log_msg, parse_confirm_args, parse_media_send_args, parse_select_args,
    parse_select_options,
};
pub use crate::infrastructure::lua::event_api::create_event_table;
pub use crate::infrastructure::lua::timers::{TimerHub, create_stop_function};
pub use crate::infrastructure::lua::transport::resolve_peer_ref;

use crate::infrastructure::lua::args::{
    parse_click_button_args, parse_delete_message_args, parse_edit_message_args, parse_file_args,
    parse_forward_args, parse_pin_args, parse_react_args, parse_send_message_args,
};

/// Registered message handler containing callback key and optional shared filter.
#[derive(Clone)]
pub struct RegisteredHandler {
    pub callback_key: Arc<RegistryKey>,
    pub filter: Option<Arc<MessageFilter>>,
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

    crate::infrastructure::lua::stdlib::register_stdlib(lua, Some(&ox_table))
        .map_err(ScriptError::LuaError)?;
    crate::infrastructure::lua::stdlib::register_random_helpers(lua, &ox_table)
        .map_err(ScriptError::LuaError)?;
    crate::infrastructure::lua::storage::register_storage_api(lua, &ox_table, storage)
        .map_err(ScriptError::LuaError)?;

    register_messaging_api(lua, &ox_table, &backend)?;
    register_media_and_sticker_api(lua, &ox_table, &backend)?;
    register_runtime_and_console_api(
        lua, &ox_table, &backend, handlers, console, stop_tx, timer_hub,
    )?;

    crate::infrastructure::lua::flow::register_flow_api(lua, &ox_table)
        .map_err(ScriptError::LuaError)?;

    lua.globals()
        .set("ox", ox_table)
        .map_err(ScriptError::LuaError)?;

    Ok(())
}

fn register_messaging_api(
    lua: &Lua,
    ox_table: &Table,
    backend: &Arc<dyn TelegramBackend>,
) -> Result<(), ScriptError> {
    let b = Arc::clone(backend);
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

    let b = Arc::clone(backend);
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

    let b = Arc::clone(backend);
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

    let b = Arc::clone(backend);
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

    let b = Arc::clone(backend);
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

    let b = Arc::clone(backend);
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

    let b = Arc::clone(backend);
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

    let b = Arc::clone(backend);
    let fwd_fn = lua
        .create_async_function(
            move |_,
                  (arg1, arg2, arg3, arg4): (
                Value,
                Option<Value>,
                Option<Value>,
                Option<Value>,
            )| {
                let b = Arc::clone(&b);
                async move {
                    let (to_chat_id, from_chat_id, message_id, delay) =
                        parse_forward_args(arg1, arg2, arg3, arg4)?;
                    b.forward_messages(to_chat_id, from_chat_id, &[message_id], delay)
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

    let b = Arc::clone(backend);
    let typing_fn = lua
        .create_async_function(move |_, (chat_id, action): (i64, Option<String>)| {
            let b = Arc::clone(&b);
            async move {
                b.send_typing(chat_id, action.as_deref())
                    .await
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            }
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("send_typing", typing_fn)
        .map_err(ScriptError::LuaError)?;

    Ok(())
}

fn register_media_and_sticker_api(
    lua: &Lua,
    ox_table: &Table,
    backend: &Arc<dyn TelegramBackend>,
) -> Result<(), ScriptError> {
    for (lua_fn_name, media_type) in [
        ("send_image", "image"),
        ("send_document", "document"),
        ("send_audio", "audio"),
        ("send_voice", "voice"),
    ] {
        let b = Arc::clone(backend);
        let send_fn = lua
            .create_async_function(
                move |_, (a1, a2, a3, a4): (Value, Option<Value>, Option<Value>, Option<Value>)| {
                    let b = Arc::clone(&b);
                    async move {
                        let (chat_id, path, caption, opts) =
                            parse_media_send_args(lua_fn_name, a1, a2, a3, a4)?;
                        b.send_media(
                            chat_id,
                            media_type,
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
            .set(lua_fn_name, send_fn)
            .map_err(ScriptError::LuaError)?;
    }

    let b = Arc::clone(backend);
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

    Ok(())
}

fn register_runtime_and_console_api(
    lua: &Lua,
    ox_table: &Table,
    backend: &Arc<dyn TelegramBackend>,
    handlers: Arc<Mutex<Vec<RegisteredHandler>>>,
    console: Arc<dyn BotConsole>,
    stop_tx: watch::Sender<bool>,
    timer_hub: Arc<TimerHub>,
) -> Result<(), ScriptError> {
    let b = Arc::clone(backend);
    let is_sim_fn = lua
        .create_function(move |_, ()| Ok(b.is_simulator()))
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("is_simulator", is_sim_fn)
        .map_err(ScriptError::LuaError)?;

    let b = Arc::clone(backend);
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

    let b = Arc::clone(backend);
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

    for (fn_name, min_secs, is_interval) in [
        ("set_interval", 0.1_f64, true),
        ("set_timeout", 0.01_f64, false),
    ] {
        let th = Arc::clone(&timer_hub);
        let timer_fn = lua
            .create_function(move |lua_ctx, (seconds, callback): (f64, Function)| {
                let key = lua_ctx.create_registry_value(callback)?;
                let duration = std::time::Duration::from_secs_f64(seconds.max(min_secs));
                Ok(th.add_timer(key, duration, is_interval))
            })
            .map_err(ScriptError::LuaError)?;
        ox_table
            .set(fn_name, timer_fn)
            .map_err(ScriptError::LuaError)?;
    }

    let th = Arc::clone(&timer_hub);
    let clear_timer_fn = lua
        .create_function(move |_, id: u64| Ok(th.clear_timer(id)))
        .map_err(ScriptError::LuaError)?;
    for name in ["clear_timer", "clear_interval", "clear_timeout"] {
        ox_table
            .set(name, clear_timer_fn.clone())
            .map_err(ScriptError::LuaError)?;
    }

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
    for level in ["info", "warn", "error", "debug"] {
        let log_fn = lua
            .create_function(move |_, (a1, a2): (Value, Option<Value>)| {
                let msg = extract_log_msg(a1, a2)?;
                match level {
                    "info" => tracing::info!(target: "lua", "[LUA] {msg}"),
                    "warn" => tracing::warn!(target: "lua", "[LUA] {msg}"),
                    "error" => tracing::error!(target: "lua", "[LUA] {msg}"),
                    _ => tracing::debug!(target: "lua", "[LUA] {msg}"),
                }
                Ok(())
            })
            .map_err(ScriptError::LuaError)?;
        log_table
            .set(level, log_fn)
            .map_err(ScriptError::LuaError)?;
    }
    ox_table
        .set("log", log_table)
        .map_err(ScriptError::LuaError)?;

    // Console interaction helpers
    let c = Arc::clone(&console);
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
                let selected_label = c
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

    let c = Arc::clone(&console);
    let confirm_fn = lua
        .create_function(move |_, (arg1, arg2): (Value, Option<bool>)| {
            let (prompt, default) = parse_confirm_args(arg1, arg2)?;
            c.ask_confirm(&prompt, default)
                .map_err(mlua::Error::RuntimeError)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("confirm", confirm_fn)
        .map_err(ScriptError::LuaError)?;

    let c = Arc::clone(&console);
    let input_fn = lua
        .create_function(move |lua_ctx, (arg1, second_arg): (Value, Option<Value>)| {
            let (prompt, opt_arg) = match arg1 {
                Value::Table(ref t) if t.contains_key("prompt")? => {
                    let p: String = t.get("prompt")?;
                    let def: Option<String> = t.get("default")?;
                    let def_val = match def {
                        Some(s) => Some(Value::String(lua_ctx.create_string(&s)?)),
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
                Some(Value::String(s)) => Some(s.to_str()?.to_string()),
                Some(Value::Integer(i)) => Some(i.to_string()),
                Some(Value::Number(n)) => Some(n.to_string()),
                _ => None,
            };
            c.ask_input(&prompt, default_str.as_deref())
                .map_err(mlua::Error::RuntimeError)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("input", input_fn)
        .map_err(ScriptError::LuaError)?;

    let c = Arc::clone(&console);
    let file_fn = lua
        .create_function(move |_, (arg1, arg2): (Value, Option<Value>)| {
            let (prompt, default, must_exist, extensions) = parse_file_args(arg1, arg2)?;
            c.ask_file(&prompt, default.as_deref(), must_exist, extensions)
                .map_err(mlua::Error::RuntimeError)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("file", file_fn)
        .map_err(ScriptError::LuaError)?;

    let stop_fn = create_stop_function(lua, stop_tx).map_err(ScriptError::LuaError)?;
    ox_table
        .set("stop", stop_fn)
        .map_err(ScriptError::LuaError)?;

    let register_handler_fn = lua
        .create_function(move |lua_ctx, (arg1, arg2): (Value, Option<Function>)| {
            let (filter, func) = match (arg1, arg2) {
                (Value::Table(t), Some(f)) => (Some(parse_message_filter(&t)?), f),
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
                    filter: filter.map(Arc::new),
                });
            Ok(())
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("on_message", register_handler_fn)
        .map_err(ScriptError::LuaError)?;

    Ok(())
}
