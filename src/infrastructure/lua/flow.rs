//! Dialog Flow Engine and Finite State Machine (FSM) for step-by-step Lua bot dialogs.

use mlua::{Function, Lua, Table, Value};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Instant;

/// Helper to extract string from a Lua value (either String or Integer/Number).
fn value_to_string(val: Value) -> Result<String, mlua::Error> {
    match val {
        Value::String(s) => Ok(s.to_str()?.to_string()),
        Value::Integer(i) => Ok(i.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err(mlua::Error::RuntimeError(
            "expected string or number".to_string(),
        )),
    }
}

/// Helper to extract optional chat ID from Lua value.
fn value_to_chat_id(val: Option<Value>) -> Option<i64> {
    match val {
        Some(Value::Integer(i)) => Some(i),
        Some(Value::Number(n)) => Some(n as i64),
        _ => None,
    }
}

/// Helper to strictly extract a list of strings from a Lua sequence table.
fn extract_string_list(table: &Table, field_name: &str) -> Result<Vec<String>, mlua::Error> {
    let mut items = Vec::new();
    for val in table.sequence_values::<Value>() {
        let val = val?;
        match val {
            Value::String(s) => items.push(s.to_str()?.to_string()),
            other => {
                return Err(mlua::Error::RuntimeError(format!(
                    "expected string item in '{field_name}', got {}",
                    other.type_name()
                )));
            }
        }
    }
    Ok(items)
}

/// Configuration and state representation for a single flow step.
struct FlowStep {
    /// Pre-lowercased substring matchers for fast O(1) allocation-free matching.
    matchers_lower: Vec<String>,
    action: Function,
    next: Option<String>,
    on_timeout: Option<Function>,
    timeout_secs: Option<f64>,
}

/// Global pattern/substring matcher triggering across any step in the flow.
struct FlowGlobalMatcher {
    /// Pre-lowercased substring matcher.
    pattern_lower: String,
    action: Function,
}

/// Slash command route triggering across any step in the flow.
struct FlowCommandMatcher {
    commands: Vec<String>,
    action: Function,
}

/// Active session state for a specific chat dialog flow.
#[derive(Debug, Clone)]
struct ChatFlowSession {
    step: String,
    entered_at: Instant,
    generation: u64,
}

/// State machine coordinator for a dialog flow.
struct FlowCoordinator {
    name: String,
    target_chats: Option<Vec<i64>>,
    initial_step: RwLock<Option<String>>,
    sessions: RwLock<HashMap<i64, ChatFlowSession>>,
    default_timeout: Option<f64>,
    steps: RwLock<HashMap<String, FlowStep>>,
    globals: RwLock<Vec<FlowGlobalMatcher>>,
    commands: RwLock<Vec<FlowCommandMatcher>>,
}

impl FlowCoordinator {
    fn get_or_init_session(&self, chat_id: i64) -> (String, Instant, u64) {
        let init = self
            .initial_step
            .read()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_default();
        if let Ok(mut map) = self.sessions.write() {
            let session = map.entry(chat_id).or_insert_with(|| ChatFlowSession {
                step: init,
                entered_at: Instant::now(),
                generation: 0,
            });
            (session.step.clone(), session.entered_at, session.generation)
        } else {
            (init, Instant::now(), 0)
        }
    }

    fn current_generation(&self, chat_id: i64) -> Option<u64> {
        self.sessions
            .read()
            .ok()
            .and_then(|map| map.get(&chat_id).map(|s| s.generation))
    }

    fn set_step(&self, chat_id: i64, step: String) {
        if let Ok(mut map) = self.sessions.write() {
            let next_gen = map.get(&chat_id).map(|s| s.generation + 1).unwrap_or(1);
            let now = Instant::now();
            map.insert(
                chat_id,
                ChatFlowSession {
                    step,
                    entered_at: now,
                    generation: next_gen,
                },
            );
        }
    }

    fn set_step_broadcast(&self, step: String) {
        if let Ok(mut map) = self.sessions.write() {
            let now = Instant::now();
            let gen0 = map.get(&0).map(|s| s.generation + 1).unwrap_or(1);
            map.insert(
                0,
                ChatFlowSession {
                    step: step.clone(),
                    entered_at: now,
                    generation: gen0,
                },
            );
            for s in map.values_mut() {
                s.step = step.clone();
                s.entered_at = now;
                s.generation += 1;
            }
        }
    }

    fn current_step_name(&self, chat_id: i64) -> Option<String> {
        if let Ok(map) = self.sessions.read()
            && let Some(s) = map.get(&chat_id)
        {
            return Some(s.step.clone());
        }
        self.initial_step.read().ok().and_then(|g| g.clone())
    }
}

const FLOW_SELF_MARKER: &str = "__oxide_flow";

fn is_flow_self(val: &Value) -> bool {
    matches!(
        val,
        Value::Table(t) if t.raw_get::<Option<bool>>(FLOW_SELF_MARKER).ok().flatten() == Some(true)
    )
}

/// Unpacks optional self-table argument for colon (`flow:method`) and dot (`flow.method`) syntax.
fn shift_flow_args(
    a1: Value,
    a2: Option<Value>,
    a3: Option<Value>,
) -> (Value, Option<Value>, Option<Value>) {
    if is_flow_self(&a1) {
        (a2.unwrap_or(Value::Nil), a3, None)
    } else {
        (a1, a2, a3)
    }
}

fn build_context(
    lua: &Lua,
    coord: &Arc<FlowCoordinator>,
    chat_id: i64,
    active_step: &str,
    ctx_data_sub: &Table,
) -> Result<Table, mlua::Error> {
    let ctx = lua.create_table()?;
    ctx.set("step", active_step)?;
    ctx.set("current_step", active_step)?;
    ctx.set("data", ctx_data_sub.clone())?;

    let coord_ctx = Arc::clone(coord);
    let go_to = lua.create_function(move |_, (arg1, arg2): (Value, Option<Value>)| {
        let target_step = match (arg1, arg2) {
            (Value::Table(_), Some(s)) => value_to_string(s)?,
            (s, _) => value_to_string(s)?,
        };
        coord_ctx.set_step(chat_id, target_step);
        Ok(())
    })?;
    ctx.set("go_to", go_to)?;

    let coord_ctx_reset = Arc::clone(coord);
    let reset = lua.create_function(move |_, _: Option<Value>| {
        let init = coord_ctx_reset
            .initial_step
            .read()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_default();
        coord_ctx_reset.set_step(chat_id, init);
        Ok(())
    })?;
    ctx.set("reset", reset)?;

    let data_get = ctx_data_sub.clone();
    let get_fn = lua.create_function(
        move |_, (a1, a2, a3): (Value, Option<Value>, Option<Value>)| {
            let (key, default) = match (a1, a2, a3) {
                (Value::Table(_), Some(k), def) => (value_to_string(k)?, def),
                (k, def, _) => (value_to_string(k)?, def),
            };
            let val: Value = data_get.get(key.as_str()).unwrap_or(Value::Nil);
            if val == Value::Nil {
                Ok(default.unwrap_or(Value::Nil))
            } else {
                Ok(val)
            }
        },
    )?;
    ctx.set("get", get_fn)?;

    let data_set = ctx_data_sub.clone();
    let set_fn = lua.create_function(
        move |_, (a1, a2, a3): (Value, Option<Value>, Option<Value>)| {
            let (key, val) = match (a1, a2, a3) {
                (Value::Table(_), Some(k), Some(v)) => (value_to_string(k)?, v),
                (k, Some(v), _) => (value_to_string(k)?, v),
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "ctx:set requires key and value".into(),
                    ));
                }
            };
            data_set.set(key, val)?;
            Ok(())
        },
    )?;
    ctx.set("set", set_fn)?;

    Ok(ctx)
}

