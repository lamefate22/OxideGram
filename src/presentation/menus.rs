//! Interactive terminal menus for OxideGram CLI.

use crate::application::authentication::SessionRepository;
use crate::application::automation::BotConsole;
use crate::errors::OxideError;
use crate::infrastructure::crypto::HardwareMasterKeyProvider;
use crate::infrastructure::session_repository::OxideConfig;
use crate::presentation::cli::SessionAction;
use crate::presentation::console::OxideConsole;
use crate::presentation::handlers::{
    run_multi_cluster, run_session_command, run_simulator, run_single_bot,
};
use std::path::PathBuf;
use std::sync::Arc;

/// Actions available on the top-level interactive terminal menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainMenuAction {
    RunSingleBot,
    RunMultiCluster,
    TestInSimulator,
    CreateTemplate,
    ManageSessions,
    Exit,
}

impl MainMenuAction {
    pub const ALL: &'static [MainMenuAction] = &[
        MainMenuAction::RunSingleBot,
        MainMenuAction::RunMultiCluster,
        MainMenuAction::TestInSimulator,
        MainMenuAction::CreateTemplate,
        MainMenuAction::ManageSessions,
        MainMenuAction::Exit,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::RunSingleBot => "1. Run Single Bot",
            Self::RunMultiCluster => "2. Run Multi-Session Cluster",
            Self::TestInSimulator => "3. Test Bot in Simulator (Offline Dry-Run)",
            Self::CreateTemplate => "4. Create Bot Script Template",
            Self::ManageSessions => "5. Manage Sessions & Device Vault",
            Self::Exit => "6. Exit",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|a| a.label() == s)
    }
}

/// Actions available on the session & device vault management menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMenuAction {
    List,
    Add,
    Remove,
    Lock,
    TestUnlock,
    Rebind,
    Reencrypt,
    ExportBackup,
    ImportBackup,
    Back,
}

impl SessionMenuAction {
    pub const ALL: &'static [SessionMenuAction] = &[
        SessionMenuAction::List,
        SessionMenuAction::Add,
        SessionMenuAction::Remove,
        SessionMenuAction::Lock,
        SessionMenuAction::TestUnlock,
        SessionMenuAction::Rebind,
        SessionMenuAction::Reencrypt,
        SessionMenuAction::ExportBackup,
        SessionMenuAction::ImportBackup,
        SessionMenuAction::Back,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::List => "1. List Sessions",
            Self::Add => "2. Add New Session",
            Self::Remove => "3. Remove Session",
            Self::Lock => "4. Lock Device Vault (Clear Saved Password)",
            Self::TestUnlock => "5. Test Device Vault Unlock",
            Self::Rebind => "6. Re-bind Device Vault to this machine (Adapt After Migration)",
            Self::Reencrypt => "7. Re-encrypt Sessions (Change Master Password)",
            Self::ExportBackup => "8. Export Decrypted Sessions Backup",
            Self::ImportBackup => "9. Import Plaintext Sessions Backup",
            Self::Back => "10. Back to Main Menu",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|a| a.label() == s)
    }
}

/// Template architectures available when creating a new bot script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateKindAction {
    Echo,
    Buttons,
    Full,
    Flow,
}

impl TemplateKindAction {
    pub const ALL: &'static [TemplateKindAction] = &[
        TemplateKindAction::Echo,
        TemplateKindAction::Buttons,
        TemplateKindAction::Full,
        TemplateKindAction::Flow,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Echo => "1. echo - Basic start/ping commands & text echo",
            Self::Buttons => "2. buttons - Interactive buttons parsing & click simulator",
            Self::Full => {
                "3. full - Full showcase (Regex captures, timers, rich text, flood protection)"
            }
            Self::Flow => "4. flow - Step-by-step Dialog Flow (FSM), string methods & ox.storage",
        }
    }

    pub fn template_id(&self) -> &'static str {
        match self {
            Self::Echo => "echo",
            Self::Buttons => "buttons",
            Self::Full => "full",
            Self::Flow => "flow",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|a| a.label() == s)
    }
}

/// Runs the top-level interactive terminal menu.
pub async fn run_interactive_menu(
    console: Arc<OxideConsole>,
    config: &mut OxideConfig,
    key_provider: &HardwareMasterKeyProvider,
) -> Result<(), OxideError> {
    console.print_header();

    let menu_options: Vec<String> = MainMenuAction::ALL
        .iter()
        .map(|a| a.label().to_string())
        .collect();

    let choice_label = match console.ask_select("Choose action:", menu_options) {
        Ok(c) => c,
        Err(_) => {
            console.print("Operation canceled.");
            return Ok(());
        }
    };

    let action = MainMenuAction::from_label(&choice_label).unwrap_or(MainMenuAction::Exit);

    match action {
        MainMenuAction::RunSingleBot => {
            run_single_bot(console, config, key_provider).await?;
        }
        MainMenuAction::RunMultiCluster => {
            run_multi_cluster(console, config, key_provider, None).await?;
        }
        MainMenuAction::TestInSimulator => {
            run_simulator(console, None).await?;
        }
        MainMenuAction::CreateTemplate => {
            create_template_flow(console.as_ref()).await?;
        }
        MainMenuAction::ManageSessions => {
            run_session_menu(console.as_ref(), config, key_provider).await?;
        }
        MainMenuAction::Exit => {
            console.print("Goodbye!");
        }
    }

    Ok(())
}

