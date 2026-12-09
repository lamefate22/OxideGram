//! Unified, DRY parsers for positional and named-table Lua arguments.

use mlua::{Table, Value};
use rand::RngExt;

/// Options parsed from an optional Lua delay/table argument.
pub struct MessageOptions {
    pub delay: Option<f64>,
    pub parse_mode: Option<String>,
}

/// Return type for `parse_file_args`.
pub type FileArgs = (String, Option<String>, bool, Option<Vec<String>>);

/// Extracts an integer chat ID from a Lua value (`Integer` or `Number`).
pub fn extract_i64(val: &Value, context: &str) -> Result<i64, mlua::Error> {
    match val {
        Value::Integer(i) => Ok(*i),
        Value::Number(n) => Ok(*n as i64),
        _ => Err(mlua::Error::RuntimeError(context.to_string())),
    }
}

/// Extracts an `i32` ID from an optional Lua value.
pub fn extract_i32_opt(val: Option<&Value>, context: &str) -> Result<i32, mlua::Error> {
    match val {
        Some(Value::Integer(i)) => Ok(*i as i32),
        Some(Value::Number(n)) => Ok(*n as i32),
        _ => Err(mlua::Error::RuntimeError(context.to_string())),
    }
}

/// Extracts a required string/number rendered as string from a Lua value.
pub fn extract_text_val(val: Option<&Value>, context: &str) -> Result<String, mlua::Error> {
    match val {
        Some(Value::String(s)) => Ok(s.to_str()?.to_string()),
        Some(Value::Integer(i)) => Ok(i.to_string()),
        Some(Value::Number(n)) => Ok(n.to_string()),
        _ => Err(mlua::Error::RuntimeError(context.to_string())),
    }
}

/// Extracts a `chat_id` field from a named options table (`chat_id`, `chat`, or optionally `to`).
pub fn table_chat_id(t: &Table, allow_to: bool, fn_name: &str) -> Result<i64, mlua::Error> {
    let mut res = t.get::<i64>("chat_id").or_else(|_| t.get::<i64>("chat"));
    if allow_to {
        res = res.or_else(|_| t.get::<i64>("to"));
    }
    res.map_err(|_| mlua::Error::RuntimeError(format!("{fn_name} table requires 'chat_id'")))
}

/// Extracts a `message_id` field from a named options table (`message_id` or `id`).
pub fn table_message_id(t: &Table, fn_name: &str) -> Result<i32, mlua::Error> {
    t.get::<i32>("message_id")
        .or_else(|_| t.get::<i32>("id"))
        .map_err(|_| mlua::Error::RuntimeError(format!("{fn_name} table requires 'message_id'")))
}

/// Converts an optional Lua number, integer, or `[min, max]` / `{ min, max }` table to `Option<f64>`.
pub fn parse_delay_val(val: &Value) -> Result<Option<f64>, mlua::Error> {
    match val {
        Value::Nil => Ok(None),
        Value::Number(n) => Ok(Some(*n)),
        Value::Integer(i) => Ok(Some(*i as f64)),
        Value::Table(t) => {
            let (min_v, max_v) = if let (Ok(a), Ok(b)) = (t.get::<f64>(1), t.get::<f64>(2)) {
                (a, b)
            } else if let (Ok(a), Ok(b)) = (t.get::<f64>("min"), t.get::<f64>("max")) {
                (a, b)
            } else {
                return Err(mlua::Error::RuntimeError(
                    "delay range table must contain {min, max} or {min = ..., max = ...}".into(),
                ));
            };
            let (low, high) = if min_v <= max_v {
                (min_v, max_v)
            } else {
                (max_v, min_v)
            };
            if (high - low).abs() < f64::EPSILON {
                Ok(Some(low))
            } else {
                Ok(Some(rand::rng().random_range(low..=high)))
            }
        }
        _ => Err(mlua::Error::RuntimeError(
            "delay must be a number or {min, max} range table".into(),
        )),
    }
}

/// Reads and evaluates an optional `delay` field from a Lua options table.
pub fn table_delay(t: &Table) -> Result<Option<f64>, mlua::Error> {
    if !t.contains_key("delay")? {
        return Ok(None);
    }
    let val: Value = t.get("delay")?;
    parse_delay_val(&val)
}

