//! Interactive terminal menus for OxideGram CLI.

use crate::application::automation::BotConsole;
use crate::application::bot_execution::{AppPorts, ScriptCatalog};
use crate::errors::OxideError;
use crate::presentation::cli::SessionAction;
use crate::presentation::console::OxideConsole;
use crate::presentation::handlers::{
    run_multi_cluster, run_session_command, run_simulator, run_single_bot,
};
use std::path::PathBuf;

/// Actions available on the top-level interactive terminal menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainMenuAction {
    RunSingleBot,
    TestInSimulator,
    RunMultiCluster,
    CreateTemplate,
    ManageSessions,
    Exit,
}

impl MainMenuAction {
    pub const ALL: &'static [MainMenuAction] = &[
        MainMenuAction::RunSingleBot,
        MainMenuAction::TestInSimulator,
        MainMenuAction::RunMultiCluster,
        MainMenuAction::CreateTemplate,
        MainMenuAction::ManageSessions,
        MainMenuAction::Exit,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::RunSingleBot => "Run Bot       · Single session execution",
            Self::TestInSimulator => "Simulator     · Offline dry-run sandbox mode",
            Self::RunMultiCluster => "Bot Cluster   · Concurrent multi-session cluster",
            Self::CreateTemplate => "New Template  · Scaffold ready-to-run bot script",
            Self::ManageSessions => "Session Vault · Manage Telegram accounts & security",
            Self::Exit => "Exit          · Quit application",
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
    Lock,
    Add,
    TestUnlock,
    ExportBackup,
    ImportBackup,
    Rebind,
    Remove,
    Reencrypt,
    Back,
}

impl SessionMenuAction {
    pub const ALL: &'static [SessionMenuAction] = &[
        SessionMenuAction::List,
        SessionMenuAction::Lock,
        SessionMenuAction::Add,
        SessionMenuAction::TestUnlock,
        SessionMenuAction::ExportBackup,
        SessionMenuAction::ImportBackup,
        SessionMenuAction::Rebind,
        SessionMenuAction::Remove,
        SessionMenuAction::Reencrypt,
        SessionMenuAction::Back,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::List => "List           · View saved Telegram accounts",
            Self::Lock => "Lock Vault     · Clear saved hardware password",
            Self::Add => "Add Session    · Authorize and save new phone session",
            Self::TestUnlock => "Test Unlock    · Verify device vault & password access",
            Self::ExportBackup => "Export Backup  · Export decrypted sessions to local file",
            Self::ImportBackup => "Import Backup  · Import plaintext sessions into vault",
            Self::Rebind => "Re-bind Vault  · Re-link device vault to this machine",
            Self::Remove => "Remove Session · Delete existing session from storage",
            Self::Reencrypt => "Re-encrypt All · Change master key & re-encrypt store",
            Self::Back => "Back           · Return to previous menu",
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
    Flow,
    Full,
    Buttons,
}

impl TemplateKindAction {
    pub const ALL: &'static [TemplateKindAction] = &[
        TemplateKindAction::Echo,
        TemplateKindAction::Flow,
        TemplateKindAction::Full,
        TemplateKindAction::Buttons,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Echo => "Echo    · Basic start/ping commands & echo",
            Self::Flow => "Flow    · Step-by-step Dialog Flow (FSM)",
            Self::Full => "Full    · Full showcase (Regex, timers, flood)",
            Self::Buttons => "Buttons · Interactive button click simulator",
        }
    }

    pub fn template_id(&self) -> &'static str {
        match self {
            Self::Echo => "echo",
            Self::Flow => "flow",
            Self::Full => "full",
            Self::Buttons => "buttons",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|a| a.label() == s)
    }
}

/// Runs the top-level interactive terminal menu in a loop until the user runs a bot or chooses Exit.
pub async fn run_interactive_menu(
    console: &OxideConsole,
    ports: &mut AppPorts<'_>,
) -> Result<(), OxideError> {
    loop {
        let sessions_count = ports.sessions.session_phones().len();
        let bots_count = ports
            .catalog
            .search_bots()
            .await
            .map(|b| b.len())
            .unwrap_or(0);
        let has_vault = ports.key_provider.has_device_key();

        console.print_dashboard_header(sessions_count, bots_count, has_vault);

        let menu_options: Vec<String> = MainMenuAction::ALL
            .iter()
            .map(|a| a.label().to_string())
            .collect();

        let choice_label = match console.ask_select("Action:", menu_options) {
            Ok(c) => c,
            Err(_) => {
                console.print("Operation canceled.");
                return Ok(());
            }
        };

        let action = MainMenuAction::from_label(&choice_label).unwrap_or(MainMenuAction::Exit);

        match action {
            MainMenuAction::RunSingleBot => {
                run_single_bot(console, ports).await?;
                break;
            }
            MainMenuAction::RunMultiCluster => {
                run_multi_cluster(console, ports, None).await?;
                break;
            }
            MainMenuAction::TestInSimulator => {
                run_simulator(console, ports, None).await?;
                break;
            }
            MainMenuAction::CreateTemplate => {
                create_template_flow(console, ports.catalog).await?;
            }
            MainMenuAction::ManageSessions => {
                run_session_menu(console, ports).await?;
            }
            MainMenuAction::Exit => {
                console.print("Goodbye!");
                break;
            }
        }
    }

    Ok(())
}

