//! Application-layer ports and dependency bundle for running, validating, and simulating bots.

use crate::application::authentication::LoginConsole;
use crate::application::automation::BotRunnerInstance;
use crate::application::master_key::MasterKeyProvider;
use crate::application::session_management::SessionVaultRepository;
use crate::domain::automation::BotScript;
use crate::domain::identity::SavedSession;
use crate::errors::OxideError;
use async_trait::async_trait;
use std::path::{Path, PathBuf};

/// Discovers bot scripts and scaffolds starter templates.
#[async_trait]
pub trait ScriptCatalog: Send + Sync {
    /// Directory scanned for bot scripts.
    fn bots_dir(&self) -> &Path;

    /// Returns all `.lua` bot scripts discovered in `bots_dir()`.
    async fn search_bots(&self) -> Result<Vec<BotScript>, OxideError>;

    /// Creates a new starter bot script from a named template.
    async fn create_bot_template(
        &self,
        name: &str,
        template_kind: &str,
    ) -> Result<PathBuf, OxideError>;
}

/// Validates Lua bot script syntax without executing side effects.
pub trait ScriptSyntaxValidator: Send + Sync {
    /// Checks whether `source` parses as valid Lua syntax.
    fn validate_syntax(&self, source: &str) -> Result<(), String>;
}

/// Offline interactive dry-run simulator port.
#[async_trait]
pub trait BotSimulatorPort: Send + Sync {
    /// Loads and runs the simulator REPL against `script_path`.
    async fn run_simulation(&self, script_path: &Path) -> Result<(), OxideError>;
}

/// Finalizes a finished MTProto bot session (teardown and re-encryption/cleanup).
#[async_trait]
pub trait SessionFinalizer: Send {
    /// Shuts down the transport pool and persists updated session credentials if needed.
    async fn finalize(
        &mut self,
        sessions: &mut dyn SessionVaultRepository,
    ) -> Result<(), OxideError>;
}

/// Connected Telegram session ready to bind a script or shut down cleanly.
#[async_trait]
pub trait ConnectedBotSession: Send {
    /// Loads `script_path` into a runnable bot instance paired with its session finalizer.
    async fn prepare_bot(
        self: Box<Self>,
        script_path: &Path,
    ) -> Result<(Box<dyn BotRunnerInstance>, Box<dyn SessionFinalizer>), OxideError>;

    /// Closes the underlying connection if execution is aborted before launching a bot.
    async fn cancel(self: Box<Self>);
}

/// Factory and authentication gateway for launching live Telegram bots and adding sessions.
#[async_trait]
pub trait BotSessionGateway: Send + Sync {
    /// Restores an encrypted session into a ready bot session handle.
    async fn restore_session(
        &self,
        phone: &str,
        password: &str,
        session: SavedSession,
    ) -> Result<Box<dyn ConnectedBotSession>, OxideError>;

    /// Executes the interactive or saved-session login workflow and returns the active session.
    async fn interactive_login(
        &self,
        sessions: &mut dyn SessionVaultRepository,
        console: &dyn LoginConsole,
        key_provider: &dyn MasterKeyProvider,
    ) -> Result<Box<dyn ConnectedBotSession>, OxideError>;

    /// Authenticates and saves a session via `LoginService`, then shuts down the transient pool.
    async fn interactive_add_session(
        &self,
        sessions: &mut dyn SessionVaultRepository,
        console: &dyn LoginConsole,
        key_provider: &dyn MasterKeyProvider,
    ) -> Result<(), OxideError>;
}

/// Dependency container wired by the composition root for presentation handlers and menus.
pub struct AppPorts<'a> {
    pub sessions: &'a mut dyn SessionVaultRepository,
    pub key_provider: &'a dyn MasterKeyProvider,
    pub gateway: &'a dyn BotSessionGateway,
    pub catalog: &'a dyn ScriptCatalog,
    pub syntax: &'a dyn ScriptSyntaxValidator,
    pub simulator: &'a dyn BotSimulatorPort,
}
