//! CLI command execution handlers for OxideGram.

use crate::application::authentication::{LoginService, SessionRepository, SessionRestorer};
use crate::application::master_key::MasterKeyProvider;
use crate::application::orchestration::MultiBotCluster;
use crate::errors::{self, OxideError};
use crate::infrastructure::crypto::HardwareMasterKeyProvider;
use crate::infrastructure::lua::{BotSimulator, LuaBotRunner};
use crate::infrastructure::script_catalog::FileSystemScriptCatalog;
use crate::infrastructure::session_repository::OxideConfig;
use crate::infrastructure::telegram_auth::GrammersAuthGateway;
use crate::presentation::cli::{SessionAction, TemplateAction};
use crate::presentation::console::OxideConsole;
use crate::presentation::menus::create_template_flow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Runs a single bot script chosen interactively or restored from a single session.
pub async fn run_single_bot(
    console: Arc<OxideConsole>,
    config: &mut OxideConfig,
    key_provider: &HardwareMasterKeyProvider,
) -> Result<(), OxideError> {
    let telegram = GrammersAuthGateway;
    let saved_phones = config.session_phones();

    let authenticated = if saved_phones.len() == 1 {
        // Smart auto-skip: Exactly one session exists, skip prompt questions entirely!
        let phone = saved_phones[0].clone();
        let session = config
            .session(&phone)
            .ok_or_else(|| errors::AuthError::SessionNotFound(phone.clone()))?;
        let password = key_provider.resolve_master_key().await?;
        console.print(&format!("[auto-login] Restoring single session {phone}..."));
        telegram.restore(&phone, &password, session).await?
    } else {
        let mut login =
            LoginService::new(config, console.as_ref(), &telegram).with_key_provider(key_provider);
        login.login().await?
    };

    let loader = FileSystemScriptCatalog::default();
    let mut bots = loader.search_bots().await?;

    if bots.is_empty() {
        console.print("[empty] No scripts found in data/bots/.");
        let create_now = console
            .ask_confirm("Would you like to generate a bot template now?")
            .unwrap_or(false);
        if create_now {
            create_template_flow(console.as_ref()).await?;
            bots = loader.search_bots().await?;
        } else {
            return Ok(());
        }
    }

    if bots.is_empty() {
        console.print("No bot script selected. Aborting.");
        return Ok(());
    }

    let bot_names: Vec<String> = bots.iter().map(|b| b.name.clone()).collect();
    let selected_name = match console.ask_select("Select a bot to run:", bot_names) {
        Ok(name) => name,
        Err(_) => {
            console.print("Session canceled.");
            return Ok(());
        }
    };

    let Some(selected_bot) = bots.into_iter().find(|b| b.name == selected_name) else {
        return Ok(());
    };

    let crate::infrastructure::telegram_auth::AuthenticatedClient {
        client,
        updates,
        phone,
        session_password,
        mut session_guard,
    } = authenticated;

    let mut runner = LuaBotRunner::new(client, updates, console.clone())?;
    runner.load_script(&selected_bot.path).await?;
    console.print(&format!(
        "[running] {}  |  press Ctrl+C to stop (Hot-Reload enabled)",
        selected_bot.name
    ));
    let run_res = runner.run_event_loop().await;

    drop(runner);

    if let Some(password) = session_password {
        if let Err(error) = telegram.persist_and_secure(&phone, &password, config).await {
            tracing::warn!(error = %error, "Failed to persist and secure encrypted session");
        } else if let Some(ref mut guard) = session_guard {
            guard.disarm();
        }
    }

    run_res?;
    Ok(())
}