fn build_flow_filter_table(
    lua: &Lua,
    options_val: Option<&Table>,
    target_chats: Option<&Vec<i64>>,
) -> Result<Table, mlua::Error> {
    let filter_table = lua.create_table()?;
    if let Some(opts) = options_val {
        if opts.contains_key("chats")? {
            filter_table.set("chats", opts.get::<Value>("chats")?)?;
        } else if opts.contains_key("chat")? {
            filter_table.set("chats", opts.get::<Value>("chat")?)?;
        } else if let Some(chats) = target_chats {
            if chats.len() == 1 {
                filter_table.set("chats", chats[0])?;
            } else {
                let t = lua.create_table()?;
                for (i, c) in chats.iter().enumerate() {
                    t.set(i + 1, *c)?;
                }
                filter_table.set("chats", t)?;
            }
        }
        if opts.contains_key("senders")? {
            filter_table.set("senders", opts.get::<Value>("senders")?)?;
        }
        if opts.contains_key("incoming")? {
            filter_table.set("incoming", opts.get::<bool>("incoming")?)?;
        } else if !opts.contains_key("outgoing")? {
            filter_table.set("incoming", true)?;
        }
        for bool_key in ["outgoing", "private", "group", "channel"] {
            if opts.contains_key(bool_key)? {
                filter_table.set(bool_key, opts.get::<bool>(bool_key)?)?;
            }
        }
        if opts.contains_key("has_text")? {
            filter_table.set("has_text", opts.get::<bool>("has_text")?)?;
        } else {
            filter_table.set("has_text", true)?;
        }
    } else {
        filter_table.set("incoming", true)?;
        filter_table.set("has_text", true)?;
    }
    Ok(filter_table)
}

