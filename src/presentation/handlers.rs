//! CLI command execution handlers for OxideGram.

use crate::application::bot_execution::{AppPorts, ConnectedBotSession, ScriptCatalog};
use crate::application::orchestration::{BotInstance, MultiBotCluster};
use crate::domain::automation::BotScript;
use crate::errors::{self, OxideError};
use crate::presentation::cli::{SessionAction, TemplateAction};
use crate::presentation::console::OxideConsole;
use crate::presentation::menus::create_template_flow;
use std::path::{Path, PathBuf};
use tracing::warn;

/// Runs a loaded script on a connected session, tearing down the transport pool and
/// persisting encrypted session updates once the bot event loop completes.
async fn execute_connected_bot(
    console: &OxideConsole,
    ports: &mut AppPorts<'_>,
    conn: Box<dyn ConnectedBotSession>,
    script_path: &Path,
    running_banner: &str,
) -> Result<(), OxideError> {
    let (mut runner, mut finalizer) = conn.prepare_bot(script_path).await?;
    console.print(running_banner);
    let run_res = runner.run_event_loop().await;
    drop(runner);

    if let Err(error) = finalizer.finalize(ports.sessions).await {
        warn!(error = %error, "Failed to persist and secure encrypted session");
    }

    run_res
}

/// Runs a single bot script chosen interactively or restored from a single session.
pub async fn run_single_bot(
    console: &OxideConsole,
    ports: &mut AppPorts<'_>,
) -> Result<(), OxideError> {
    let saved_phones = ports.sessions.session_phones();

    let conn = if saved_phones.len() == 1 {
        let phone = saved_phones[0].clone();
        let session = ports
            .sessions
            .session(&phone)
            .ok_or_else(|| errors::AuthError::SessionNotFound(phone.clone()))?;
        let password = ports.key_provider.resolve_master_key().await?;
        console.print(&format!("[auto-login] Restoring single session {phone}..."));
        ports
            .gateway
            .restore_session(&phone, &password, session)
            .await?
    } else {
        ports
            .gateway
            .interactive_login(ports.sessions, console, ports.key_provider)
            .await?
    };

    let mut bots = ports.catalog.search_bots().await?;

    if bots.is_empty() {
        console.print("[empty] No scripts found in data/bots/.");
        let create_now = console
            .ask_confirm("Would you like to generate a bot template now?")
            .unwrap_or(false);
        if create_now {
            create_template_flow(console, ports.catalog).await?;
            bots = ports.catalog.search_bots().await?;
        } else {
            conn.cancel().await;
            return Ok(());
        }
    }

    if bots.is_empty() {
        console.print("No bot script selected. Aborting.");
        conn.cancel().await;
        return Ok(());
    }

    let bot_names: Vec<String> = bots.iter().map(|b| b.name.clone()).collect();
    let selected_name = match console.ask_select("Select a bot to run:", bot_names) {
        Ok(name) => name,
        Err(_) => {
            console.print("Session canceled.");
            conn.cancel().await;
            return Ok(());
        }
    };

    let Some(selected_bot) = bots.into_iter().find(|b| b.name == selected_name) else {
        conn.cancel().await;
        return Ok(());
    };

    let banner = format!(
        "[running] {}  |  press Ctrl+C to stop (Hot-Reload enabled)",
        selected_bot.name
    );
    execute_connected_bot(console, ports, conn, &selected_bot.path, &banner).await
}

/// Runs a specific bot script directly by name or path with optional session binding.
pub async fn run_direct_bot(
    console: &OxideConsole,
    ports: &mut AppPorts<'_>,
    bot_query: &str,
    session_arg: Option<&str>,
) -> Result<(), OxideError> {
    // 1. Locate the bot script
    let bot_path = if tokio::fs::metadata(bot_query)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false)
    {
        PathBuf::from(bot_query)
    } else {
        let bots = ports.catalog.search_bots().await?;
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
    let saved_phones = ports.sessions.session_phones();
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

    let session = ports
        .sessions
        .session(&phone)
        .ok_or_else(|| errors::AuthError::SessionNotFound(phone.clone()))?;

    // 3. Unlock session credentials
    let password = ports.key_provider.resolve_master_key().await?;
    console.print(&format!("[connecting] Restoring session {phone}..."));
    let conn = ports
        .gateway
        .restore_session(&phone, &password, session)
        .await?;
    let banner = format!(
        "[running] {} on {phone} | press Ctrl+C to stop (Hot-Reload enabled)",
        bot_path.display()
    );
    execute_connected_bot(console, ports, conn, &bot_path, &banner).await
}