/// Runs a specific bot script directly by name or path with optional session binding.
pub async fn run_direct_bot(
    console: &Arc<OxideConsole>,
    config: &mut OxideConfig,
    key_provider: &HardwareMasterKeyProvider,
    bot_query: &str,
    session_arg: Option<&str>,
) -> Result<(), OxideError> {
    let telegram = GrammersAuthGateway;

    // 1. Locate the bot script
    let bot_path = if Path::new(bot_query).exists() {
        PathBuf::from(bot_query)
    } else {
        let loader = FileSystemScriptCatalog::default();
        let bots = loader.search_bots().await?;
        let matching = bots
            .into_iter()
            .find(|b| b.name.eq_ignore_ascii_case(bot_query));
        match matching {
            Some(b) => b.path,
            None => {
                console.print(&format!(
                    "[error] Bot '{bot_query}' not found in data/bots/"
                ));
                return Err(
                    errors::ScriptError::Runtime(format!("Bot '{bot_query}' not found")).into(),
                );
            }
        }
    };

    // 2. Resolve the Telegram session
    let saved_phones = config.session_phones();
    if saved_phones.is_empty() {
        console
            .print("[error] No saved sessions found in configuration. Authorize an account first.");
        return Err(errors::AuthError::SessionNotFound("None".into()).into());
    }

    let phone = if let Some(p) = session_arg {
        p.to_string()
    } else if saved_phones.len() == 1 {
        saved_phones[0].clone()
    } else {
        match console.ask_autocomplete("Select session to bind:", saved_phones) {
            Ok(p) => p,
            Err(_) => return Ok(()),
        }
    };

    let session = config
        .session(&phone)
        .ok_or_else(|| errors::AuthError::SessionNotFound(phone.clone()))?;

    // 3. Unlock session credentials
    let password = key_provider.resolve_master_key().await?;
    console.print(&format!("[connecting] Restoring session {phone}..."));
    let mut authenticated = telegram.restore(&phone, &password, session).await?;

    let mut runner =
        LuaBotRunner::new(authenticated.client, authenticated.updates, console.clone())?;
    runner.load_script(&bot_path).await?;
    console.print(&format!(
        "[running] {} on {phone} | press Ctrl+C to stop (Hot-Reload enabled)",
        bot_path.display()
    ));

    let run_res = runner.run_event_loop().await;

    drop(runner);

    if let Some(ref password) = authenticated.session_password {
        if let Err(error) = telegram.persist_and_secure(&phone, password, config).await {
            tracing::warn!(error = %error, "Failed to persist and secure encrypted session");
        } else if let Some(ref mut guard) = authenticated.session_guard {
            guard.disarm();
        }
    }

    run_res?;
    Ok(())
}

/// Runs multiple bot instances concurrently across sessions in a cluster.
pub async fn run_multi_cluster(
    console: Arc<OxideConsole>,
    config: &mut OxideConfig,
    key_provider: &HardwareMasterKeyProvider,
    bots_filter: Option<Vec<String>>,
) -> Result<(), OxideError> {
    let saved_phones = config.session_phones();
    if saved_phones.is_empty() {
        console.print("[warning] No saved sessions found in configuration.");
        return Ok(());
    }

    let loader = FileSystemScriptCatalog::default();
    let bots = loader.search_bots().await?;
    if bots.is_empty() {
        console.print("[empty] No scripts found in data/bots/. Create a script first.");
        return Ok(());
    }

    // Resolve master key ONCE for the entire cluster run
    let master_password = key_provider.resolve_master_key().await?;

    let mut runners: Vec<(String, String, LuaBotRunner)> = Vec::new();
    let mut session_passwords: Vec<(String, String)> = Vec::new();
    let mut session_guards = Vec::new();
    let telegram = GrammersAuthGateway;

    for (idx, phone) in saved_phones.iter().enumerate() {
        let bot_script = if let Some(ref filter_list) = bots_filter {
            if let Some(bot_name) = filter_list.get(idx) {
                bots.iter().find(|b| b.name.eq_ignore_ascii_case(bot_name))
            } else {
                bots.first()
            }
        } else {
            let bot_names: Vec<String> = bots.iter().map(|b| b.name.clone()).collect();
            let selected =
                match console.ask_select(&format!("Select bot script for {phone}:"), bot_names) {
                    Ok(name) => name,
                    Err(_) => continue,
                };
            bots.iter().find(|b| b.name == selected)
        };

        let Some(bot_script) = bot_script else {
            continue;
        };

        let Some(saved_session) = config.session(phone) else {
            continue;
        };

        console.print(&format!("[connecting] Restoring session {phone}..."));
        let mut authenticated = match telegram
            .restore(phone, &master_password, saved_session)
            .await
        {
            Ok(client) => client,
            Err(e) => {
                console.print(&format!("[error] Failed to restore session {phone}: {e}"));
                continue;
            }
        };

        let mut runner =
            LuaBotRunner::new(authenticated.client, authenticated.updates, console.clone())?;

        if let Err(e) = runner.load_script(&bot_script.path).await {
            console.print(&format!(
                "[error] Failed to load script '{}' for {phone}: {e}",
                bot_script.name
            ));
            continue;
        }

        if let Some(guard) = authenticated.session_guard.take() {
            session_guards.push(guard);
        }

        session_passwords.push((phone.clone(), master_password.clone()));
        runners.push((phone.clone(), bot_script.name.clone(), runner));
    }

    if runners.is_empty() {
        console.print("[warning] No bot instances configured for the cluster.");
        return Ok(());
    }

    console.print(&format!(
        "\n[cluster active] Running {} bot instances across {} sessions | press Ctrl+C to stop",
        runners.len(),
        runners.len()
    ));

    let run_res = MultiBotCluster::run_instances(runners).await;

    // Persist and secure sessions
    for (phone, password) in &session_passwords {
        if let Err(e) = telegram.persist_and_secure(phone, password, config).await {
            tracing::warn!(phone = %phone, error = %e, "Failed to persist session after cluster shutdown");
        }
    }

    for mut guard in session_guards {
        guard.disarm();
    }

    run_res?;
    Ok(())
}