/// Runs the interactive session and device vault management submenu in a loop until Back.
pub async fn run_session_menu(
    console: &OxideConsole,
    ports: &mut AppPorts<'_>,
) -> Result<(), OxideError> {
    loop {
        let options: Vec<String> = SessionMenuAction::ALL
            .iter()
            .map(|a| a.label().to_string())
            .collect();

        let choice_label = match console.ask_select("Session Vault:", options) {
            Ok(c) => c,
            Err(_) => return Ok(()),
        };

        let action =
            SessionMenuAction::from_label(&choice_label).unwrap_or(SessionMenuAction::Back);

        match action {
            SessionMenuAction::Back => return Ok(()),
            SessionMenuAction::List => {
                run_session_command(console, ports, SessionAction::List).await?;
            }
            SessionMenuAction::Add => {
                run_session_command(console, ports, SessionAction::Add).await?;
            }
            SessionMenuAction::Remove => {
                let phones = ports.sessions.session_phones();
                if phones.is_empty() {
                    console.print("[empty] No sessions to remove.");
                    continue;
                }
                let selected = match console.ask_select("Select session to remove:", phones) {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                let confirm = console
                    .ask_confirm(&format!(
                        "Are you sure you want to delete session {selected}?"
                    ))
                    .unwrap_or(false);
                if confirm {
                    run_session_command(console, ports, SessionAction::Remove { phone: selected })
                        .await?;
                }
            }
            SessionMenuAction::Lock => {
                run_session_command(console, ports, SessionAction::Lock).await?;
            }
            SessionMenuAction::TestUnlock => {
                run_session_command(console, ports, SessionAction::Unlock).await?;
            }
            SessionMenuAction::Rebind => {
                run_session_command(console, ports, SessionAction::Rebind).await?;
            }
            SessionMenuAction::Reencrypt => {
                run_session_command(console, ports, SessionAction::Reencrypt).await?;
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
                    Err(_) => continue,
                };
                run_session_command(
                    console,
                    ports,
                    SessionAction::Export {
                        out: PathBuf::from(path_str),
                    },
                )
                .await?;
            }
            SessionMenuAction::ImportBackup => {
                let path_str = match console.ask_file(
                    "Select backup JSON file to import:",
                    Some("data/sessions_backup.json"),
                    true,
                    Some(vec!["json".to_string()]),
                ) {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                run_session_command(
                    console,
                    ports,
                    SessionAction::Import {
                        file: PathBuf::from(path_str),
                    },
                )
                .await?;
            }
        }
    }
}

/// Interactive flow guiding the user to scaffold a new bot script template.
pub async fn create_template_flow(
    console: &OxideConsole,
    catalog: &dyn ScriptCatalog,
) -> Result<(), OxideError> {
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

    let choice_label = match console.ask_select("Template Kind:", template_choices) {
        Ok(c) => c,
        Err(_) => {
            console.print("Canceled bot template creation.");
            return Ok(());
        }
    };

    let kind_action =
        TemplateKindAction::from_label(&choice_label).unwrap_or(TemplateKindAction::Echo);
    let template_kind = kind_action.template_id();

    match catalog.create_bot_template(&bot_name, template_kind).await {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_main_menu_actions_ordered_by_length_with_exit_last() {
        let items = MainMenuAction::ALL;
        assert_eq!(items.last().copied(), Some(MainMenuAction::Exit));

        // Check non-exit items length is monotonically increasing
        let non_exit = &items[..items.len() - 1];
        let title_lengths: Vec<usize> = non_exit
            .iter()
            .map(|a| {
                a.label()
                    .split_once('·')
                    .map(|(t, _)| t.trim().chars().count())
                    .unwrap_or(0)
            })
            .collect();

        for i in 1..title_lengths.len() {
            assert!(
                title_lengths[i] >= title_lengths[i - 1],
                "Item {i} ({}) length {} is smaller than previous ({}) length {}",
                non_exit[i].label(),
                title_lengths[i],
                non_exit[i - 1].label(),
                title_lengths[i - 1]
            );
        }
    }

    #[test]
    fn test_session_menu_actions_ordered_by_length_with_back_last() {
        let items = SessionMenuAction::ALL;
        assert_eq!(items.last().copied(), Some(SessionMenuAction::Back));

        let non_back = &items[..items.len() - 1];
        let title_lengths: Vec<usize> = non_back
            .iter()
            .map(|a| {
                a.label()
                    .split_once('·')
                    .map(|(t, _)| t.trim().chars().count())
                    .unwrap_or(0)
            })
            .collect();

        for i in 1..title_lengths.len() {
            assert!(
                title_lengths[i] >= title_lengths[i - 1],
                "Session item {i} ({}) length {} is smaller than previous ({}) length {}",
                non_back[i].label(),
                title_lengths[i],
                non_back[i - 1].label(),
                title_lengths[i - 1]
            );
        }
    }

    #[test]
    fn test_main_menu_label_roundtrip() {
        for action in MainMenuAction::ALL {
            let label = action.label();
            assert_eq!(MainMenuAction::from_label(label), Some(*action));
        }
    }

    #[test]
    fn test_session_menu_label_roundtrip() {
        for action in SessionMenuAction::ALL {
            let label = action.label();
            assert_eq!(SessionMenuAction::from_label(label), Some(*action));
        }
    }

    #[test]
    fn test_template_menu_label_roundtrip() {
        for action in TemplateKindAction::ALL {
            let label = action.label();
            assert_eq!(TemplateKindAction::from_label(label), Some(*action));
        }
    }
}