/// Converts an optional Lua number/integer/range value to `Option<f64>`.
pub fn value_to_f64(val: Option<Value>) -> Result<Option<f64>, mlua::Error> {
    match val {
        Some(v) => parse_delay_val(&v),
        None => Ok(None),
    }
}

/// Extracts text from a string, number, or picks a random entry from a string array (`{ "Hi", "Hey" }`).
pub fn pick_text_val(val: &Value, context: &str) -> Result<String, mlua::Error> {
    match val {
        Value::Table(t) => {
            let len = t.raw_len();
            if len == 0 {
                return Err(mlua::Error::RuntimeError(format!(
                    "{context} (text variant list cannot be empty)"
                )));
            }
            let idx = if len == 1 {
                1
            } else {
                rand::rng().random_range(1..=len)
            };
            let chosen: Value = t.raw_get(idx)?;
            extract_text_val(Some(&chosen), context)
        }
        other => extract_text_val(Some(other), context),
    }
}

/// Parses optional delay from either a table (`{ delay = ... }` or `{ min, max }`) or a numeric value.
pub fn extract_optional_delay(val: Option<Value>) -> Result<Option<f64>, mlua::Error> {
    match val {
        Some(Value::Table(ref t)) => {
            if t.contains_key("delay")? {
                table_delay(t)
            } else {
                parse_delay_val(&Value::Table(t.clone()))
            }
        }
        Some(other) => parse_delay_val(&other),
        None => Ok(None),
    }
}

/// Parses message options from either a number/range delay or a table (`{ delay = ..., parse_mode = "markdown" }`).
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
            let is_pure_range = !t.contains_key("delay")?
                && !t.contains_key("parse_mode")?
                && ((t.get::<f64>(1).is_ok() && t.get::<f64>(2).is_ok())
                    || (t.get::<f64>("min").is_ok() && t.get::<f64>("max").is_ok()));
            if is_pure_range {
                Ok(MessageOptions {
                    delay: parse_delay_val(&Value::Table(t))?,
                    parse_mode: None,
                })
            } else {
                Ok(MessageOptions {
                    delay: table_delay(&t)?,
                    parse_mode: t.get("parse_mode")?,
                })
            }
        }
        _ => Ok(MessageOptions {
            delay: None,
            parse_mode: None,
        }),
    }
}

/// Parses text + `MessageOptions` used identically by `event:reply` and `event:edit`.
pub fn parse_event_text_and_options(
    fn_name: &str,
    arg1: Value,
    opt_val: Option<Value>,
) -> Result<(String, MessageOptions), mlua::Error> {
    if let Value::Table(ref t) = arg1 {
        if t.contains_key("text")? || t.contains_key("message")? {
            let raw_text: Value = t.get("text").or_else(|_| t.get("message"))?;
            let text = pick_text_val(&raw_text, &format!("{fn_name} named table requires 'text'"))?;
            let delay = table_delay(t)?;
            let parse_mode: Option<String> = t.get("parse_mode")?;
            return Ok((text, MessageOptions { delay, parse_mode }));
        }
        return Err(mlua::Error::RuntimeError(format!(
            "{fn_name} named table requires 'text'"
        )));
    }
    let text = pick_text_val(
        &arg1,
        &format!("{fn_name} expects text string, variant array, or table"),
    )?;
    let opts = parse_message_options(opt_val)?;
    Ok((text, opts))
}

/// Parses `send_message` arguments (positional or named table).
pub fn parse_send_message_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
) -> Result<(i64, String, MessageOptions), mlua::Error> {
    if let Value::Table(tbl) = &arg1
        && (tbl.contains_key("text")? || tbl.contains_key("message")?)
    {
        let chat_id = table_chat_id(tbl, true, "send_message")?;
        let raw_text: Value = tbl.get("text").or_else(|_| tbl.get("message"))?;
        let text = pick_text_val(&raw_text, "send_message table requires 'text'")?;
        let delay = table_delay(tbl)?;
        let parse_mode: Option<String> = tbl.get("parse_mode")?;
        return Ok((chat_id, text, MessageOptions { delay, parse_mode }));
    }

    let chat_id = extract_i64(
        &arg1,
        "send_message expects chat_id (number) or table with named parameters",
    )?;
    let text = match arg2 {
        Some(ref v) => pick_text_val(
            v,
            "send_message expects text (string or variant list) as second parameter",
        )?,
        None => {
            return Err(mlua::Error::RuntimeError(
                "send_message expects text (string or variant list) as second parameter".into(),
            ));
        }
    };
    let opts = parse_message_options(arg3)?;
    Ok((chat_id, text, opts))
}