/// Executes session management actions (List, Add, Remove, Lock, Unlock, Rebind, Reencrypt, Export, Import).
pub async fn run_session_command(
    console: &OxideConsole,
    config: &mut OxideConfig,
    key_provider: &HardwareMasterKeyProvider,
    action: SessionAction,
) -> Result<(), OxideError> {
    match action {
        SessionAction::List => {
            let phones = config.session_phones();
            if phones.is_empty() {
                console.print("[empty] No authorized sessions found in data/config.oxide");
            } else {
                console.print(&format!("Saved Authorized Sessions ({}) :", phones.len()));
                for (i, p) in phones.iter().enumerate() {
                    console.print(&format!("  {}. {p}", i + 1));
                }
            }
        }
        SessionAction::Add => {
            let telegram = GrammersAuthGateway;
            let mut login =
                LoginService::new(config, console, &telegram).with_key_provider(key_provider);
            login.login().await?;
            console.print("[success] New Telegram session successfully authorized and saved!");
        }
        SessionAction::Remove { phone } => {
            if config.remove_session(&phone).await? {
                console.print(&format!("[success] Session {phone} successfully removed."));
            } else {
                console.print(&format!("[warning] Session {phone} not found."));
            }
        }
        SessionAction::Lock => {
            key_provider.clear_device_key().await?;
            console.print("[locked] Device-bound vault cleared. Master password will be requested on next launch.");
        }
        SessionAction::Unlock => {
            if key_provider.has_device_key() {
                match key_provider.resolve_master_key().await {
                    Ok(_) => console.print(
                        "[unlocked] Device vault unlocked successfully via hardware fingerprint!",
                    ),
                    Err(e) => console.print(&format!("[error] Failed to unlock device vault: {e}")),
                }
            } else {
                console.print("[info] No device vault is currently enrolled. Launch OxideGram to remember your password.");
            }
        }
        SessionAction::Rebind => {
            let password = match console
                .ask_password("Enter your master password to bind vault to this machine:")
            {
                Ok(p) => p.trim().to_string(),
                Err(_) => {
                    console.print("Operation canceled.");
                    return Ok(());
                }
            };
            if password.is_empty() {
                console.print("[error] Password cannot be empty.");
                return Ok(());
            }

            if !config.verify_password(&password).await? {
                console.print("[error] Incorrect master password. Re-bind aborted.");
                return Ok(());
            }

            key_provider.save_device_key(&password).await?;
            console.print(
                "[success] Device vault successfully re-bound to this machine! Subsequent launches will auto-unlock without asking for a password.",
            );
        }
        SessionAction::Reencrypt => {
            let current_password = match console.ask_password("Enter current master password:") {
                Ok(p) => p.trim().to_string(),
                Err(_) => {
                    console.print("Operation canceled.");
                    return Ok(());
                }
            };
            if !config.verify_password(&current_password).await? {
                console.print("[error] Incorrect current master password. Re-encryption aborted.");
                return Ok(());
            }

            let new_password = match console.ask_password("Enter new master password:") {
                Ok(p) => p.trim().to_string(),
                Err(_) => {
                    console.print("Operation canceled.");
                    return Ok(());
                }
            };
            if new_password.is_empty() {
                console.print("[error] New password cannot be empty.");
                return Ok(());
            }

            let confirm_password = match console.ask_password("Confirm new master password:") {
                Ok(p) => p.trim().to_string(),
                Err(_) => {
                    console.print("Operation canceled.");
                    return Ok(());
                }
            };
            if new_password != confirm_password {
                console.print("[error] Passwords do not match. Re-encryption aborted.");
                return Ok(());
            }

            let count = config
                .reencrypt_all_sessions(&current_password, &new_password)
                .await?;
            console.print(&format!(
                "[success] Successfully re-encrypted {count} sessions with the new master password."
            ));

            let update_vault = console
                .ask_confirm("Update device vault on this machine with the new password?")
                .unwrap_or(false);
            if update_vault {
                key_provider.save_device_key(&new_password).await?;
                console.print("[success] Device vault updated with the new password!");
            }
        }
        SessionAction::Export { out } => {
            let password = match console.ask_password("Enter master password to export sessions:") {
                Ok(p) => p.trim().to_string(),
                Err(_) => {
                    console.print("Operation canceled.");
                    return Ok(());
                }
            };
            if !config.verify_password(&password).await? {
                console.print("[error] Incorrect master password. Export aborted.");
                return Ok(());
            }

            console.print(
                "[warning] Decrypted backup file will contain sensitive authentication tokens.",
            );
            let proceed = console
                .ask_confirm(&format!("Export sessions to {}?", out.display()))
                .unwrap_or(false);
            if !proceed {
                console.print("Export canceled.");
                return Ok(());
            }

            let count = config.export_decrypted_sessions(&password, &out).await?;
            console.print(&format!(
                "[success] Exported {count} decrypted sessions to {}",
                out.display()
            ));
        }
        SessionAction::Import { file } => {
            if !file.exists() {
                console.print(&format!(
                    "[error] Backup file not found: {}",
                    file.display()
                ));
                return Ok(());
            }

            let password =
                match console.ask_password("Enter master password to encrypt imported sessions:") {
                    Ok(p) => p.trim().to_string(),
                    Err(_) => {
                        console.print("Operation canceled.");
                        return Ok(());
                    }
                };
            if password.is_empty() {
                console.print("[error] Password cannot be empty.");
                return Ok(());
            }

            let count = config.import_decrypted_sessions(&password, &file).await?;
            console.print(&format!(
                "[success] Imported and encrypted {count} sessions from {}",
                file.display()
            ));

            let update_vault = console
                .ask_confirm("Remember password on this device for automatic unlock?")
                .unwrap_or(false);
            if update_vault {
                key_provider.save_device_key(&password).await?;
                console.print("[success] Device vault updated!");
            }
        }
    }
    Ok(())
}

