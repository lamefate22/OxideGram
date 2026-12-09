//! Interactive Dry-Run Bot Simulator for testing bot scripts without Telegram MTProto connections.

use crate::application::automation::BotConsole;
use crate::domain::automation::{
    BotButton, ButtonKind, ChatType, FilterMatchResult, KeyboardRow, MessageContext, MessageMarkup,
};
use crate::domain::types::{ChatId, SenderId};
use crate::errors::{OxideError, ScriptError};
use crate::infrastructure::IO_TIMEOUT;
use crate::infrastructure::lua::api::{
    RegisteredHandler, TimerHub, create_event_table, register_ox_table,
};
use crate::infrastructure::lua::backend::{SimulatorBackend, TelegramBackend};
use crate::infrastructure::lua::hot_reload::ScriptHotReloader;
use crate::infrastructure::lua::storage::BotStorage;
use mlua::{Function, Lua, RegistryKey};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock, watch};
use tracing::info;

/// Simulator engine managing mock event dispatching and interactive terminal REPL.
pub struct BotSimulator {
    pub lua: Lua,
    pub script_path: PathBuf,
    pub handlers: Arc<Mutex<Vec<RegisteredHandler>>>,
    pub active_markup: Arc<RwLock<MessageMarkup>>,
    pub active_chat_id: Arc<RwLock<i64>>,
    pub backend: Arc<dyn TelegramBackend>,
    stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    timer_hub: Arc<TimerHub>,
    timer_rx: tokio::sync::mpsc::Receiver<Arc<RegistryKey>>,
    console: Arc<dyn BotConsole>,
    storage: BotStorage,
}

impl BotSimulator {
    /// Creates a new `BotSimulator` for the target `.lua` script file.
    pub async fn new<P: AsRef<Path>>(
        script_path: P,
        console: Arc<dyn BotConsole>,
    ) -> Result<Self, OxideError> {
        let path = script_path.as_ref().to_path_buf();
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("sim_default");

        let storage = BotStorage::open("data/storage", &format!("sim_{stem}")).await;
        let (stop_tx, stop_rx) = watch::channel(false);
        let (timer_tx, timer_rx) = tokio::sync::mpsc::channel(100);
        let timer_hub = Arc::new(TimerHub::new(timer_tx));
        let active_markup = Arc::new(RwLock::new(MessageMarkup::default()));
        let backend: Arc<dyn TelegramBackend> = Arc::new(SimulatorBackend::new());

        Ok(Self {
            lua: Lua::new(),
            script_path: path,
            handlers: Arc::new(Mutex::new(Vec::new())),
            active_markup,
            active_chat_id: Arc::new(RwLock::new(6015596466)),
            backend,
            stop_tx,
            stop_rx,
            timer_hub,
            timer_rx,
            console,
            storage,
        })
    }

    /// Loads the bot script and registers unified `ox.*` APIs using `SimulatorBackend`.
    pub async fn load_script(&mut self) -> Result<(), OxideError> {
        let content =
            tokio::time::timeout(IO_TIMEOUT, tokio::fs::read_to_string(&self.script_path))
                .await
                .map_err(|_| ScriptError::Timeout("Read script timed out".into()))?
                .map_err(|source| ScriptError::ScriptIo {
                    path: self.script_path.clone(),
                    source,
                })?;

        register_ox_table(
            &self.lua,
            Arc::clone(&self.backend),
            Arc::clone(&self.handlers),
            Arc::clone(&self.console),
            self.stop_tx.clone(),
            Arc::clone(&self.timer_hub),
            self.storage.clone(),
        )?;

        self.lua
            .load(&content)
            .exec()
            .map_err(ScriptError::LuaError)?;

        if let Err(e) = self.storage.flush_if_dirty().await {
            tracing::warn!(error = %e, "Failed to persist startup configuration presets");
        }

        let count = self.handlers.lock().await.len();
        info!(
            path = %self.script_path.display(),
            handler_count = count,
            "Bot script loaded into simulator"
        );
        Ok(())
    }