fn register_flow_methods(
    lua: &Lua,
    flow_table: &Table,
    coordinator: &Arc<FlowCoordinator>,
) -> Result<(), mlua::Error> {
    flow_table.raw_set(FLOW_SELF_MARKER, true)?;
    // flow:step(name, config)
    let coord_step = Arc::clone(coordinator);
    let step_fn = lua.create_function(
        move |_, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
            let (name_val, cfg_opt, _) = shift_flow_args(arg1, arg2, arg3);
            let Some(Value::Table(config)) = cfg_opt else {
                return Err(mlua::Error::RuntimeError(
                    "flow:step requires step_name (string) and config (table)".into(),
                ));
            };
            let step_name = value_to_string(name_val)?;
            let action: Function = config.get("action").map_err(|_| {
                mlua::Error::RuntimeError(format!(
                    "flow step '{step_name}' missing required 'action' function"
                ))
            })?;
            let next: Option<String> = config.get("next")?;
            let on_timeout: Option<Function> = config.get("on_timeout")?;
            let timeout_secs: Option<f64> = config.get("timeout")?;

            let mut matchers_lower = Vec::new();
            if let Ok(s) = config.get::<String>("match") {
                matchers_lower.push(s.to_lowercase());
            } else if let Ok(t) = config.get::<Table>("match") {
                for m in extract_string_list(&t, "match")? {
                    matchers_lower.push(m.to_lowercase());
                }
            }
            if let Ok(s) = config.get::<String>("commands") {
                let clean = s.trim_start_matches('/').to_lowercase();
                matchers_lower.push(clean.clone());
                matchers_lower.push(format!("/{clean}"));
            } else if let Ok(t) = config.get::<Table>("commands") {
                for c in extract_string_list(&t, "commands")? {
                    let clean = c.trim_start_matches('/').to_lowercase();
                    matchers_lower.push(clean.clone());
                    matchers_lower.push(format!("/{clean}"));
                }
            }
            if let Ok(p) = config.get::<String>("pattern") {
                matchers_lower.push(p.to_lowercase());
            }

            if let Ok(mut initial) = coord_step.initial_step.write()
                && initial.is_none()
            {
                *initial = Some(step_name.clone());
            }
            if let Ok(mut map) = coord_step.steps.write() {
                map.insert(
                    step_name,
                    FlowStep {
                        matchers_lower,
                        action,
                        next,
                        on_timeout,
                        timeout_secs,
                    },
                );
            }
            Ok(())
        },
    )?;
    flow_table.set("step", step_fn)?;

    // flow:command(name_or_list, action)
    let coord_cmd = Arc::clone(coordinator);
    let cmd_fn = lua.create_function(
        move |_, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
            let (cmd_val, action_opt, _) = shift_flow_args(arg1, arg2, arg3);
            let Some(Value::Function(action)) = action_opt else {
                return Err(mlua::Error::RuntimeError(
                    "flow:command requires command name and action function".into(),
                ));
            };
            let mut cmd_list = Vec::new();
            match cmd_val {
                Value::String(s) => {
                    cmd_list.push(s.to_str()?.trim_start_matches('/').to_lowercase());
                }
                Value::Table(t) => {
                    for item in extract_string_list(&t, "command")? {
                        cmd_list.push(item.trim_start_matches('/').to_lowercase());
                    }
                }
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "flow:command expects command name (string) or table of names".into(),
                    ));
                }
            }
            if let Ok(mut cmds) = coord_cmd.commands.write() {
                cmds.push(FlowCommandMatcher {
                    commands: cmd_list,
                    action,
                });
            }
            Ok(())
        },
    )?;
    flow_table.set("command", cmd_fn)?;

    // flow:on(pattern, action)
    let coord_global = Arc::clone(coordinator);
    let on_fn = lua.create_function(
        move |_, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
            let (pattern_val, action_opt, _) = shift_flow_args(arg1, arg2, arg3);
            let Some(Value::Function(action)) = action_opt else {
                return Err(mlua::Error::RuntimeError(
                    "flow:on requires pattern and action function".into(),
                ));
            };
            let patterns = match pattern_val {
                Value::String(s) => vec![s.to_str()?.to_string()],
                Value::Table(t) => extract_string_list(&t, "on")?,
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "flow:on pattern must be a string or array of strings".into(),
                    ));
                }
            };
            if let Ok(mut list) = coord_global.globals.write() {
                for pattern in patterns {
                    list.push(FlowGlobalMatcher {
                        pattern_lower: pattern.to_lowercase(),
                        action: action.clone(),
                    });
                }
            }
            Ok(())
        },
    )?;
    flow_table.set("on", on_fn)?;

    // flow:go_to(step_name, [chat_id])
    let coord_goto = Arc::clone(coordinator);
    let go_to_fn = lua.create_function(
        move |_, (arg1, arg2, arg3): (Value, Option<Value>, Option<Value>)| {
            let (s_val, chat_val, _) = shift_flow_args(arg1, arg2, arg3);
            let step_name = value_to_string(s_val)?;
            if let Some(chat_id) = value_to_chat_id(chat_val) {
                coord_goto.set_step(chat_id, step_name);
            } else {
                coord_goto.set_step_broadcast(step_name);
            }
            Ok(())
        },
    )?;
    flow_table.set("go_to", go_to_fn)?;

    // flow:reset([chat_id])
    let coord_reset = Arc::clone(coordinator);
    let reset_fn =
        lua.create_function(move |_, (arg1, arg2): (Option<Value>, Option<Value>)| {
            let opt_chat = match (arg1, arg2) {
                (Some(ref first), chat_val) if is_flow_self(first) => value_to_chat_id(chat_val),
                (chat_val, _) => value_to_chat_id(chat_val),
            };
            let initial = coord_reset
                .initial_step
                .read()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_default();
            if let Some(chat_id) = opt_chat {
                coord_reset.set_step(chat_id, initial);
            } else {
                coord_reset.set_step_broadcast(initial);
            }
            Ok(())
        })?;
    flow_table.set("reset", reset_fn)?;

    // flow:current_step([chat_id])
    let coord_cur = Arc::clone(coordinator);
    let cur_fn = lua.create_function(
        move |lua_ctx, (arg1, arg2): (Option<Value>, Option<Value>)| {
            let opt_chat = match (arg1, arg2) {
                (Some(ref first), chat_val) if is_flow_self(first) => value_to_chat_id(chat_val),
                (chat_val, _) => value_to_chat_id(chat_val),
            };
            let chat = opt_chat.unwrap_or(0);
            if let Some(s) = coord_cur.current_step_name(chat) {
                Ok(Value::String(lua_ctx.create_string(&s)?))
            } else {
                Ok(Value::Nil)
            }
        },
    )?;
    flow_table.set("current_step", cur_fn)?;

    Ok(())
}