/// Parses `edit_message` arguments (positional or named table).
pub fn parse_edit_message_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
    arg4: Option<Value>,
) -> Result<(i64, i32, String, MessageOptions), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("text")? || t.contains_key("message")?)
    {
        let chat_id = table_chat_id(t, false, "edit_message")?;
        let message_id = table_message_id(t, "edit_message")?;
        let raw_text: Value = t.get("text").or_else(|_| t.get("message"))?;
        let text = pick_text_val(&raw_text, "edit_message table requires 'text'")?;
        let delay = table_delay(t)?;
        let parse_mode: Option<String> = t.get("parse_mode")?;
        return Ok((
            chat_id,
            message_id,
            text,
            MessageOptions { delay, parse_mode },
        ));
    }

    let chat_id = extract_i64(&arg1, "edit_message expects chat_id (number) or table")?;
    let message_id = extract_i32_opt(
        arg2.as_ref(),
        "edit_message expects message_id (number) as second parameter",
    )?;
    let text = match arg3 {
        Some(ref v) => pick_text_val(v, "edit_message expects new text as third parameter")?,
        None => {
            return Err(mlua::Error::RuntimeError(
                "edit_message expects new text as third parameter".into(),
            ));
        }
    };
    let opts = parse_message_options(arg4)?;
    Ok((chat_id, message_id, text, opts))
}

/// Parses `delete_message` arguments (positional or named table).
pub fn parse_delete_message_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
) -> Result<(i64, Vec<i32>, Option<f64>), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("chat_id")? || t.contains_key("chat")?)
    {
        let chat_id = table_chat_id(t, false, "delete_message")?;
        let delay = table_delay(t)?;
        let ids = if let Ok(id) = t.get::<i32>("message_id") {
            vec![id]
        } else if let Ok(id) = t.get::<i32>("id") {
            vec![id]
        } else if let Ok(ids_tbl) = t.get::<Table>("ids") {
            ids_tbl
                .sequence_values::<i32>()
                .collect::<Result<Vec<_>, _>>()?
        } else {
            return Err(mlua::Error::RuntimeError(
                "delete_message requires 'message_id' or 'ids'".into(),
            ));
        };
        return Ok((chat_id, ids, delay));
    }

    let chat_id = extract_i64(&arg1, "delete_message expects chat_id (number) or table")?;
    let ids = match arg2 {
        Some(Value::Integer(i)) => vec![i as i32],
        Some(Value::Number(n)) => vec![n as i32],
        Some(Value::Table(t)) => t.sequence_values::<i32>().collect::<Result<Vec<_>, _>>()?,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "delete_message expects message_id or array of IDs".into(),
            ));
        }
    };
    let delay = value_to_f64(arg3)?;
    Ok((chat_id, ids, delay))
}

/// Parses `send_reaction` arguments (positional or named table).
pub fn parse_react_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
    arg4: Option<Value>,
) -> Result<(i64, i32, String, Option<f64>), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("reaction")? || t.contains_key("emoji")?)
    {
        let chat_id = table_chat_id(t, false, "send_reaction")?;
        let message_id = table_message_id(t, "send_reaction")?;
        let reaction = t
            .get::<String>("reaction")
            .or_else(|_| t.get::<String>("emoji"))
            .map_err(|_| {
                mlua::Error::RuntimeError(
                    "send_reaction table requires 'reaction' or 'emoji'".into(),
                )
            })?;
        let delay = table_delay(t)?;
        return Ok((chat_id, message_id, reaction, delay));
    }

    let chat_id = extract_i64(&arg1, "send_reaction expects chat_id (number) or table")?;
    let message_id = extract_i32_opt(
        arg2.as_ref(),
        "send_reaction expects message_id as second argument",
    )?;
    let emoji = match arg3 {
        Some(Value::String(s)) => s.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "send_reaction expects emoji string as third argument".into(),
            ));
        }
    };
    let delay = value_to_f64(arg4)?;
    Ok((chat_id, message_id, emoji, delay))
}