    /// Dispatches a simulated incoming text message to all matching Lua handlers.
    pub async fn simulate_incoming(&self, text: &str) -> Result<(), OxideError> {
        let chat_id = *self.active_chat_id.read().await;
        let markup = self.active_markup.read().await.clone();

        let handlers_snapshot: Vec<RegisteredHandler> = {
            let handlers = self.handlers.lock().await;
            if handlers.is_empty() {
                return Ok(());
            }
            handlers.clone()
        };

        let context = MessageContext {
            text,
            chat_id: ChatId::new(chat_id),
            sender_id: SenderId::new(chat_id),
            incoming: true,
            chat_type: ChatType::Private,
        };

        for handler in handlers_snapshot {
            let match_result = if let Some(ref filter) = handler.filter {
                match filter.match_context(&context) {
                    Some(res) => res,
                    None => continue,
                }
            } else {
                FilterMatchResult::default()
            };

            let msg_id = rand::random::<u16>() as i32;
            let event = create_event_table(
                &self.lua,
                Arc::clone(&self.backend),
                msg_id,
                text,
                chat_id,
                chat_id,
                true,
                false,
                ChatType::Private,
                &markup,
                &match_result,
            )?;
            if let Ok(func) = self.lua.registry_value::<Function>(&handler.callback_key)
                && let Err(err) = func.call_async::<()>(event).await
            {
                println!("  \x1b[31m[HANDLER ERROR]\x1b[0m {err}");
            }
            if *self.stop_rx.borrow() {
                break;
            }
        }

        Ok(())
    }