async fn dispatch_flow_event(
    lua: &Lua,
    coord: &Arc<FlowCoordinator>,
    ctx_data_sub: &Table,
    event_table: Table,
) -> Result<(), mlua::Error> {
    let text: String = event_table.get("text")?;
    let chat_id: i64 = event_table.get("chat_id")?;
    let text_lower = text.to_lowercase();

    // 1. Check command routes
    let (cmd_name, _) = crate::infrastructure::lua::stdlib::extract_command(&text);
    if let Some(cmd) = cmd_name {
        let matched_cmd = coord.commands.read().ok().and_then(|cmds| {
            cmds.iter()
                .find(|c| c.commands.iter().any(|name| name == &cmd))
                .map(|c| c.action.clone())
        });

        if let Some(cmd_action) = matched_cmd {
            let (active_step_name, _, _) = coord.get_or_init_session(chat_id);
            let ctx = build_context(lua, coord, chat_id, &active_step_name, ctx_data_sub)?;
            let result_val: Value = cmd_action.call_async((event_table.clone(), ctx)).await?;
            if let Value::String(s) = result_val {
                let target = s.to_str()?.to_string();
                tracing::info!(
                    target: "oxidegram",
                    "[FLOW] [{}] Command /{cmd} -> step {target}",
                    coord.name
                );
                coord.set_step(chat_id, target);
            }
            return Ok(());
        }
    }

    // 2. Check global matchers
    let matched_global = coord.globals.read().ok().and_then(|globals| {
        globals
            .iter()
            .find(|g| text_lower.contains(&g.pattern_lower))
            .map(|g| g.action.clone())
    });

    if let Some(global_action) = matched_global {
        let active_step_name = coord.current_step_name(chat_id).unwrap_or_default();
        let ctx = build_context(lua, coord, chat_id, &active_step_name, ctx_data_sub)?;
        let result_val: Value = global_action.call_async((event_table.clone(), ctx)).await?;
        if let Value::String(s) = result_val {
            coord.set_step(chat_id, s.to_str()?.to_string());
        }
        return Ok(());
    }

    // 3. Resolve active step
    let (active_step_name, entered_at, pre_gen) = coord.get_or_init_session(chat_id);
    if active_step_name.is_empty() {
        return Ok(());
    }

    let step_details = coord.steps.read().ok().and_then(|steps| {
        steps.get(&active_step_name).map(|s| {
            (
                s.matchers_lower.clone(),
                s.action.clone(),
                s.next.clone(),
                s.on_timeout.clone(),
                s.timeout_secs.or(coord.default_timeout),
            )
        })
    });

    let Some((matchers_lower, action, next, on_timeout, timeout_secs)) = step_details else {
        return Ok(());
    };

    // Check step timeout
    let is_timed_out = timeout_secs
        .map(|limit| Instant::now().duration_since(entered_at).as_secs_f64() > limit)
        .unwrap_or(false);

    if is_timed_out {
        let gen_before_timeout = coord.current_generation(chat_id).unwrap_or(pre_gen);
        if let Some(to_cb) = on_timeout {
            let ctx_tbl = build_context(lua, coord, chat_id, &active_step_name, ctx_data_sub)?;
            let _ = to_cb.call_async::<()>(ctx_tbl).await;
        }
        if coord.current_generation(chat_id) == Some(gen_before_timeout) {
            let init = coord
                .initial_step
                .read()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_default();
            coord.set_step(chat_id, init);
        }
        return Ok(());
    }

    // Check matchers and execute step action
    let matches =
        matchers_lower.is_empty() || matchers_lower.iter().any(|m| text_lower.contains(m));
    if matches {
        let ctx = build_context(lua, coord, chat_id, &active_step_name, ctx_data_sub)?;
        let result_val: Value = action.call_async((event_table, ctx)).await?;

        let transition_step = match result_val {
            Value::String(s) => Some(s.to_str()?.to_string()),
            _ => next,
        };

        if let Some(target) = transition_step {
            tracing::info!(
                target: "oxidegram",
                "[FLOW] [{}] Step: {} -> {}",
                coord.name,
                active_step_name,
                target
            );
            coord.set_step(chat_id, target);
        } else if coord.current_generation(chat_id) == Some(pre_gen) {
            coord.set_step(chat_id, active_step_name);
        }
    }

    Ok(())
}