/// Runs multiple bot instances concurrently across sessions in a cluster.
pub async fn run_multi_cluster(
    console: &OxideConsole,
    ports: &mut AppPorts<'_>,
    bots_filter: Option<Vec<String>>,
) -> Result<(), OxideError> {
    let saved_phones = ports.sessions.session_phones();
    if saved_phones.is_empty() {
        console.print("[warning] No saved sessions found in configuration.");
        return Ok(());
    }

    let bots = ports.catalog.search_bots().await?;
    if bots.is_empty() {
        console.print("[empty] No scripts found in data/bots/. Create a script first.");
        return Ok(());
    }

    // Resolve master key ONCE for the entire cluster run
    let master_password = ports.key_provider.resolve_master_key().await?;

    let mut instances: Vec<BotInstance> = Vec::new();
    let mut finalizers = Vec::new();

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

        let Some(saved_session) = ports.sessions.session(phone) else {
            continue;
        };

        console.print(&format!("[connecting] Restoring session {phone}..."));
        let conn = match ports
            .gateway
            .restore_session(phone, &master_password, saved_session)
            .await
        {
            Ok(client) => client,
            Err(e) => {
                console.print(&format!("[error] Failed to restore session {phone}: {e}"));
                continue;
            }
        };

        match conn.prepare_bot(&bot_script.path).await {
            Ok((runner, finalizer)) => {
                finalizers.push((phone.clone(), finalizer));
                instances.push(BotInstance::new(
                    phone.clone(),
                    bot_script.name.clone(),
                    runner,
                ));
            }
            Err(e) => {
                console.print(&format!(
                    "[error] Failed to load script '{}' for {phone}: {e}",
                    bot_script.name
                ));
            }
        }
    }

    if instances.is_empty() {
        console.print("[warning] No bot instances configured for the cluster.");
        return Ok(());
    }

    console.print(&format!(
        "\n[cluster active] Running {} bot instances across {} sessions | press Ctrl+C to stop",
        instances.len(),
        instances.len()
    ));

    let run_res = MultiBotCluster::run_instances(instances).await;

    for (phone, mut finalizer) in finalizers {
        if let Err(e) = finalizer.finalize(ports.sessions).await {
            warn!(phone = %phone, error = %e, "Failed to persist session after cluster shutdown");
        }
    }

    run_res
}

fn prompt_nonempty_password(console: &OxideConsole, prompt: &str) -> Option<String> {
    let pass = match console.ask_password(prompt) {
        Ok(p) => p.trim().to_string(),
        Err(_) => {
            console.print("Operation canceled.");
            return None;
        }
    };
    if pass.is_empty() {
        console.print("[error] Password cannot be empty.");
        return None;
    }
    Some(pass)
}

async fn prompt_verified_password(
    console: &OxideConsole,
    ports: &AppPorts<'_>,
    prompt: &str,
    abort_label: &str,
) -> Result<Option<String>, OxideError> {
    let Some(pass) = prompt_nonempty_password(console, prompt) else {
        return Ok(None);
    };
    if !ports.sessions.verify_password(&pass).await? {
        console.print(&format!(
            "[error] Incorrect master password. {abort_label} aborted."
        ));
        return Ok(None);
    }
    Ok(Some(pass))
}