/// Runs the interactive session and device vault management submenu.
pub async fn run_session_menu(
    console: &OxideConsole,
    config: &mut OxideConfig,
    key_provider: &HardwareMasterKeyProvider,
) -> Result<(), OxideError> {
    let options: Vec<String> = SessionMenuAction::ALL
        .iter()
        .map(|a| a.label().to_string())
        .collect();

    let choice_label = match console.ask_select("Session Management:", options) {
        Ok(c) => c,
        Err(_) => return Ok(()),
    };

    let action = SessionMenuAction::from_label(&choice_label).unwrap_or(SessionMenuAction::Back);

    match action {
        SessionMenuAction::Back => Ok(()),
        SessionMenuAction::List => {
            run_session_command(console, config, key_provider, SessionAction::List).await
        }
        SessionMenuAction::Add => {
            run_session_command(console, config, key_provider, SessionAction::Add).await
        }
        SessionMenuAction::Remove => {
            let phones = config.session_phones();
            if phones.is_empty() {
                console.print("[empty] No sessions to remove.");
                return Ok(());
            }
            let selected = match console.ask_select("Select session to remove:", phones) {
                Ok(p) => p,
                Err(_) => return Ok(()),
            };
            let confirm = console
                .ask_confirm(&format!(
                    "Are you sure you want to delete session {selected}?"
                ))
                .unwrap_or(false);
            if confirm {
                run_session_command(
                    console,
                    config,
                    key_provider,
                    SessionAction::Remove { phone: selected },
                )
                .await?;
            }
            Ok(())
        }
        SessionMenuAction::Lock => {
            run_session_command(console, config, key_provider, SessionAction::Lock).await
        }
        SessionMenuAction::TestUnlock => {
            run_session_command(console, config, key_provider, SessionAction::Unlock).await
        }
        SessionMenuAction::Rebind => {
            run_session_command(console, config, key_provider, SessionAction::Rebind).await
        }
        SessionMenuAction::Reencrypt => {
            run_session_command(console, config, key_provider, SessionAction::Reencrypt).await
        }
        SessionMenuAction::ExportBackup => {
            let default_path = PathBuf::from("data/sessions_backup.json");
            let path_str = match console.ask_file(
                "Enter path to export decrypted sessions:",
                Some(default_path.to_str().unwrap_or("data/sessions_backup.json")),
                false,
                Some(vec!["json".to_string()]),
            ) {
                Ok(p) => p,
                Err(_) => return Ok(()),
            };
            run_session_command(
                console,
                config,
                key_provider,
                SessionAction::Export {
                    out: PathBuf::from(path_str),
                },
            )
            .await
        }
        SessionMenuAction::ImportBackup => {
            let path_str = match console.ask_file(
                "Select backup JSON file to import:",
                Some("data/sessions_backup.json"),
                true,
                Some(vec!["json".to_string()]),
            ) {
                Ok(p) => p,
                Err(_) => return Ok(()),
            };
            run_session_command(
                console,
                config,
                key_provider,
                SessionAction::Import {
                    file: PathBuf::from(path_str),
                },
            )
            .await
        }
    }
}

/// Interactive flow guiding the user to scaffold a new bot script template.
pub async fn create_template_flow(console: &OxideConsole) -> Result<(), OxideError> {
    use crate::infrastructure::script_catalog::FileSystemScriptCatalog;

    let bot_name = match console.ask_text("Enter new bot script name (e.g. echo_helper):") {
        Ok(name) if !name.trim().is_empty() => name.trim().to_string(),
        _ => {
            console.print("Canceled bot template creation.");
            return Ok(());
        }
    };

    let template_choices: Vec<String> = TemplateKindAction::ALL
        .iter()
        .map(|k| k.label().to_string())
        .collect();

    let choice_label = match console.ask_select("Select template architecture:", template_choices) {
        Ok(c) => c,
        Err(_) => {
            console.print("Canceled bot template creation.");
            return Ok(());
        }
    };

    let kind_action =
        TemplateKindAction::from_label(&choice_label).unwrap_or(TemplateKindAction::Echo);
    let template_kind = kind_action.template_id();

    let loader = FileSystemScriptCatalog::default();
    match loader.create_bot_template(&bot_name, template_kind).await {
        Ok(path) => {
            console.print(&format!(
                "[success] Bot script template created: {}",
                path.display()
            ));
            console.print(
                "You can now customize it. Hot-Reload will automatically apply edits when running!",
            );
        }
        Err(e) => {
            console.print(&format!("[error] Failed to create bot template: {e}"));
        }
    }

    Ok(())
}