fn build_flow_instance(
    lua_outer: &Lua,
    flow_name: String,
    options_val: Option<Table>,
) -> Result<Table, mlua::Error> {
    let mut target_chats: Option<Vec<i64>> = None;
    let mut default_timeout: Option<f64> = None;
    let mut initial_step: Option<String> = None;

    if let Some(ref opts) = options_val {
        if let Ok(chat_id) = opts
            .get::<i64>("chats")
            .or_else(|_| opts.get::<i64>("chat"))
            .or_else(|_| opts.get::<i64>("chat_id"))
            .or_else(|_| opts.get::<i64>("target_chat"))
        {
            target_chats = Some(vec![chat_id]);
        } else if let Ok(chats_table) = opts
            .get::<Table>("chats")
            .or_else(|_| opts.get::<Table>("target_chats"))
        {
            target_chats = Some(
                chats_table
                    .sequence_values::<i64>()
                    .collect::<Result<Vec<_>, _>>()?,
            );
        }
        default_timeout = opts.get::<Option<f64>>("timeout")?;
        initial_step = opts.get::<Option<String>>("initial")?;
    }

    let coordinator = Arc::new(FlowCoordinator {
        name: flow_name.clone(),
        target_chats,
        initial_step: RwLock::new(initial_step),
        sessions: RwLock::new(HashMap::new()),
        default_timeout,
        steps: RwLock::new(HashMap::new()),
        globals: RwLock::new(Vec::new()),
        commands: RwLock::new(Vec::new()),
    });

    let flow_table = lua_outer.create_table()?;
    flow_table.set("name", flow_name)?;
    let ctx_data = lua_outer.create_table()?;
    flow_table.set("data", ctx_data.clone())?;

    register_flow_methods(lua_outer, &flow_table, &coordinator)?;

    let filter_table = build_flow_filter_table(
        lua_outer,
        options_val.as_ref(),
        coordinator.target_chats.as_ref(),
    )?;

    let coord_disp = Arc::clone(&coordinator);
    let dispatch_fn = lua_outer.create_async_function(move |lua, event_table: Table| {
        let coord = Arc::clone(&coord_disp);
        let data_sub = ctx_data.clone();
        async move { dispatch_flow_event(&lua, &coord, &data_sub, event_table).await }
    })?;

    let on_message_reg: Function = lua_outer.globals().get::<Table>("ox")?.get("on_message")?;
    on_message_reg.call::<()>((filter_table, dispatch_fn))?;

    Ok(flow_table)
}