/// Executes template generation actions.
pub async fn run_template_command(
    console: &OxideConsole,
    action: TemplateAction,
) -> Result<(), OxideError> {
    match action {
        TemplateAction::New { name, kind } => {
            let loader = FileSystemScriptCatalog::default();
            let path = loader.create_bot_template(&name, &kind).await?;
            console.print(&format!(
                "[success] Created bot script template at {}",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Checks health and validates syntax across all bot scripts in the catalog.
pub async fn run_check(
    console: &OxideConsole,
    config: &OxideConfig,
    specific_bot: Option<&Path>,
) -> Result<(), OxideError> {
    console.print("[check] Starting OxideGram diagnostics...\n");

    // 1. Check sessions
    let sessions = config.session_phones();
    console.print(&format!(
        "[check] Config: data/config.oxide (OK, {} saved sessions)",
        sessions.len()
    ));

    // 2. Check scripts
    let loader = FileSystemScriptCatalog::default();
    let bots = if let Some(target) = specific_bot {
        vec![crate::domain::automation::BotScript {
            name: target
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "custom".to_string()),
            path: target.to_path_buf(),
        }]
    } else {
        loader.search_bots().await?
    };

    console.print(&format!(
        "[check] Bots directory: {} ({} scripts found)\n",
        loader.bots_dir.display(),
        bots.len()
    ));

    let lua = mlua::Lua::new();
    let mut syntax_errors = 0;

    for bot in &bots {
        match tokio::fs::read_to_string(&bot.path).await {
            Ok(content) => match lua.load(&content).into_function() {
                Ok(_) => {
                    console.print(&format!("  [OK]     {} (syntax valid)", bot.name));
                }
                Err(err) => {
                    syntax_errors += 1;
                    console.print(&format!("  [FAILED] {} (syntax error: {})", bot.name, err));
                }
            },
            Err(err) => {
                syntax_errors += 1;
                console.print(&format!("  [FAILED] {} (I/O error: {})", bot.name, err));
            }
        }
    }

    console.print("");
    if syntax_errors > 0 {
        console.print(&format!(
            "[check failed] Found {} error(s) across scripts.",
            syntax_errors
        ));
        Err(
            errors::ScriptError::Runtime(format!("{syntax_errors} scripts have syntax errors"))
                .into(),
        )
    } else {
        console.print("[check passed] All configuration and bot scripts are valid!");
        Ok(())
    }
}

/// Launches a bot script in the offline dry-run simulator.
pub async fn run_simulator(
    console: Arc<OxideConsole>,
    script_path_arg: Option<&str>,
) -> Result<(), OxideError> {
    let target_path = if let Some(path_str) = script_path_arg {
        let p = PathBuf::from(path_str);
        if !p.exists() {
            console.print(&format!("[error] Script file not found: {}", p.display()));
            return Ok(());
        }
        p
    } else {
        let loader = FileSystemScriptCatalog::default();
        let bots = loader.search_bots().await?;
        if bots.is_empty() {
            console.print("[empty] No bot scripts found in data/bots/ to simulate.");
            return Ok(());
        }

        let names: Vec<String> = bots.iter().map(|b| b.name.clone()).collect();
        let selected_name = match console.ask_select("Select a bot script to simulate:", names) {
            Ok(n) => n,
            Err(_) => return Ok(()),
        };

        let Some(bot) = bots.into_iter().find(|b| b.name == selected_name) else {
            return Ok(());
        };
        bot.path
    };

    let mut sim = BotSimulator::new(&target_path, console.clone()).await?;
    sim.load_script().await?;
    sim.run_loop().await?;

    Ok(())
}