/// Executes session management actions (List, Add, Remove, Lock, Unlock, Rebind, Reencrypt, Export, Import).
pub async fn run_session_command(
    console: &OxideConsole,
    ports: &mut AppPorts<'_>,
    action: SessionAction,
) -> Result<(), OxideError> {
    match action {
        SessionAction::List => {
            let phones = ports.sessions.session_phones();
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
            ports
                .gateway
                .interactive_add_session(ports.sessions, console, ports.key_provider)
                .await?;
            console.print("[success] New Telegram session successfully authorized and saved!");
        }
        SessionAction::Remove { phone } => {
            if ports.sessions.remove_session(&phone).await? {
                console.print(&format!("[success] Session {phone} successfully removed."));
            } else {
                console.print(&format!("[warning] Session {phone} not found."));
            }
        }
        SessionAction::Lock => {
            ports.key_provider.clear_device_key().await?;
            console.print("[locked] Device-bound vault cleared. Master password will be requested on next launch.");
        }
        SessionAction::Unlock => {
            if ports.key_provider.has_device_key() {
                match ports.key_provider.resolve_master_key().await {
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
            let Some(password) = prompt_verified_password(
                console,
                ports,
                "Enter your master password to bind vault to this machine:",
                "Re-bind",
            )
            .await?
            else {
                return Ok(());
            };

            ports.key_provider.save_device_key(&password).await?;
            console.print(
                "[success] Device vault successfully re-bound to this machine! Subsequent launches will auto-unlock without asking for a password.",
            );
        }
        SessionAction::Reencrypt => {
            let Some(current_password) = prompt_verified_password(
                console,
                ports,
                "Enter current master password:",
                "Re-encryption",
            )
            .await?
            else {
                return Ok(());
            };

            let Some(new_password) =
                prompt_nonempty_password(console, "Enter new master password:")
            else {
                return Ok(());
            };

            let Some(confirm_password) =
                prompt_nonempty_password(console, "Confirm new master password:")
            else {
                return Ok(());
            };
            if new_password != confirm_password {
                console.print("[error] Passwords do not match. Re-encryption aborted.");
                return Ok(());
            }

            let count = ports
                .sessions
                .reencrypt_all_sessions(&current_password, &new_password)
                .await?;
            console.print(&format!(
                "[success] Successfully re-encrypted {count} sessions with the new master password."
            ));

            let update_vault = console
                .ask_confirm("Update device vault on this machine with the new password?")
                .unwrap_or(false);
            if update_vault {
                ports.key_provider.save_device_key(&new_password).await?;
                console.print("[success] Device vault updated with the new password!");
            }
        }
        SessionAction::Export { out } => {
            let Some(password) = prompt_verified_password(
                console,
                ports,
                "Enter master password to export sessions:",
                "Export",
            )
            .await?
            else {
                return Ok(());
            };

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

            let count = ports
                .sessions
                .export_decrypted_sessions(&password, &out)
                .await?;
            console.print(&format!(
                "[success] Exported {count} decrypted sessions to {}",
                out.display()
            ));
        }
        SessionAction::Import { file } => {
            if !tokio::fs::try_exists(&file).await.unwrap_or(false) {
                console.print(&format!(
                    "[error] Backup file not found: {}",
                    file.display()
                ));
                return Ok(());
            }

            let Some(password) = prompt_nonempty_password(
                console,
                "Enter master password to encrypt imported sessions:",
            ) else {
                return Ok(());
            };

            let count = ports
                .sessions
                .import_decrypted_sessions(&password, &file)
                .await?;
            console.print(&format!(
                "[success] Imported and encrypted {count} sessions from {}",
                file.display()
            ));

            let update_vault = console
                .ask_confirm("Remember password on this device for automatic unlock?")
                .unwrap_or(false);
            if update_vault {
                ports.key_provider.save_device_key(&password).await?;
                console.print("[success] Device vault updated!");
            }
        }
    }
    Ok(())
}

/// Executes template generation actions.
pub async fn run_template_command(
    console: &OxideConsole,
    catalog: &dyn ScriptCatalog,
    action: TemplateAction,
) -> Result<(), OxideError> {
    match action {
        TemplateAction::New { name, kind } => {
            let path = catalog.create_bot_template(&name, &kind).await?;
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
    ports: &AppPorts<'_>,
    specific_bot: Option<&Path>,
) -> Result<(), OxideError> {
    console.print("[check] Starting OxideGram diagnostics...\n");

    let sessions = ports.sessions.session_phones();
    console.print(&format!(
        "[check] Config: data/config.oxide (OK, {} saved sessions)",
        sessions.len()
    ));

    let bots = if let Some(target) = specific_bot {
        vec![BotScript {
            name: target
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "custom".to_string()),
            path: target.to_path_buf(),
        }]
    } else {
        ports.catalog.search_bots().await?
    };

    console.print(&format!(
        "[check] Bots directory: {} ({} scripts found)\n",
        ports.catalog.bots_dir().display(),
        bots.len()
    ));

    let mut syntax_errors = 0;

    for bot in &bots {
        match tokio::fs::read_to_string(&bot.path).await {
            Ok(content) => match ports.syntax.validate_syntax(&content) {
                Ok(()) => {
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
    console: &OxideConsole,
    ports: &AppPorts<'_>,
    script_path_arg: Option<&str>,
) -> Result<(), OxideError> {
    let target_path = if let Some(path_str) = script_path_arg {
        let p = PathBuf::from(path_str);
        if !tokio::fs::try_exists(&p).await.unwrap_or(false) {
            console.print(&format!("[error] Script file not found: {}", p.display()));
            return Ok(());
        }
        p
    } else {
        let bots = ports.catalog.search_bots().await?;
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

    ports.simulator.run_simulation(&target_path).await
}
