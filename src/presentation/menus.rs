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
        MainMenuAction::RunMultiCluster,
        MainMenuAction::ManageSessions,
        MainMenuAction::TestInSimulator,
        MainMenuAction::CreateTemplate,
        MainMenuAction::Exit,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::RunSingleBot => "Run bot",
            Self::RunMultiCluster => "Cluster",
            Self::ManageSessions => "Sessions",
            Self::TestInSimulator => "Simulator",
            Self::CreateTemplate => "New script",
            Self::Exit => "Exit",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|a| a.label() == s)
    }
}

/// Actions available on the session & device vault management menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMenuAction {
    Add,
    List,
    Lock,
    ExportBackup,
    ImportBackup,
    Rebind,
    Remove,
    TestUnlock,
    Reencrypt,
    Back,
}

impl SessionMenuAction {
    pub const ALL: &'static [SessionMenuAction] = &[
        SessionMenuAction::Add,
        SessionMenuAction::List,
        SessionMenuAction::Lock,
        SessionMenuAction::ExportBackup,
        SessionMenuAction::ImportBackup,
        SessionMenuAction::Rebind,
        SessionMenuAction::Remove,
        SessionMenuAction::TestUnlock,
        SessionMenuAction::Reencrypt,
        SessionMenuAction::Back,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Add => "Add",
            Self::List => "List",
            Self::Lock => "Lock",
            Self::ExportBackup => "Export",
            Self::ImportBackup => "Import",
            Self::Rebind => "Rebind",
            Self::Remove => "Remove",
            Self::TestUnlock => "Unlock",
            Self::Reencrypt => "Re-encrypt",
            Self::Back => "Back",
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
            Self::Echo => "Echo",
            Self::Flow => "Flow",
            Self::Full => "Full",
            Self::Buttons => "Buttons",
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

        let choice_label = match console.ask_select("Menu", menu_options) {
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

        let choice_label = match console.ask_select("Sessions", options) {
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

    let choice_label = match console.ask_select("Template", template_choices) {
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

    fn assert_ordered_by_length(labels: &[&str], last_label: &str) {
        assert_eq!(labels.last().copied(), Some(last_label));
        let non_terminal = &labels[..labels.len() - 1];
        for i in 1..non_terminal.len() {
            let prev_len = non_terminal[i - 1].chars().count();
            let curr_len = non_terminal[i].chars().count();
            assert!(
                curr_len >= prev_len,
                "Item {i} ({}) length {curr_len} is smaller than previous ({}) length {prev_len}",
                non_terminal[i],
                non_terminal[i - 1],
            );
        }
    }

    #[test]
    fn test_main_menu_actions_ordered_by_length_with_exit_last() {
        let labels: Vec<&str> = MainMenuAction::ALL
            .iter()
            .map(MainMenuAction::label)
            .collect();
        assert_ordered_by_length(&labels, MainMenuAction::Exit.label());
    }

    #[test]
    fn test_session_menu_actions_ordered_by_length_with_back_last() {
        let labels: Vec<&str> = SessionMenuAction::ALL
            .iter()
            .map(SessionMenuAction::label)
            .collect();
        assert_ordered_by_length(&labels, SessionMenuAction::Back.label());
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
