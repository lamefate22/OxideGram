//! Automation use-case ports.

use crate::errors::OxideError;
use async_trait::async_trait;

/// Abstract interface for an initialized bot runner instance capable of executing its event loop.
#[async_trait]
pub trait BotRunnerInstance: Send + 'static {
    /// Returns a watch sender that can externally trigger a graceful shutdown of this runner.
    fn stop_sender(&self) -> tokio::sync::watch::Sender<bool>;

    /// Executes the bot's event loop until completion or shutdown.
    async fn run_event_loop(&mut self) -> Result<(), OxideError>;
}

/// User input required while configuring a script before its event loop starts.
pub trait BotConsole: Send + Sync {
    /// Prompts the user to enter arbitrary text.
    fn ask_input(&self, prompt: &str, default: Option<&str>) -> Result<String, String>;

    /// Prompts the user to pick an option from a predefined list of choices.
    fn ask_select(
        &self,
        prompt: &str,
        choices: Vec<String>,
        default: Option<&str>,
    ) -> Result<String, String> {
        let _ = default;
        if choices.is_empty() {
            return Err("No choices provided".into());
        }
        let formatted = format!("{prompt} [{}]", choices.join("/"));
        self.ask_input(&formatted, default)
    }

    /// Prompts the user to select multiple options from a predefined list of choices.
    fn ask_multi_select(
        &self,
        prompt: &str,
        choices: Vec<String>,
        defaults: Vec<usize>,
    ) -> Result<Vec<String>, String> {
        let _ = defaults;
        if choices.is_empty() {
            return Err("No choices provided".into());
        }
        let first = self.ask_select(prompt, choices, None)?;
        Ok(vec![first])
    }

    /// Prompts the user for a boolean confirmation (yes/no).
    fn ask_confirm(&self, prompt: &str, default: Option<bool>) -> Result<bool, String> {
        let def_str = default.map(|d| if d { "y" } else { "n" });
        let resp = self.ask_input(&format!("{prompt} (y/n)"), def_str)?;
        let trimmed = resp.trim().to_lowercase();
        Ok(trimmed == "y"
            || trimmed == "yes"
            || trimmed == "true"
            || trimmed == "1"
            || trimmed == "да")
    }

    /// Prompts the user to enter or select a file path, with autocomplete and validation.
    fn ask_file(
        &self,
        prompt: &str,
        default: Option<&str>,
        must_exist: bool,
        allowed_extensions: Option<Vec<String>>,
    ) -> Result<String, String> {
        let _ = (must_exist, allowed_extensions);
        self.ask_input(prompt, default)
    }
}