/// Parses `pin_message` arguments (positional or named table).
pub fn parse_pin_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
) -> Result<(i64, i32, Option<f64>), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("message_id")? || t.contains_key("id")?)
    {
        let chat_id = table_chat_id(t, false, "pin_message")?;
        let message_id = table_message_id(t, "pin_message")?;
        let delay = table_delay(t)?;
        return Ok((chat_id, message_id, delay));
    }

    let chat_id = extract_i64(&arg1, "pin_message expects chat_id (number) or table")?;
    let message_id = extract_i32_opt(
        arg2.as_ref(),
        "pin_message expects message_id as second parameter",
    )?;
    let delay = value_to_f64(arg3)?;
    Ok((chat_id, message_id, delay))
}

/// Parses `forward_message` arguments (positional or named table), including optional `delay`.
pub fn parse_forward_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
    arg4: Option<Value>,
) -> Result<(i64, i64, i32, Option<f64>), mlua::Error> {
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
        let message_id = table_message_id(t, "forward_message")?;
        let delay = table_delay(t)?;
        return Ok((to_chat, from_chat, message_id, delay));
    }

    let to_chat = extract_i64(
        &arg1,
        "forward_message expects to_chat_id (number) or table",
    )?;
    let from_chat = arg2
        .as_ref()
        .map(|v| {
            extract_i64(
                v,
                "forward_message expects from_chat_id (number) as second parameter",
            )
        })
        .transpose()?
        .ok_or_else(|| {
            mlua::Error::RuntimeError(
                "forward_message expects from_chat_id (number) as second parameter".into(),
            )
        })?;
    let message_id = extract_i32_opt(
        arg3.as_ref(),
        "forward_message expects message_id as third parameter",
    )?;
    let delay = parse_message_options(arg4)?.delay;
    Ok((to_chat, from_chat, message_id, delay))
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
        let chat_id = table_chat_id(t, true, fn_name)?;
        let path = t
            .get::<String>("path")
            .or_else(|_| t.get::<String>("file"))
            .map_err(|_| {
                mlua::Error::RuntimeError(format!("{fn_name} table argument requires 'path'"))
            })?;
        let caption: Option<String> = t.get("caption")?;
        let delay = table_delay(t)?;
        let parse_mode: Option<String> = t.get("parse_mode")?;
        return Ok((chat_id, path, caption, MessageOptions { delay, parse_mode }));
    }

    let chat_id = extract_i64(
        &arg1,
        &format!("{fn_name} expects chat_id (number) or table with named parameters"),
    )?;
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
        (Some(opt @ (Value::Table(_) | Value::Number(_) | Value::Integer(_))), _) => {
            (None, parse_message_options(Some(opt))?)
        }
        _ => (None, parse_message_options(None)?),
    };

    Ok((chat_id, path, caption, opts))
}

