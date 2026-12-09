//! Declarative startup configuration (`ox.setup`) and enhanced console prompt APIs.

use crate::application::automation::BotConsole;
use crate::errors::ScriptError;
use crate::infrastructure::lua::args::{
    parse_confirm_args, parse_file_args, parse_select_args, parse_select_options,
};
use crate::infrastructure::lua::storage::{BotStorage, json_to_lua, lua_to_json};
use mlua::{Function, Lua, Table, Value};
use serde_json::{Map, Value as JsonValue};
use std::sync::Arc;

const MAX_PROMPT_RETRIES: usize = 32;

fn remember_key(t: &Table) -> Result<Option<String>, mlua::Error> {
    match t.get::<Option<String>>("remember")? {
        Some(s) if !s.trim().is_empty() => Ok(Some(format!("__prompt_{}", s.trim()))),
        _ => Ok(None),
    }
}

fn format_number(val: f64, integer: bool) -> String {
    if integer {
        (val.round() as i64).to_string()
    } else if val.fract() == 0.0 {
        format!("{}", val as i64)
    } else {
        val.to_string()
    }
}

fn validate_lua_callback(
    validate_fn: Option<&Function>,
    val: Value,
    cfg: Option<&Table>,
) -> Result<Option<String>, mlua::Error> {
    let Some(func) = validate_fn else {
        return Ok(None);
    };
    let res: mlua::MultiValue = match cfg {
        Some(c) => func.call((val, c.clone()))?,
        None => func.call(val)?,
    };
    let mut iter = res.into_iter();
    match iter.next() {
        None | Some(Value::Nil) | Some(Value::Boolean(true)) => Ok(None),
        Some(Value::Boolean(false)) => {
            let reason = iter
                .next()
                .and_then(|v| match v {
                    Value::String(s) => s.to_str().ok().map(|x| x.to_string()),
                    _ => None,
                })
                .unwrap_or_else(|| "Validation failed".to_string());
            Ok(Some(reason))
        }
        Some(Value::String(s)) => Ok(Some(s.to_str()?.to_string())),
        _ => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn prompt_validated_text(
    lua: &Lua,
    console: &dyn BotConsole,
    prompt: &str,
    default: Option<&str>,
    required: bool,
    validate_fn: Option<&Function>,
    cfg: Option<&Table>,
) -> Result<String, mlua::Error> {
    let effective_default = if required {
        default.filter(|s| !s.trim().is_empty())
    } else {
        default
    };

    for _ in 0..MAX_PROMPT_RETRIES {
        let answer = console
            .ask_input(prompt, effective_default)
            .map_err(mlua::Error::RuntimeError)?;

        if required && answer.trim().is_empty() {
            println!("[error] Input is required and cannot be empty.");
            continue;
        }

        let lua_val = Value::String(lua.create_string(&answer)?);
        if let Some(err_msg) = validate_lua_callback(validate_fn, lua_val, cfg)? {
            println!("[error] {err_msg}");
            continue;
        }
        return Ok(answer);
    }

    Err(mlua::Error::RuntimeError(format!(
        "Exceeded maximum validation attempts for prompt '{prompt}'"
    )))
}

#[allow(clippy::too_many_arguments)]
fn prompt_validated_number(
    console: &dyn BotConsole,
    prompt: &str,
    default: Option<f64>,
    min: Option<f64>,
    max: Option<f64>,
    integer: bool,
    validate_fn: Option<&Function>,
    cfg: Option<&Table>,
) -> Result<Value, mlua::Error> {
    let default_str = default.map(|d| format_number(d, integer));

    for _ in 0..MAX_PROMPT_RETRIES {
        let raw = console
            .ask_input(prompt, default_str.as_deref())
            .map_err(mlua::Error::RuntimeError)?;
        let trimmed = raw.trim();

        let parsed = if integer {
            match trimmed.parse::<i64>() {
                Ok(i) => i as f64,
                Err(_) => {
                    println!("[error] Please enter a valid integer.");
                    continue;
                }
            }
        } else {
            match trimmed.replace(',', ".").parse::<f64>() {
                Ok(n) if n.is_finite() => n,
                _ => {
                    println!("[error] Please enter a valid number.");
                    continue;
                }
            }
        };

        if let Some(lo) = min
            && parsed < lo
        {
            println!("[error] Value must be >= {lo}.");
            continue;
        }
        if let Some(hi) = max
            && parsed > hi
        {
            println!("[error] Value must be <= {hi}.");
            continue;
        }

        let lua_val = if integer {
            Value::Integer(parsed.round() as i64)
        } else {
            Value::Number(parsed)
        };

        if let Some(err_msg) = validate_lua_callback(validate_fn, lua_val.clone(), cfg)? {
            println!("[error] {err_msg}");
            continue;
        }
        return Ok(lua_val);
    }

    Err(mlua::Error::RuntimeError(format!(
        "Exceeded maximum validation attempts for numeric prompt '{prompt}'"
    )))
}

fn default_str_from_value(val: Option<Value>) -> Option<String> {
    match val {
        Some(Value::String(s)) => s.to_str().ok().map(|x| x.to_string()),
        Some(Value::Integer(i)) => Some(i.to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn default_f64_from_value(val: Option<Value>) -> Option<f64> {
    match val {
        Some(Value::Integer(i)) => Some(i as f64),
        Some(Value::Number(n)) => Some(n),
        Some(Value::String(s)) => s
            .to_str()
            .ok()
            .and_then(|txt| txt.trim().replace(',', ".").parse::<f64>().ok()),
        _ => None,
    }
}

fn parse_string_list(val: Option<Value>) -> Result<Vec<String>, mlua::Error> {
    match val {
        Some(Value::Table(t)) => {
            let mut list = Vec::new();
            for v in t.sequence_values::<Value>() {
                if let Some(s) = default_str_from_value(Some(v?)) {
                    list.push(s);
                }
            }
            Ok(list)
        }
        Some(Value::String(s)) => Ok(vec![s.to_str()?.to_string()]),
        _ => Ok(Vec::new()),
    }
}

fn format_preset_preview(preset: &Map<String, JsonValue>) -> String {
    let mut parts = Vec::new();
    for (k, v) in preset.iter().take(4) {
        let rendered = match v {
            JsonValue::String(s) => {
                let compact = s.replace(['\r', '\n'], " ");
                if compact.chars().count() > 20 {
                    let prefix: String = compact.chars().take(19).collect();
                    format!("{prefix}…")
                } else {
                    compact
                }
            }
            JsonValue::Bool(b) => b.to_string(),
            JsonValue::Number(n) => n.to_string(),
            JsonValue::Array(arr) => format!("[{} items]", arr.len()),
            other => other.to_string(),
        };
        parts.push(format!("{k}={rendered}"));
    }
    if preset.len() > 4 {
        parts.push(format!("+{} more", preset.len() - 4));
    }
    parts.join(", ")
}

fn run_select_prompt(
    console: &dyn BotConsole,
    prompt: &str,
    options_val: &Value,
    default: Option<&str>,
) -> Result<String, mlua::Error> {
    let (labels, values) = parse_select_options(options_val)?;
    let default_label = default.and_then(|def| {
        values
            .iter()
            .position(|v| v.eq_ignore_ascii_case(def))
            .or_else(|| labels.iter().position(|l| l.eq_ignore_ascii_case(def)))
            .map(|idx| labels[idx].clone())
    });
    let selected_label = console
        .ask_select(prompt, labels.clone(), default_label.as_deref())
        .map_err(mlua::Error::RuntimeError)?;
    let idx = labels
        .iter()
        .position(|l| l == &selected_label)
        .unwrap_or(0);
    Ok(values[idx].clone())
}

#[allow(clippy::too_many_arguments)]
fn run_multi_select_prompt(
    lua: &Lua,
    console: &dyn BotConsole,
    prompt: &str,
    options_val: &Value,
    defaults: &[String],
    min: Option<usize>,
    max: Option<usize>,
) -> Result<Table, mlua::Error> {
    let (labels, values) = parse_select_options(options_val)?;
    let default_indices: Vec<usize> = defaults
        .iter()
        .filter_map(|def| {
            values
                .iter()
                .position(|v| v.eq_ignore_ascii_case(def))
                .or_else(|| labels.iter().position(|l| l.eq_ignore_ascii_case(def)))
        })
        .collect();

    for _ in 0..MAX_PROMPT_RETRIES {
        let selected_labels = console
            .ask_multi_select(prompt, labels.clone(), default_indices.clone())
            .map_err(mlua::Error::RuntimeError)?;

        if let Some(lo) = min
            && selected_labels.len() < lo
        {
            println!("[error] Select at least {lo} option(s).");
            continue;
        }
        if let Some(hi) = max
            && selected_labels.len() > hi
        {
            println!("[error] Select at most {hi} option(s).");
            continue;
        }

        let out = lua.create_table()?;
        let mut out_idx = 1usize;
        for label in selected_labels {
            if let Some(pos) = labels.iter().position(|l| l == &label) {
                out.set(out_idx, values[pos].clone())?;
                out_idx += 1;
            }
        }
        return Ok(out);
    }

    Err(mlua::Error::RuntimeError(format!(
        "Exceeded maximum validation attempts for multi_select prompt '{prompt}'"
    )))
}

fn evaluate_setup_field(
    lua: &Lua,
    console: &dyn BotConsole,
    field: &Table,
    cfg: &Table,
    saved_value: Option<Value>,
) -> Result<Value, mlua::Error> {
    let key: String = field
        .get("key")
        .or_else(|_| field.get("name"))
        .map_err(|_| mlua::Error::RuntimeError("setup field requires 'key'".into()))?;
    let prompt: String = field.get("prompt").unwrap_or_else(|_| format!("{key}:"));
    let field_type: String = field
        .get::<Option<String>>("type")?
        .unwrap_or_else(|| {
            if field.contains_key("options").unwrap_or(false)
                || field.contains_key("choices").unwrap_or(false)
            {
                "select".to_string()
            } else {
                "input".to_string()
            }
        })
        .trim()
        .to_lowercase();

    let field_default: Option<Value> = field.get("default").ok();
    if let Ok(Value::Function(when_fn)) = field.get::<Value>("when")
        && !when_fn.call::<bool>(cfg.clone())?
    {
        return Ok(field_default.unwrap_or(Value::Nil));
    }

    let validate_fn: Option<Function> = field.get("validate").ok();
    let required = field.get::<Option<bool>>("required")?.unwrap_or(false);
    let fallback_val = saved_value.or(field_default);

    match field_type.as_str() {
        "select" | "choice" => {
            let options_val: Value = field.get("options").or_else(|_| field.get("choices"))?;
            let def = default_str_from_value(fallback_val);
            let chosen = run_select_prompt(console, &prompt, &options_val, def.as_deref())?;
            Ok(Value::String(lua.create_string(&chosen)?))
        }
        "multi_select" | "multiselect" => {
            let options_val: Value = field.get("options").or_else(|_| field.get("choices"))?;
            let defs = match fallback_val {
                Some(Value::Table(t)) => parse_string_list(Some(Value::Table(t)))?,
                _ => parse_string_list(field.get("defaults").ok())?,
            };
            let min = field.get::<Option<usize>>("min")?;
            let max = field.get::<Option<usize>>("max")?;
            let chosen =
                run_multi_select_prompt(lua, console, &prompt, &options_val, &defs, min, max)?;
            Ok(Value::Table(chosen))
        }
        "confirm" | "bool" | "boolean" => {
            let def = match fallback_val {
                Some(Value::Boolean(b)) => Some(b),
                _ => None,
            };
            let ans = console
                .ask_confirm(&prompt, def)
                .map_err(mlua::Error::RuntimeError)?;
            Ok(Value::Boolean(ans))
        }
        "number" | "float" | "int" | "integer" => {
            let is_int = matches!(field_type.as_str(), "int" | "integer")
                || field.get::<Option<bool>>("integer")?.unwrap_or(false);
            let min = field.get::<Option<f64>>("min")?;
            let max = field.get::<Option<f64>>("max")?;
            let def = default_f64_from_value(fallback_val);
            prompt_validated_number(
                console,
                &prompt,
                def,
                min,
                max,
                is_int,
                validate_fn.as_ref(),
                Some(cfg),
            )
        }
        "file" | "path" => {
            let def = default_str_from_value(fallback_val);
            let must_exist = field.get::<Option<bool>>("must_exist")?.unwrap_or(true);
            let (_, _, _, extensions) = parse_file_args(Value::Table(field.clone()), None)?;
            let selected = console
                .ask_file(&prompt, def.as_deref(), must_exist, extensions)
                .map_err(mlua::Error::RuntimeError)?;
            Ok(Value::String(lua.create_string(&selected)?))
        }
        _ => {
            let def = default_str_from_value(fallback_val);
            let entered = prompt_validated_text(
                lua,
                console,
                &prompt,
                def.as_deref(),
                required,
                validate_fn.as_ref(),
                Some(cfg),
            )?;
            Ok(Value::String(lua.create_string(&entered)?))
        }
    }
}

/// Registers `ox.input`, `ox.number`, `ox.select`, `ox.multi_select`, `ox.confirm`, `ox.file`,
/// and `ox.setup` onto the global `ox` table.
pub fn register_prompt_and_setup_api(
    lua: &Lua,
    ox_table: &Table,
    console: Arc<dyn BotConsole>,
    storage: BotStorage,
) -> Result<(), ScriptError> {
    register_select_and_confirm(lua, ox_table, &console, &storage)?;
    register_input_number_file(lua, ox_table, &console, &storage)?;
    register_setup_builder(lua, ox_table, console, storage)?;
    Ok(())
}

fn register_select_and_confirm(
    lua: &Lua,
    ox_table: &Table,
    console: &Arc<dyn BotConsole>,
    storage: &BotStorage,
) -> Result<(), ScriptError> {
    let c = Arc::clone(console);
    let store = storage.clone();
    let select_fn = lua
        .create_function(
            move |_, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
                let rem_key = if let Value::Table(ref t) = arg1 {
                    remember_key(t)?
                } else {
                    None
                };
                let (prompt, options_val, mut default) = parse_select_args(arg1, arg2, arg3)?;
                if let Some(ref k) = rem_key
                    && let Some(JsonValue::String(saved)) = store.get_sync(k)
                {
                    default = Some(saved);
                }
                let chosen =
                    run_select_prompt(c.as_ref(), &prompt, &options_val, default.as_deref())?;
                if let Some(k) = rem_key {
                    store.set_sync(k, JsonValue::String(chosen.clone()));
                }
                Ok(chosen)
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("select", select_fn)
        .map_err(ScriptError::LuaError)?;

    let c = Arc::clone(console);
    let store = storage.clone();
    let multi_fn = lua
        .create_function(
            move |lua_ctx, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
                let (prompt, options_val, defaults, min, max, rem_key) =
                    if let Value::Table(ref t) = arg1
                        && t.contains_key("prompt")?
                        && (t.contains_key("options")? || t.contains_key("choices")?)
                    {
                        let p: String = t.get("prompt")?;
                        let opts: Value = t.get("options").or_else(|_| t.get("choices"))?;
                        let defs = parse_string_list(
                            t.get::<Option<Value>>("defaults")?
                                .or(t.get::<Option<Value>>("default")?),
                        )?;
                        let min = t.get::<Option<usize>>("min")?;
                        let max = t.get::<Option<usize>>("max")?;
                        let rk = remember_key(t)?;
                        (p, opts, defs, min, max, rk)
                    } else {
                        let (p, opts, def_str) = parse_select_args(arg1, arg2, None)?;
                        let defs = if let Some(d) = arg3 {
                            parse_string_list(Some(d))?
                        } else {
                            def_str.into_iter().collect()
                        };
                        (p, opts, defs, None, None, None)
                    };

                let eff_defaults = if let Some(ref k) = rem_key
                    && let Some(JsonValue::Array(arr)) = store.get_sync(k)
                {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                } else {
                    defaults
                };

                let chosen_tbl = run_multi_select_prompt(
                    lua_ctx,
                    c.as_ref(),
                    &prompt,
                    &options_val,
                    &eff_defaults,
                    min,
                    max,
                )?;
                if let Some(k) = rem_key
                    && let Ok(json) = lua_to_json(Value::Table(chosen_tbl.clone()))
                {
                    store.set_sync(k, json);
                }
                Ok(chosen_tbl)
            },
        )
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("multi_select", multi_fn)
        .map_err(ScriptError::LuaError)?;

    let c = Arc::clone(console);
    let store = storage.clone();
    let confirm_fn = lua
        .create_function(move |_, (arg1, arg2): (Value, Option<bool>)| {
            let rem_key = if let Value::Table(ref t) = arg1 {
                remember_key(t)?
            } else {
                None
            };
            let (prompt, mut default) = parse_confirm_args(arg1, arg2)?;
            if let Some(ref k) = rem_key
                && let Some(JsonValue::Bool(saved)) = store.get_sync(k)
            {
                default = Some(saved);
            }
            let ans = c
                .ask_confirm(&prompt, default)
                .map_err(mlua::Error::RuntimeError)?;
            if let Some(k) = rem_key {
                store.set_sync(k, JsonValue::Bool(ans));
            }
            Ok(ans)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("confirm", confirm_fn)
        .map_err(ScriptError::LuaError)?;

    Ok(())
}

fn register_input_number_file(
    lua: &Lua,
    ox_table: &Table,
    console: &Arc<dyn BotConsole>,
    storage: &BotStorage,
) -> Result<(), ScriptError> {
    let c = Arc::clone(console);
    let store = storage.clone();
    let input_fn = lua
        .create_function(move |lua_ctx, (arg1, second_arg): (Value, Option<Value>)| {
            let (prompt, mut default, required, validate_fn, rem_key) = match arg1 {
                Value::Table(ref t) if t.contains_key("prompt")? => {
                    let p: String = t.get("prompt")?;
                    let def = default_str_from_value(t.get("default").ok());
                    let req = t.get::<Option<bool>>("required")?.unwrap_or(false);
                    let val_fn: Option<Function> = t.get("validate").ok();
                    let rk = remember_key(t)?;
                    (p, def, req, val_fn, rk)
                }
                Value::String(s) => (
                    s.to_str()?.to_string(),
                    default_str_from_value(second_arg),
                    false,
                    None,
                    None,
                ),
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "input requires prompt string or table with 'prompt'".into(),
                    ));
                }
            };

            if let Some(ref k) = rem_key
                && let Some(JsonValue::String(saved)) = store.get_sync(k)
            {
                default = Some(saved);
            }

            let val = prompt_validated_text(
                lua_ctx,
                c.as_ref(),
                &prompt,
                default.as_deref(),
                required,
                validate_fn.as_ref(),
                None,
            )?;

            if let Some(k) = rem_key {
                store.set_sync(k, JsonValue::String(val.clone()));
            }
            Ok(val)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("input", input_fn)
        .map_err(ScriptError::LuaError)?;

    let c = Arc::clone(console);
    let store = storage.clone();
    let number_fn = lua
        .create_function(move |_, (arg1, arg2): (Value, Option<Value>)| {
            let (prompt, mut default, min, max, integer, validate_fn, rem_key) = match arg1 {
                Value::Table(ref t) if t.contains_key("prompt")? => {
                    let p: String = t.get("prompt")?;
                    let def = default_f64_from_value(t.get("default").ok());
                    let min = t.get::<Option<f64>>("min")?;
                    let max = t.get::<Option<f64>>("max")?;
                    let int_only = t.get::<Option<bool>>("integer")?.unwrap_or(false);
                    let val_fn: Option<Function> = t.get("validate").ok();
                    let rk = remember_key(t)?;
                    (p, def, min, max, int_only, val_fn, rk)
                }
                Value::String(s) => (
                    s.to_str()?.to_string(),
                    default_f64_from_value(arg2),
                    None,
                    None,
                    false,
                    None,
                    None,
                ),
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "number requires prompt string or table with 'prompt'".into(),
                    ));
                }
            };

            if let Some(ref k) = rem_key
                && let Some(JsonValue::Number(n)) = store.get_sync(k)
                && let Some(f) = n.as_f64()
            {
                default = Some(f);
            }

            let res = prompt_validated_number(
                c.as_ref(),
                &prompt,
                default,
                min,
                max,
                integer,
                validate_fn.as_ref(),
                None,
            )?;

            if let Some(k) = rem_key
                && let Ok(json) = lua_to_json(res.clone())
            {
                store.set_sync(k, json);
            }
            Ok(res)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("number", number_fn)
        .map_err(ScriptError::LuaError)?;

    let c = Arc::clone(console);
    let store = storage.clone();
    let file_fn = lua
        .create_function(move |_, (arg1, arg2): (Value, Option<Value>)| {
            let rem_key = if let Value::Table(ref t) = arg1 {
                remember_key(t)?
            } else {
                None
            };
            let (prompt, mut default, must_exist, extensions) = parse_file_args(arg1, arg2)?;
            if let Some(ref k) = rem_key
                && let Some(JsonValue::String(saved)) = store.get_sync(k)
            {
                default = Some(saved);
            }
            let selected = c
                .ask_file(&prompt, default.as_deref(), must_exist, extensions)
                .map_err(mlua::Error::RuntimeError)?;
            if let Some(k) = rem_key {
                store.set_sync(k, JsonValue::String(selected.clone()));
            }
            Ok(selected)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("file", file_fn)
        .map_err(ScriptError::LuaError)?;

    Ok(())
}

fn register_setup_builder(
    lua: &Lua,
    ox_table: &Table,
    console: Arc<dyn BotConsole>,
    storage: BotStorage,
) -> Result<(), ScriptError> {
    let setup_fn = lua
        .create_function(move |lua_ctx, schema: Table| {
            let (profile, confirm_reuse, fields_tbl) =
                if let Ok(fields) = schema.get::<Table>("fields") {
                    let prof = schema
                        .get::<Option<String>>("profile")?
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let ask_reuse = schema.get::<Option<bool>>("confirm_reuse")?.unwrap_or(true);
                    (prof, ask_reuse, fields)
                } else {
                    (None, true, schema.clone())
                };

            let storage_key = profile.as_ref().map(|p| format!("__setup_{p}"));
            let saved_map: Option<Map<String, JsonValue>> = storage_key
                .as_ref()
                .and_then(|k| storage.get_sync(k))
                .and_then(|v| v.as_object().cloned());

            let cfg = lua_ctx.create_table()?;

            if confirm_reuse
                && let (Some(prof_name), Some(saved)) = (&profile, &saved_map)
                && !saved.is_empty()
            {
                let preview = format_preset_preview(saved);
                let reuse = console
                    .ask_confirm(
                        &format!("Use saved '{prof_name}' config ({preview})?"),
                        Some(true),
                    )
                    .map_err(mlua::Error::RuntimeError)?;
                if reuse {
                    let mut all_present = true;
                    for field_val in fields_tbl.clone().sequence_values::<Table>() {
                        let f = field_val?;
                        let key: String =
                            f.get("key").or_else(|_| f.get("name")).map_err(|_| {
                                mlua::Error::RuntimeError("setup field requires 'key'".into())
                            })?;
                        if let Some(json_v) = saved.get(&key) {
                            cfg.set(key.as_str(), json_to_lua(lua_ctx, json_v)?)?;
                        } else {
                            let val =
                                evaluate_setup_field(lua_ctx, console.as_ref(), &f, &cfg, None)?;
                            cfg.set(key.as_str(), val)?;
                            all_present = false;
                        }
                    }
                    if !all_present
                        && let Some(ref k) = storage_key
                        && let Ok(json_cfg) = lua_to_json(Value::Table(cfg.clone()))
                    {
                        storage.set_sync(k.clone(), json_cfg);
                    }
                    return Ok(cfg);
                }
            }

            for field_val in fields_tbl.sequence_values::<Table>() {
                let field = field_val?;
                let key: String = field
                    .get("key")
                    .or_else(|_| field.get("name"))
                    .map_err(|_| mlua::Error::RuntimeError("setup field requires 'key'".into()))?;
                let saved_lua = match saved_map.as_ref().and_then(|m| m.get(&key)) {
                    Some(jv) => Some(json_to_lua(lua_ctx, jv)?),
                    None => None,
                };
                let value =
                    evaluate_setup_field(lua_ctx, console.as_ref(), &field, &cfg, saved_lua)?;
                cfg.set(key, value)?;
            }

            if let Some(k) = storage_key
                && let Ok(json_cfg) = lua_to_json(Value::Table(cfg.clone()))
            {
                storage.set_sync(k, json_cfg);
            }

            Ok(cfg)
        })
        .map_err(ScriptError::LuaError)?;
    ox_table
        .set("setup", setup_fn)
        .map_err(ScriptError::LuaError)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct ScriptedConsole {
        inputs: Mutex<VecDeque<String>>,
        confirms: Mutex<VecDeque<bool>>,
    }

    impl ScriptedConsole {
        fn new(inputs: Vec<&str>, confirms: Vec<bool>) -> Self {
            Self {
                inputs: Mutex::new(inputs.into_iter().map(ToString::to_string).collect()),
                confirms: Mutex::new(confirms.into_iter().collect()),
            }
        }
    }

    impl BotConsole for ScriptedConsole {
        fn ask_input(&self, _prompt: &str, default: Option<&str>) -> Result<String, String> {
            let next = self.inputs.lock().unwrap().pop_front();
            Ok(next.unwrap_or_else(|| default.unwrap_or("").to_string()))
        }

        fn ask_select(
            &self,
            _prompt: &str,
            choices: Vec<String>,
            default: Option<&str>,
        ) -> Result<String, String> {
            Ok(default.unwrap_or(&choices[0]).to_string())
        }

        fn ask_multi_select(
            &self,
            _prompt: &str,
            choices: Vec<String>,
            defaults: Vec<usize>,
        ) -> Result<Vec<String>, String> {
            if defaults.is_empty() {
                Ok(vec![choices[0].clone()])
            } else {
                Ok(defaults.into_iter().map(|i| choices[i].clone()).collect())
            }
        }

        fn ask_confirm(&self, _prompt: &str, default: Option<bool>) -> Result<bool, String> {
            let next = self.confirms.lock().unwrap().pop_front();
            Ok(next.unwrap_or_else(|| default.unwrap_or(true)))
        }
    }

    #[tokio::test]
    async fn test_setup_conditional_fields_validation_and_preset_reuse() {
        let dir = std::env::temp_dir().join(format!("oxide_setup_test_{}", rand::random::<u64>()));
        let storage = BotStorage::open(&dir, "setup_bot").await;

        let lua = Lua::new();
        let ox = lua.create_table().unwrap();
        // Simulate empty input followed by valid input, plus number out-of-range then valid
        let console: Arc<dyn BotConsole> = Arc::new(ScriptedConsole::new(
            vec!["", "Hello!", "99", "5"],
            vec![true],
        ));
        register_prompt_and_setup_api(&lua, &ox, console, storage.clone()).unwrap();
        lua.globals().set("ox", ox).unwrap();

        let cfg: Table = lua
            .load(
                r#"
                return ox.setup {
                    profile = "anon",
                    fields = {
                        { key = "mode", type = "select", prompt = "Mode?", options = { "text", "photo" }, default = "text" },
                        { key = "confirm_go", type = "confirm", prompt = "Ready?" },
                        { key = "message", type = "input", prompt = "Msg?", required = true,
                          when = function(c) return c.mode == "text" end },
                        { key = "path", type = "input", prompt = "Path?", default = "ignored.png",
                          when = function(c) return c.mode == "photo" end },
                        { key = "delay", type = "number", prompt = "Delay?", min = 1, max = 10, integer = true },
                    }
                }
            "#,
            )
            .eval()
            .unwrap();

        assert_eq!(cfg.get::<String>("mode").unwrap(), "text");
        assert!(cfg.get::<bool>("confirm_go").unwrap());
        assert_eq!(cfg.get::<String>("message").unwrap(), "Hello!");
        assert_eq!(cfg.get::<String>("path").unwrap(), "ignored.png");
        assert_eq!(cfg.get::<i64>("delay").unwrap(), 5);

        storage.flush_if_dirty().await.unwrap();

        // Reload storage and verify preset reuse skips prompts automatically
        let storage2 = BotStorage::open(&dir, "setup_bot").await;
        let lua2 = Lua::new();
        let ox2 = lua2.create_table().unwrap();
        let console2: Arc<dyn BotConsole> = Arc::new(ScriptedConsole::new(vec![], vec![true]));
        register_prompt_and_setup_api(&lua2, &ox2, console2, storage2).unwrap();
        lua2.globals().set("ox", ox2).unwrap();

        let cfg2: Table = lua2
            .load(
                r#"
                return ox.setup {
                    profile = "anon",
                    fields = {
                        { key = "mode", type = "select", prompt = "Mode?", options = { "text", "photo" } },
                        { key = "confirm_go", type = "confirm", prompt = "Ready?" },
                        { key = "message", type = "input", prompt = "Msg?" },
                        { key = "path", type = "input", prompt = "Path?" },
                        { key = "delay", type = "number", prompt = "Delay?" },
                    }
                }
            "#,
            )
            .eval()
            .unwrap();

        assert_eq!(cfg2.get::<String>("message").unwrap(), "Hello!");
        assert_eq!(cfg2.get::<i64>("delay").unwrap(), 5);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn test_number_and_multi_select_prompts() {
        let dir = std::env::temp_dir().join(format!("oxide_ms_test_{}", rand::random::<u64>()));
        let storage = BotStorage::open(&dir, "ms_bot").await;

        let lua = Lua::new();
        let ox = lua.create_table().unwrap();
        let console: Arc<dyn BotConsole> = Arc::new(ScriptedConsole::new(vec!["2.5"], vec![]));
        register_prompt_and_setup_api(&lua, &ox, console, storage).unwrap();
        lua.globals().set("ox", ox).unwrap();

        let n: f64 = lua
            .load(r#"return ox.number({ prompt = "Delay?", min = 0.5, max = 5.0 })"#)
            .eval()
            .unwrap();
        assert!((n - 2.5).abs() < 1e-9);

        let chosen: Table = lua
            .load(
                r#"return ox.multi_select { prompt = "Modes?", options = { { label = "One", value = "one" }, "two" }, defaults = { "two" } }"#,
            )
            .eval()
            .unwrap();
        assert_eq!(chosen.get::<String>(1).unwrap(), "two");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