/// Registers the `ox.flow(name, [options])` and `ox.chat(chat_id, [options])` constructors in Lua.
pub fn register_flow_api(lua: &Lua, ox_table: &Table) -> Result<(), mlua::Error> {
    let flow_constructor = lua.create_function(
        |lua_outer, (flow_name, options_val): (String, Option<Table>)| {
            build_flow_instance(lua_outer, flow_name, options_val)
        },
    )?;
    ox_table.set("flow", flow_constructor)?;

    let chat_constructor = lua.create_function(
        |lua_outer, (arg1, options_opt): (Value, Option<Table>)| match arg1 {
            Value::Integer(chat_id) => {
                let opts = options_opt.unwrap_or(lua_outer.create_table()?);
                if !opts.contains_key("chats")? && !opts.contains_key("chat")? {
                    opts.set("chats", chat_id)?;
                }
                let name: String = opts
                    .get::<Option<String>>("name")?
                    .unwrap_or_else(|| format!("chat_{chat_id}"));
                build_flow_instance(lua_outer, name, Some(opts))
            }
            Value::Number(chat_num) => {
                let chat_id = chat_num as i64;
                let opts = options_opt.unwrap_or(lua_outer.create_table()?);
                if !opts.contains_key("chats")? && !opts.contains_key("chat")? {
                    opts.set("chats", chat_id)?;
                }
                let name: String = opts
                    .get::<Option<String>>("name")?
                    .unwrap_or_else(|| format!("chat_{chat_id}"));
                build_flow_instance(lua_outer, name, Some(opts))
            }
            Value::Table(tbl) => {
                let name: String = tbl
                    .get::<Option<String>>("name")?
                    .unwrap_or_else(|| "chat".to_string());
                build_flow_instance(lua_outer, name, Some(tbl))
            }
            _ => Err(mlua::Error::RuntimeError(
                "ox.chat expects chat_id (integer) or options table".into(),
            )),
        },
    )?;
    ox_table.set("chat", chat_constructor)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_flow_registration() {
        let lua = Lua::new();
        let ox = lua.create_table().unwrap();

        // Mock on_message
        ox.set(
            "on_message",
            lua.create_function(|_, (_filter, _cb): (Table, Function)| Ok(()))
                .unwrap(),
        )
        .unwrap();

        register_flow_api(&lua, &ox).unwrap();
        lua.globals().set("ox", ox).unwrap();

        let flow: Table = lua
            .load(r#"return ox.flow("test_dialog", { timeout = 30 })"#)
            .eval()
            .unwrap();

        assert_eq!(flow.get::<String>("name").unwrap(), "test_dialog");
    }

    #[test]
    fn test_flow_colon_and_dot_method_calls() {
        let lua = Lua::new();
        let ox = lua.create_table().unwrap();

        ox.set(
            "on_message",
            lua.create_function(|_, (_filter, _cb): (Table, Function)| Ok(()))
                .unwrap(),
        )
        .unwrap();

        register_flow_api(&lua, &ox).unwrap();
        lua.globals().set("ox", ox).unwrap();

        let script = r#"
            local dialog = ox.flow("rating_bot", { timeout = 60 })

            -- Method call with colon syntax (user's exact scenario)
            dialog:step("menu", {
                match = "Меню:",
                action = function(event, ctx)
                    ctx:go_to("rate")
                    return "rate"
                end
            })

            -- Method call with dot syntax
            dialog.step("rate", {
                match = "Оценить",
                action = function(event, ctx)
                    ctx.reset()
                    return "menu"
                end
            })

            -- on with colon and string
            dialog:on("stop", function(event)
                dialog:reset()
            end)

            -- on with dot and table of strings
            dialog.on({ "cancel", "exit" }, function(event)
                dialog.reset()
            end)

            -- State inspection and transition
            assert(dialog:current_step() == "menu")
            dialog:go_to("rate")
            assert(dialog:current_step() == "rate")
            dialog:reset()
            assert(dialog:current_step() == "menu")

            -- Dot syntax for navigation
            dialog.go_to("rate", 12345)
            assert(dialog.current_step(12345) == "rate")
            dialog.reset(12345)
            assert(dialog.current_step(12345) == "menu")

            return true
        "#;

        let res: bool = lua.load(script).eval().unwrap();
        assert!(res);
    }

    #[test]
    fn test_flow_commands_and_on_helpers() {
        let lua = Lua::new();
        let ox = lua.create_table().unwrap();

        ox.set(
            "on_message",
            lua.create_function(|_, (_filter, _cb): (Table, Function)| Ok(()))
                .unwrap(),
        )
        .unwrap();

        register_flow_api(&lua, &ox).unwrap();
        lua.globals().set("ox", ox).unwrap();

        let script = r#"
            local bot = ox.flow("assistant", { private = true })

            -- Command routing
            bot:command("start", function(event, ctx)
                ctx:set("started", true)
                return "onboarding"
            end)

            bot:command({ "help", "info" }, function(event, ctx)
                return "help"
            end)

            -- Global pattern / filter handler with :on
            bot:on("cancel", function(event, ctx)
                ctx:reset()
            end)

            -- Steps
            bot:step("onboarding", {
                action = function(event, ctx)
                    return "done"
                end
            })

            assert(bot.name == "assistant")
            assert(bot.data ~= nil)
            return true
        "#;

        let res: bool = lua.load(script).eval().unwrap();
        assert!(res);
    }

    #[tokio::test]
    async fn test_flow_ctx_goto_reset_and_current_step_preserved() {
        let lua = Lua::new();
        let ox = lua.create_table().unwrap();

        let captured_handler: Arc<std::sync::Mutex<Option<Function>>> =
            Arc::new(std::sync::Mutex::new(None));
        let ch_clone = Arc::clone(&captured_handler);

        ox.set(
            "on_message",
            lua.create_function(move |_, (_filter, cb): (Table, Function)| {
                *ch_clone.lock().unwrap() = Some(cb);
                Ok(())
            })
            .unwrap(),
        )
        .unwrap();

        register_flow_api(&lua, &ox).unwrap();
        lua.globals().set("ox", ox).unwrap();

        let script = r#"
            local flow = ox.flow("preserve_test")
            flow:step("first", {
                action = function(event, ctx)
                    assert(ctx.current_step == "first")
                    assert(ctx.step == "first")
                    ctx:go_to("second")
                    -- Intentionally return nil instead of string
                end
            })
            flow:step("second", {
                action = function(event, ctx)
                    assert(ctx.current_step == "second")
                    ctx:reset()
                    -- Intentionally return nil
                end
            })
            return flow
        "#;

        let flow: Table = lua.load(script).eval().unwrap();
        let handler = captured_handler.lock().unwrap().take().unwrap();

        let ev1 = lua.create_table().unwrap();
        ev1.set("text", "hi").unwrap();
        ev1.set("chat_id", 777i64).unwrap();
        handler.call_async::<()>(ev1).await.unwrap();

        let step_after_first: String = flow
            .get::<Function>("current_step")
            .unwrap()
            .call((&flow, 777i64))
            .unwrap();
        assert_eq!(step_after_first, "second");

        let ev2 = lua.create_table().unwrap();
        ev2.set("text", "next").unwrap();
        ev2.set("chat_id", 777i64).unwrap();
        handler.call_async::<()>(ev2).await.unwrap();

        let step_after_second: String = flow
            .get::<Function>("current_step")
            .unwrap()
            .call((&flow, 777i64))
            .unwrap();
        assert_eq!(step_after_second, "first");
    }

    #[test]
    fn test_ox_chat_shortcut_registers_filtered_flow() {
        let lua = Lua::new();
        let ox = lua.create_table().unwrap();

        let captured_filter = Arc::new(std::sync::Mutex::new(None::<i64>));
        let cf_clone = Arc::clone(&captured_filter);
        ox.set(
            "on_message",
            lua.create_function(move |_, (filter, _cb): (Table, Function)| {
                *cf_clone.lock().unwrap() = filter.get::<Option<i64>>("chats").ok().flatten();
                Ok(())
            })
            .unwrap(),
        )
        .unwrap();

        register_flow_api(&lua, &ox).unwrap();
        lua.globals().set("ox", ox).unwrap();

        let script = r#"
            local bot = ox.chat(5368542790, { timeout = 30 })
            bot:on("hello", function(event) end)
            return bot.name
        "#;
        let name: String = lua.load(script).eval().unwrap();
        assert_eq!(name, "chat_5368542790");
        assert_eq!(*captured_filter.lock().unwrap(), Some(5368542790));
    }
}