/// Parses `click_button` arguments (positional or named table).
pub fn parse_click_button_args(
    arg1: Value,
    arg2: Option<Value>,
    arg3: Option<Value>,
) -> Result<(i64, i32, String), mlua::Error> {
    if let Value::Table(t) = &arg1
        && (t.contains_key("data")? || t.contains_key("query")?)
    {
        let chat_id = table_chat_id(t, false, "click_button")?;
        let message_id = table_message_id(t, "click_button")?;
        let data = t
            .get::<String>("data")
            .or_else(|_| t.get::<String>("query"))
            .map_err(|_| mlua::Error::RuntimeError("click_button table requires 'data'".into()))?;
        return Ok((chat_id, message_id, data));
    }

    let chat_id = extract_i64(&arg1, "click_button expects chat_id as first argument")?;
    let message_id = extract_i32_opt(
        arg2.as_ref(),
        "click_button expects message_id as second argument",
    )?;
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

fn parse_extensions_field(val: Option<Value>) -> Result<Option<Vec<String>>, mlua::Error> {
    match val {
        Some(Value::Table(ext_tbl)) => {
            let mut list = Vec::new();
            for item in ext_tbl.sequence_values::<String>() {
                let s = item?;
                let clean = s.trim().trim_start_matches('.').to_string();
                if !clean.is_empty() {
                    list.push(clean);
                }
            }
            Ok(if list.is_empty() { None } else { Some(list) })
        }
        Some(Value::String(s)) => {
            let list: Vec<String> = s
                .to_str()?
                .split(',')
                .map(|x| x.trim().trim_start_matches('.').to_string())
                .filter(|x| !x.is_empty())
                .collect();
            Ok(if list.is_empty() { None } else { Some(list) })
        }
        _ => Ok(None),
    }
}

/// Parses `file` arguments supporting both positional and single-table forms.
pub fn parse_file_args(arg1: Value, arg2: Option<Value>) -> Result<FileArgs, mlua::Error> {
    if let Value::Table(t) = &arg1
        && t.contains_key("prompt")?
    {
        let prompt: String = t.get("prompt")?;
        let default: Option<String> = t.get("default")?;
        let must_exist: bool = t.get::<Option<bool>>("must_exist")?.unwrap_or(true);
        let extensions = parse_extensions_field(t.get::<Option<Value>>("extensions")?)?;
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
            Value::String(s) => default = Some(s.to_str()?.to_string()),
            Value::Table(t) => {
                default = t.get("default")?;
                must_exist = t.get::<Option<bool>>("must_exist")?.unwrap_or(true);
                extensions = parse_extensions_field(t.get::<Option<Value>>("extensions")?)?;
            }
            _ => {}
        }
    }

    Ok((prompt, default, must_exist, extensions))
}

/// Parses select options array from a Lua table.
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
                let s_str = s.to_str()?.to_string();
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
                let s = other.to_string()?;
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

/// Parses `ox.select` arguments (positional or named table).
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
        let opts: Value = t.get("options").or_else(|_| t.get("choices"))?;
        let def: Option<String> = t.get("default")?;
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

/// Parses `ox.confirm` arguments (positional or named table).
pub fn parse_confirm_args(
    arg1: Value,
    arg2: Option<bool>,
) -> Result<(String, Option<bool>), mlua::Error> {
    match arg1 {
        Value::Table(ref t) if t.contains_key("prompt")? => {
            let p: String = t.get("prompt")?;
            let def: Option<bool> = t.get("default")?;
            Ok((p, def))
        }
        Value::String(s) => Ok((s.to_str()?.to_string(), arg2)),
        _ => Err(mlua::Error::RuntimeError(
            "confirm requires prompt string or table with 'prompt'".into(),
        )),
    }
}

/// Extracts formatted log message supporting both `ox.log.info("msg")` and `ox.log:info("msg")`.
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

/// Checks whether a Lua value represents an event table.
pub fn is_event_table(val: &Value) -> bool {
    if let Value::Table(t) = val {
        t.contains_key("incoming").unwrap_or(false) && t.contains_key("chat_id").unwrap_or(false)
    } else {
        false
    }
}

/// Shifts Lua arguments when invoked with colon notation `event:method(...)`.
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

#[cfg(test)]
mod tests {
    use super::*;
    use mlua::Lua;

    #[test]
    fn test_random_delay_range_and_text_variants() {
        let lua = Lua::new();

        // Array range { min, max }
        let tbl_arr: Value = lua
            .load(r#"return { chat_id = 123, text = { "Hi", "Hey" }, delay = { 1.0, 2.0 } }"#)
            .eval()
            .unwrap();
        let (chat_id, text, opts) = parse_send_message_args(tbl_arr, None, None).unwrap();
        assert_eq!(chat_id, 123);
        assert!(text == "Hi" || text == "Hey");
        let d = opts.delay.unwrap();
        assert!((1.0..=2.0).contains(&d));

        // Named range { min = 0.5, max = 1.5 } in MessageOptions
        let rng_tbl: Value = lua
            .load(r#"return { min = 0.5, max = 1.5 }"#)
            .eval()
            .unwrap();
        let mopts = parse_message_options(Some(rng_tbl)).unwrap();
        let d2 = mopts.delay.unwrap();
        assert!((0.5..=1.5).contains(&d2));

        // Empty variant array must error cleanly
        let empty_var: Value = lua
            .load(r#"return { chat_id = 123, text = {} }"#)
            .eval()
            .unwrap();
        assert!(parse_send_message_args(empty_var, None, None).is_err());
    }
}