    /// Runs the interactive terminal REPL loop.
    pub async fn run_loop(&mut self) -> Result<(), OxideError> {
        let bot_name = self
            .script_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();

        println!(
            "\n\x1b[1;36m========================================================================\x1b[0m"
        );
        println!("\x1b[1;36m  OXIDEGRAM DRY-RUN SIMULATOR (Offline Mock Environment)\x1b[0m");
        println!(
            "  Bot Script:  \x1b[33m{}\x1b[0m (Hot-Reload enabled)",
            self.script_path.display()
        );
        println!(
            "  Target Chat: \x1b[32m{}\x1b[0m",
            *self.active_chat_id.read().await
        );
        println!("\x1b[90m  Type message text to simulate incoming message from user/bot.");
        println!("  Commands: /click <text>, /buttons <b1,b2>, /chat <id>, /state, /exit\x1b[0m");
        println!(
            "\x1b[1;36m========================================================================\x1b[0m\n"
        );

        // Set up file watcher for Hot-Reload
        let mut hot_reloader = ScriptHotReloader::watch(Some(&self.script_path));

        let mut reader = tokio::io::BufReader::new(tokio::io::stdin());
        use tokio::io::AsyncBufReadExt;
        let mut stop_rx = self.stop_rx.clone();

        let loop_res: Result<(), OxideError> = async {
            loop {
                if *stop_rx.borrow() {
                    println!("\n[SIMULATOR] Bot event loop stopped.");
                    break;
                }

                tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_ok() && *stop_rx.borrow() {
                            println!("\n[SIMULATOR] Bot event loop stopped by Lua script.");
                            break;
                        }
                    }
                    Some(timer_key) = self.timer_rx.recv() => {
                        if let Ok(func) = self.lua.registry_value::<Function>(&timer_key)
                            && let Err(err) = func.call_async::<()>(()).await
                        {
                            println!("  \x1b[31m[TIMER ERROR]\x1b[0m {err}");
                        }
                    }
                    true = hot_reloader.wait_change() => {
                        println!("\n\x1b[33m[SIMULATOR HOT-RELOAD]\x1b[0m Reloading script...");
                        self.timer_hub.cancel_all();
                        while self.timer_rx.try_recv().is_ok() {}
                        self.handlers.lock().await.clear();
                        self.lua = Lua::new();
                        if let Err(e) = self.load_script().await {
                            println!("\x1b[31m[RELOAD ERROR]\x1b[0m {e}");
                        } else {
                            println!("\x1b[32m[RELOAD OK]\x1b[0m Script reloaded successfully.");
                        }
                    }
                    res = async {
                        use std::io::Write;
                        print!("\x1b[1;34m[Mock Chat]\x1b[0m > ");
                        let _ = std::io::stdout().flush();
                        let mut line = String::new();
                        reader.read_line(&mut line).await.map(|_| line)
                    } => {
                        let line = match res {
                            Ok(l) => l.trim().to_string(),
                            Err(_) => break,
                        };

                        if line.is_empty() {
                            continue;
                        }

                        if line == "/exit" || line == "/quit" {
                            println!("[SIMULATOR] Exiting simulator.");
                            break;
                        } else if line == "/help" {
                            println!("Commands:");
                            println!("  /click <text>            Simulate clicking a button");
                            println!("  /buttons <btn1>, <btn2>  Attach buttons to subsequent incoming messages");
                            println!("  /chat <id>               Change active chat ID");
                            println!("  /state                   View persistent ox.storage data");
                            println!("  /exit, /quit             Exit simulator");
                            continue;
                        } else if let Some(rest) = line.strip_prefix("/chat ") {
                            if let Ok(id) = rest.trim().parse::<i64>() {
                                *self.active_chat_id.write().await = id;
                                println!("Active chat ID changed to {id}");
                            } else {
                                println!("Invalid chat ID");
                            }
                            continue;
                        } else if let Some(rest) = line.strip_prefix("/buttons ") {
                            let btns: Vec<BotButton> = rest
                                .split(',')
                                .map(|b| BotButton::new(b.trim(), ButtonKind::Text))
                                .collect();
                            let count = btns.len();
                            *self.active_markup.write().await = MessageMarkup {
                                rows: vec![KeyboardRow { buttons: btns }],
                                is_inline: false,
                            };
                            println!("Active buttons set ({count} buttons). Next messages will include them.");
                            continue;
                        } else if line == "/state" {
                            let all = self.storage.get_all().await;
                            println!("Current ox.storage ({bot_name}):");
                            for (k, v) in all.iter() {
                                println!("  {k} = {v}");
                            }
                            continue;
                        } else if let Some(rest) = line.strip_prefix("/click ") {
                            let btn_query = rest.trim();
                            let chat_id = *self.active_chat_id.read().await;
                            let matched = self.active_markup.read().await.find_button(btn_query).map(|(_, _, b)| b.clone());
                            match matched {
                                Some(btn) => match btn.kind {
                                    ButtonKind::Callback(data) => {
                                        let ans = self.backend.click_button(chat_id, 0, &data, Some(&btn.text), None).await?;
                                        println!("Callback response: {:?}", ans.message);
                                    }
                                    ButtonKind::Url(url) => {
                                        println!("URL button opened: {url}");
                                    }
                                    _ => {
                                        println!("Simulating user click: \"{}\"", btn.text);
                                        self.simulate_incoming(&btn.text).await?;
                                    }
                                },
                                None => {
                                    println!("Simulating user click: \"{btn_query}\"");
                                    self.simulate_incoming(btn_query).await?;
                                }
                            }
                            continue;
                        }

                        // Regular simulated message
                        self.simulate_incoming(&line).await?;
                    }
                }
            }
            Ok(())
        }.await;

        self.timer_hub.cancel_all();
        loop_res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockConsole;
    impl BotConsole for MockConsole {
        fn ask_input(&self, _prompt: &str, default: Option<&str>) -> Result<String, String> {
            Ok(default.unwrap_or("default_val").to_string())
        }

        fn ask_select(
            &self,
            _prompt: &str,
            choices: Vec<String>,
            default: Option<&str>,
        ) -> Result<String, String> {
            Ok(default.unwrap_or(&choices[0]).to_string())
        }

        fn ask_confirm(&self, _prompt: &str, default: Option<bool>) -> Result<bool, String> {
            Ok(default.unwrap_or(true))
        }

        fn ask_file(
            &self,
            _prompt: &str,
            default: Option<&str>,
            _must_exist: bool,
            _allowed_extensions: Option<Vec<String>>,
        ) -> Result<String, String> {
            Ok(default.unwrap_or("test.txt").to_string())
        }
    }

    #[tokio::test]
    async fn test_simulator_ox_select_and_confirm() {
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("test_sim_select.lua");
        std::fs::write(&script_path, "ox.on_message(function(e) end)").unwrap();

        let console = Arc::new(MockConsole);
        let mut sim = BotSimulator::new(&script_path, console).await.unwrap();
        sim.load_script().await.unwrap();

        // 1. ox.select with string array
        let res: String = sim
            .lua
            .load(r#"return ox.select("Mode?", { "text", "grades" }, "grades")"#)
            .eval()
            .unwrap();
        assert_eq!(res, "grades");

        // 1b. ox.select with named table syntax
        let res_named: String = sim
            .lua
            .load(
                r#"return ox.select { prompt = "Working mode?", options = { "text", "grade" }, default = "text" }"#,
            )
            .eval()
            .unwrap();
        assert_eq!(res_named, "text");

        // 2. ox.select with table items { label, value }
        let res: String = sim
            .lua
            .load(
                r#"return ox.select("Mode?", { { label = "Text Msg", value = "txt" }, { label = "Grade Spam", value = "grd" } }, "txt")"#,
            )
            .eval()
            .unwrap();
        assert_eq!(res, "txt");

        // 3. ox.confirm
        let res: bool = sim
            .lua
            .load(r#"return ox.confirm("Delete?", false)"#)
            .eval()
            .unwrap();
        assert!(!res);

        // 3b. ox.confirm with named table
        let res_named_conf: bool = sim
            .lua
            .load(r#"return ox.confirm { prompt = "Delete?", default = false }"#)
            .eval()
            .unwrap();
        assert!(!res_named_conf);

        // 4. ox.input with default string and table
        let res: String = sim
            .lua
            .load(r#"return ox.input("Mode?", "text")"#)
            .eval()
            .unwrap();
        assert_eq!(res, "text");

        let res_tbl: String = sim
            .lua
            .load(r#"return ox.input { prompt = "Mode?", default = "text_named" }"#)
            .eval()
            .unwrap();
        assert_eq!(res_tbl, "text_named");

        // 5. ox.file
        let file_res: String = sim
            .lua
            .load(r#"return ox.file("Path?", { default = "config.json", must_exist = false })"#)
            .eval()
            .unwrap();
        assert_eq!(file_res, "config.json");

        // 6. ox.log dot and colon syntax
        sim.lua
            .load(r#"ox.log.info("dot log"); ox.log:info("colon log")"#)
            .exec()
            .unwrap();
    }

    #[tokio::test]
    async fn test_simulator_event_colon_syntax() {
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("test_sim_colon.lua");
        let script = r#"
            local handled = false
            ox.on_message(function(event)
                -- Colon method invocation
                event:reply("hello")
                event:edit("new text")
                event:react("👍")
                event:pin()
                event:delete()

                -- Named table syntax
                event:reply { text = "table reply", delay = 0.01 }
                event:edit { text = "table edit" }
                event:react { emoji = "🔥" }
                event:pin { delay = 0.01 }
                event:delete { delay = 0.01 }

                -- Standalone ox functions with named table syntax
                ox.send_message { chat_id = 12345, text = "hi named" }
                ox.send_image { chat_id = 12345, path = "pic.png", caption = "photo" }

                handled = true
            end)
            return true
        "#;
        std::fs::write(&script_path, script).unwrap();

        let console = Arc::new(MockConsole);
        let mut sim = BotSimulator::new(&script_path, console).await.unwrap();
        sim.load_script().await.unwrap();

        // Simulate incoming message
        sim.simulate_incoming("test message").await.unwrap();
    }

    #[tokio::test]
    async fn test_pocelyikin_script_in_simulator() {
        let console = Arc::new(MockConsole);
        let mut sim = BotSimulator::new("data/bots/pocelyikin.lua", console)
            .await
            .unwrap();
        sim.load_script().await.unwrap();
        assert_eq!(sim.handlers.lock().await.len(), 1);
        sim.simulate_incoming("Теперь поставьте").await.unwrap();
    }

    #[tokio::test]
    async fn test_simulator_event_click_callback_data() {
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("test_sim_click_cb.lua");
        let script = r#"
            ox.on_message(function(event)
                -- 1. Click with explicit data table
                local res1 = event:click { data = '{"com":"START_DIAL_POST","data":"1108360"}' }
                assert(res1 == '{"com":"START_DIAL_POST","data":"1108360"}')

                -- 2. Click with click_button alias
                local res2 = event:click_button('{"com":"START_DIAL_POST","data":"1108360"}')
                assert(res2 == '{"com":"START_DIAL_POST","data":"1108360"}')

                -- 3. Click with JSON string directly in query
                local res3 = event:click('{"com":"START_DIAL_POST","data":"1108360"}')
                assert(res3 == '{"com":"START_DIAL_POST","data":"1108360"}')
            end)
            return true
        "#;
        std::fs::write(&script_path, script).unwrap();

        let console = Arc::new(MockConsole);
        let mut sim = BotSimulator::new(&script_path, console).await.unwrap();
        sim.load_script().await.unwrap();
        sim.simulate_incoming("test").await.unwrap();
        let _ = std::fs::remove_file(&script_path);
    }

    #[tokio::test]
    async fn test_simulator_sticker_methods() {
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("test_sim_stickers.lua");
        let script = r#"
            ox.on_message(function(event)
                -- 1. ox.send_sticker with pack:index
                ox.send_sticker(123456, "Animals:1")
                ox.send_sticker(123456, "Animals", 2)
                ox.send_sticker(123456, "Animals", 3, 0.1)

                -- 2. ox.send_sticker with pack:emoji
                ox.send_sticker(123456, "Animals", "🐱")
                ox.send_sticker(123456, "Animals", "🔥", 0.1)

                -- 3. ox.send_sticker with named table
                ox.send_sticker { chat_id = 123456, set = "Animals", index = 1, delay = 0.05 }
                ox.send_sticker { chat_id = 123456, set = "Animals", emoji = "🔥" }

                -- 4. event:reply_sticker with pack:index
                event:reply_sticker("Animals:1")
                event:reply_sticker("Animals", 2)
                event:reply_sticker("Animals", 3, 0.1)

                -- 5. event:reply_sticker with pack:emoji
                event:reply_sticker("Animals", "🐱")
                event:reply_sticker("Animals", "🔥", 0.1)

                -- 6. event:reply_sticker with named table
                event:reply_sticker { set = "Animals", index = 1, delay = 0.05 }
                event:reply_sticker { set = "Animals", emoji = "🔥" }
            end)
            return true
        "#;
        std::fs::write(&script_path, script).unwrap();

        let console = Arc::new(MockConsole);
        let mut sim = BotSimulator::new(&script_path, console).await.unwrap();
        sim.load_script().await.unwrap();
        sim.simulate_incoming("test").await.unwrap();
        let _ = std::fs::remove_file(&script_path);
    }

    #[tokio::test]
    async fn test_simulator_voice_forward_typing_and_timers() {
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("test_sim_phase2.lua");
        let script = r#"
            ox.on_message(function(event)
                ox.send_voice(12345, "audio/test.ogg", 0.01)
                ox.forward_message(12345, 999, 77, 0.01)
                ox.forward_message { to_chat_id = 12345, from_chat_id = 999, message_id = 77, delay = 0.01 }
                ox.send_typing(12345, "record_video")
            end)
        "#;
        std::fs::write(&script_path, script).unwrap();

        let console = Arc::new(MockConsole);
        let mut sim = BotSimulator::new(&script_path, console).await.unwrap();
        sim.load_script().await.unwrap();
        sim.simulate_incoming("hello").await.unwrap();

        // Schedule a timeout and verify timer_rx receives the callback key
        sim.lua
            .load(r#"ox.set_timeout(0.02, function() ox.stop() end)"#)
            .exec()
            .unwrap();
        let fired =
            tokio::time::timeout(std::time::Duration::from_millis(500), sim.timer_rx.recv()).await;
        assert!(fired.is_ok() && fired.unwrap().is_some());
        sim.timer_hub.cancel_all();
        let _ = std::fs::remove_file(&script_path);
    }

    #[tokio::test]
    async fn test_simulator_event_has_button_and_typing() {
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("test_sim_ergonomics.lua");
        let script = r#"
            ox.on_message(function(event)
                assert(event:has_button("Confirm") == true)
                assert(event.has_button("Missing") == false)
                event:typing(0.01)
                event:reply({ "Variant A", "Variant B" }, { 0.01, 0.02 })
            end)
        "#;
        std::fs::write(&script_path, script).unwrap();

        let console = Arc::new(MockConsole);
        let mut sim = BotSimulator::new(&script_path, console).await.unwrap();
        sim.load_script().await.unwrap();
        *sim.active_markup.write().await = MessageMarkup {
            rows: vec![KeyboardRow {
                buttons: vec![BotButton::new("Confirm ✅", ButtonKind::Text)],
            }],
            is_inline: false,
        };
        sim.simulate_incoming("check").await.unwrap();
        let _ = std::fs::remove_file(&script_path);
    }
}
