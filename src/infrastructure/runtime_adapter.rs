//! Infrastructure adapters bridging `application::bot_execution` ports to Grammers and `mlua`.

use crate::application::authentication::{LoginConsole, LoginService, SessionRestorer};
use crate::application::automation::{BotConsole, BotRunnerInstance};
use crate::application::bot_execution::{
    BotSessionGateway, BotSimulatorPort, ConnectedBotSession, ScriptSyntaxValidator,
    SessionFinalizer,
};
use crate::application::master_key::MasterKeyProvider;
use crate::application::session_management::SessionVaultRepository;
use crate::domain::identity::SavedSession;
use crate::errors::OxideError;
use crate::infrastructure::lua::{BotSimulator, LuaBotRunner};
use crate::infrastructure::telegram_auth::{
    AuthenticatedClient, GrammersAuthGateway, SessionFileGuard,
};
use async_trait::async_trait;
use grammers_mtsender::SenderPoolHandle;
use mlua::Lua;
use std::path::Path;
use std::sync::Arc;
use tokio::task::JoinHandle;

struct LiveSessionFinalizer {
    phone: String,
    password: Option<String>,
    guard: Option<SessionFileGuard>,
    pool_handle: SenderPoolHandle,
    runner_task: Option<JoinHandle<()>>,
    telegram: GrammersAuthGateway,
}

#[async_trait]
impl SessionFinalizer for LiveSessionFinalizer {
    async fn finalize(
        &mut self,
        sessions: &mut dyn SessionVaultRepository,
    ) -> Result<(), OxideError> {
        self.pool_handle.quit();
        if let Some(task) = self.runner_task.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task).await;
        }

        if let Some(ref password) = self.password {
            self.telegram
                .persist_and_secure(&self.phone, password, sessions)
                .await?;
            if let Some(ref mut g) = self.guard {
                g.disarm();
            }
        }
        Ok(())
    }
}

struct GrammersConnectedBotSession {
    authenticated: AuthenticatedClient,
    console: Arc<dyn BotConsole>,
    telegram: GrammersAuthGateway,
}

#[async_trait]
impl ConnectedBotSession for GrammersConnectedBotSession {
    async fn prepare_bot(
        mut self: Box<Self>,
        script_path: &Path,
    ) -> Result<(Box<dyn BotRunnerInstance>, Box<dyn SessionFinalizer>), OxideError> {
        let (pool_handle, runner_task) = self.authenticated.take_pool_shutdown();
        let phone = self.authenticated.phone;
        let password = self.authenticated.session_password;
        let guard = self.authenticated.session_guard.take();

        let mut runner = LuaBotRunner::new(
            self.authenticated.client,
            self.authenticated.updates,
            self.console,
        )?;

        if let Err(err) = runner.load_script(script_path).await {
            drop(runner);
            pool_handle.quit();
            if let Some(task) = runner_task {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task).await;
            }
            return Err(err);
        }

        let finalizer = LiveSessionFinalizer {
            phone,
            password,
            guard,
            pool_handle,
            runner_task,
            telegram: self.telegram,
        };
        Ok((Box::new(runner), Box::new(finalizer)))
    }

    async fn cancel(mut self: Box<Self>) {
        self.authenticated.shutdown().await;
    }
}

/// Gateway combining Grammers authentication/session persistence with `LuaBotRunner` preparation.
pub struct OxideRuntimeGateway {
    console: Arc<dyn BotConsole>,
    telegram: GrammersAuthGateway,
}

impl OxideRuntimeGateway {
    /// Creates a runtime gateway bound to the shared bot console.
    pub fn new(console: Arc<dyn BotConsole>) -> Self {
        Self {
            console,
            telegram: GrammersAuthGateway,
        }
    }
}

#[async_trait]
impl BotSessionGateway for OxideRuntimeGateway {
    async fn restore_session(
        &self,
        phone: &str,
        password: &str,
        session: SavedSession,
    ) -> Result<Box<dyn ConnectedBotSession>, OxideError> {
        let authenticated = self.telegram.restore(phone, password, session).await?;
        Ok(Box::new(GrammersConnectedBotSession {
            authenticated,
            console: Arc::clone(&self.console),
            telegram: GrammersAuthGateway,
        }))
    }

    async fn interactive_login(
        &self,
        sessions: &mut dyn SessionVaultRepository,
        console: &dyn LoginConsole,
        key_provider: &dyn MasterKeyProvider,
    ) -> Result<Box<dyn ConnectedBotSession>, OxideError> {
        let mut login =
            LoginService::new(sessions, console, &self.telegram).with_key_provider(key_provider);
        let authenticated = login.login().await?;
        Ok(Box::new(GrammersConnectedBotSession {
            authenticated,
            console: Arc::clone(&self.console),
            telegram: GrammersAuthGateway,
        }))
    }

    async fn interactive_add_session(
        &self,
        sessions: &mut dyn SessionVaultRepository,
        console: &dyn LoginConsole,
        key_provider: &dyn MasterKeyProvider,
    ) -> Result<(), OxideError> {
        let mut login =
            LoginService::new(sessions, console, &self.telegram).with_key_provider(key_provider);
        let mut authenticated = login.login().await?;
        authenticated.shutdown().await;
        Ok(())
    }
}

/// Checks Lua 5.4 syntax using a disposable sandbox VM without executing chunks.
#[derive(Default)]
pub struct LuaSyntaxValidator;

impl ScriptSyntaxValidator for LuaSyntaxValidator {
    fn validate_syntax(&self, source: &str) -> Result<(), String> {
        let lua = Lua::new();
        lua.load(source)
            .into_function()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// Offline dry-run simulator gateway backed by `BotSimulator`.
pub struct LuaSimulatorGateway {
    console: Arc<dyn BotConsole>,
}

impl LuaSimulatorGateway {
    /// Creates a new simulator gateway using `console` for interactive script prompts.
    pub fn new(console: Arc<dyn BotConsole>) -> Self {
        Self { console }
    }
}

#[async_trait]
impl BotSimulatorPort for LuaSimulatorGateway {
    async fn run_simulation(&self, script_path: &Path) -> Result<(), OxideError> {
        let mut sim = BotSimulator::new(script_path, Arc::clone(&self.console)).await?;
        sim.load_script().await?;
        sim.run_loop().await
    }
}
