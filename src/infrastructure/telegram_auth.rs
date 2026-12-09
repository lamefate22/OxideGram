//! Grammers and SQLite implementation of the Telegram authentication port.

use crate::application::authentication::{
    ConnectedSession, InteractiveAuthenticator, SessionRepository, SessionRestorer, SignInStatus,
};
use crate::domain::PhoneNumber;
use crate::domain::identity::SavedSession;
use crate::errors::{AuthError, OxideError};
use crate::infrastructure::crypto;
use crate::infrastructure::{IO_TIMEOUT, NETWORK_TIMEOUT};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use grammers_client::client::{LoginToken, PasswordToken};
use grammers_client::{Client, SignInError};
use grammers_mtsender::{SenderPool, SenderPoolHandle};
use grammers_session::storages::SqliteSession;
use grammers_session::updates::UpdatesLike;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{info, warn};

/// RAII guard that ensures unencrypted temporary SQLite session files
/// (.session, .session-wal, .session-shm) are removed from disk when dropped,
/// unless explicitly disarmed after successful encrypted persistence.
pub struct SessionFileGuard {
    path: PathBuf,
    armed: bool,
}

impl SessionFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    /// Disarms the guard when files have already been securely persisted and cleaned up.
    pub fn disarm(&mut self) {
        self.armed = false;
    }

    /// Cleans up the session file and SQLite auxiliary files (WAL, SHM) synchronously with retry.
    pub fn cleanup_sync(path: &Path) {
        let mut attempts = 0;
        while path.exists() && attempts < 5 {
            match std::fs::remove_file(path) {
                Ok(()) => break,
                Err(e) => {
                    attempts += 1;
                    if attempts == 5 {
                        warn!(path = %path.display(), error = %e, "Failed to remove plaintext session file after retries");
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
        }
        let shm = path.with_extension("session-shm");
        if shm.exists()
            && let Err(e) = std::fs::remove_file(&shm)
        {
            warn!(path = %shm.display(), error = %e, "Failed to remove session SHM file");
        }
        let wal = path.with_extension("session-wal");
        if wal.exists()
            && let Err(e) = std::fs::remove_file(&wal)
        {
            warn!(path = %wal.display(), error = %e, "Failed to remove session WAL file");
        }
    }

    /// Asynchronous cleanup avoiding blocking sleeps on Tokio runtime threads.
    pub async fn cleanup_async(path: &Path) {
        let mut attempts = 0;
        while tokio::fs::try_exists(path).await.unwrap_or(false) && attempts < 5 {
            match tokio::fs::remove_file(path).await {
                Ok(()) => break,
                Err(e) => {
                    attempts += 1;
                    if attempts == 5 {
                        warn!(path = %path.display(), error = %e, "Failed to remove plaintext session file after retries");
                    } else {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            }
        }
        for ext in ["session-shm", "session-wal"] {
            let aux = path.with_extension(ext);
            if tokio::fs::try_exists(&aux).await.unwrap_or(false)
                && let Err(e) = tokio::fs::remove_file(&aux).await
            {
                warn!(path = %aux.display(), error = %e, "Failed to remove SQLite auxiliary file");
            }
        }
    }
}

impl Drop for SessionFileGuard {
    fn drop(&mut self) {
        if self.armed {
            warn!(path = %self.path.display(), "SessionFileGuard dropped while armed; cleaning up plaintext session files");
            Self::cleanup_sync(&self.path);
        }
    }
}

pub struct AuthenticatedClient {
    pub client: Client,
    pub updates: mpsc::Receiver<UpdatesLike>,
    pub phone: String,
    pub session_password: Option<String>,
    pub session_guard: Option<SessionFileGuard>,
    pool_handle: SenderPoolHandle,
    runner_task: Option<JoinHandle<()>>,
}

impl AuthenticatedClient {
    /// Gracefully stops the underlying MTProto sender pool and awaits its completion
    /// so SQLite file handles are released cleanly before re-encrypting the `.session` file.
    pub async fn shutdown(&mut self) {
        self.pool_handle.quit();
        if let Some(task) = self.runner_task.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task).await;
        }
    }

    /// Takes ownership of the shutdown primitives (`SenderPoolHandle` + runner task) for deferred teardown.
    pub fn take_pool_shutdown(&mut self) -> (SenderPoolHandle, Option<JoinHandle<()>>) {
        (self.pool_handle.clone(), self.runner_task.take())
    }
}

pub struct PendingLogin {
    client: Client,
    token: LoginToken,
    session_path: PathBuf,
    api_id: i32,
    api_hash: String,
    phone: String,
    updates: mpsc::Receiver<UpdatesLike>,
    session_guard: Option<SessionFileGuard>,
    pool_handle: SenderPoolHandle,
    runner_task: Option<JoinHandle<()>>,
}

impl Drop for PendingLogin {
    fn drop(&mut self) {
        self.pool_handle.quit();
    }
}

#[derive(Default)]
pub struct GrammersAuthGateway;

impl GrammersAuthGateway {
    /// Captures the latest SQLite session state from disk, re-encrypts it with the password,
    /// persists it to the session repository, and securely removes plaintext SQLite files.
    pub async fn persist_and_secure(
        &self,
        phone: &str,
        password: &str,
        repository: &mut (impl SessionRepository + ?Sized),
    ) -> Result<(), OxideError> {
        let path = session_path(phone);
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            let bytes = tokio::time::timeout(IO_TIMEOUT, tokio::fs::read(&path))
                .await
                .map_err(|_| AuthError::Timeout("Read SQLite session file".to_string()))?
                .map_err(|error| AuthError::SessionStorage(error.to_string()))?;
            let salt = crypto::generate_salt()?;
            let encrypted =
                crypto::encrypt_string_async(password, &salt, &hex::encode(bytes)).await?;

            let (api_id, api_hash) = match repository.session(phone) {
                Some(existing) => (existing.api_id, existing.api_hash),
                None => (
                    crate::domain::ApiId::new(0),
                    crate::domain::ApiHash::new(""),
                ),
            };

            let updated_session = SavedSession {
                salt: URL_SAFE_NO_PAD.encode(salt),
                api_id,
                api_hash,
                session_string: encrypted,
            };

            repository
                .save_session(phone.to_string(), updated_session)
                .await?;
            info!(phone = %PhoneNumber::new(phone).masked(), "Persisted and re-encrypted session to repository");

            // Clean up plaintext SQLite file and temporary WAL/SHM files asynchronously
            SessionFileGuard::cleanup_async(&path).await;
            info!(phone = %PhoneNumber::new(phone).masked(), "Cleaned up plaintext temporary session files");
        }
        Ok(())
    }
}

async fn connect_session(
    path: &Path,
    api_id: i32,
) -> Result<
    (
        Client,
        mpsc::Receiver<UpdatesLike>,
        SenderPoolHandle,
        JoinHandle<()>,
    ),
    OxideError,
> {
    let session = tokio::time::timeout(IO_TIMEOUT, SqliteSession::open(path))
        .await
        .map_err(|_| AuthError::Timeout("Open SQLite session".to_string()))?
        .map_err(|error| AuthError::SessionStorage(error.to_string()))?;
    let SenderPool {
        runner,
        handle,
        updates,
        ..
    } = SenderPool::new(Arc::new(session), api_id);
    let thin_handle = handle.thin.clone();
    let runner_task = tokio::spawn(runner.run());
    Ok((Client::new(handle), updates, thin_handle, runner_task))
}

fn session_path(phone: &str) -> PathBuf {
    let clean_phone = PhoneNumber::new(phone).clean_digits();
    let safe_name = if clean_phone.is_empty() {
        "session".to_string()
    } else {
        clean_phone
    };
    PathBuf::from("data")
        .join("sessions")
        .join(format!("{safe_name}.session"))
}

impl ConnectedSession for GrammersAuthGateway {
    type Connected = AuthenticatedClient;
}

#[async_trait]
impl SessionRestorer for GrammersAuthGateway {
    async fn restore(
        &self,
        phone: &str,
        password: &str,
        session: SavedSession,
    ) -> Result<Self::Connected, OxideError> {
        info!(phone = %PhoneNumber::new(phone).masked(), "Starting saved-session login");
        let salt: [u8; 16] = URL_SAFE_NO_PAD
            .decode(&session.salt)
            .map_err(|error| AuthError::DecryptionFailed(error.to_string()))?
            .try_into()
            .map_err(|_| AuthError::DecryptionFailed("Invalid salt length".to_string()))?;
        let session_hex = crypto::decrypt_string_async(password, &salt, &session.session_string)
            .await
            .map_err(|error| AuthError::DecryptionFailed(error.to_string()))?;
        let bytes = hex::decode(session_hex)
            .map_err(|error| AuthError::DecryptionFailed(error.to_string()))?;

        let path = session_path(phone);
        if let Some(parent) = path.parent() {
            tokio::time::timeout(IO_TIMEOUT, tokio::fs::create_dir_all(parent))
                .await
                .map_err(|_| AuthError::Timeout("Create session directory".to_string()))?
                .map_err(|error| AuthError::SessionStorage(error.to_string()))?;
        }
        tokio::time::timeout(IO_TIMEOUT, tokio::fs::write(&path, bytes))
            .await
            .map_err(|_| AuthError::Timeout("Write session file".to_string()))?
            .map_err(|error| AuthError::SessionStorage(error.to_string()))?;
        let guard = SessionFileGuard::new(path.clone());
        let (client, updates, pool_handle, runner_task) =
            connect_session(&path, session.api_id.raw()).await?;
        info!(phone = %PhoneNumber::new(phone).masked(), "Saved-session login completed");
        Ok(AuthenticatedClient {
            client,
            updates,
            phone: phone.to_string(),
            session_password: Some(password.to_string()),
            session_guard: Some(guard),
            pool_handle,
            runner_task: Some(runner_task),
        })
    }
}

#[async_trait]
impl InteractiveAuthenticator for GrammersAuthGateway {
    type PendingLogin = PendingLogin;
    type PasswordToken = PasswordToken;

    async fn request_login_code(
        &self,
        phone: &str,
        api_id: i32,
        api_hash: &str,
    ) -> Result<Self::PendingLogin, OxideError> {
        info!(phone = %PhoneNumber::new(phone).masked(), api_id, "Starting manual Telegram login");
        let path = session_path(phone);
        if let Some(parent) = path.parent() {
            tokio::time::timeout(IO_TIMEOUT, tokio::fs::create_dir_all(parent))
                .await
                .map_err(|_| AuthError::Timeout("Create session directory".to_string()))?
                .map_err(|error| AuthError::SessionStorage(error.to_string()))?;
        }
        let guard = SessionFileGuard::new(path.clone());
        let (client, updates, pool_handle, runner_task) = connect_session(&path, api_id).await?;
        let token =
            tokio::time::timeout(NETWORK_TIMEOUT, client.request_login_code(phone, api_hash))
                .await
                .map_err(|_| AuthError::Timeout("Request login code".to_string()))?
                .map_err(AuthError::InvocationError)?;
        info!(phone = %PhoneNumber::new(phone).masked(), "Telegram login code requested");
        Ok(PendingLogin {
            client,
            token,
            session_path: path,
            api_id,
            api_hash: api_hash.to_string(),
            phone: phone.to_string(),
            updates,
            session_guard: Some(guard),
            pool_handle,
            runner_task: Some(runner_task),
        })
    }

    async fn sign_in(
        &self,
        pending: &Self::PendingLogin,
        code: &str,
    ) -> Result<SignInStatus<Self::PasswordToken>, OxideError> {
        let sign_in_res = tokio::time::timeout(
            NETWORK_TIMEOUT,
            pending.client.sign_in(&pending.token, code),
        )
        .await
        .map_err(|_| AuthError::Timeout("Telegram sign-in".to_string()))?;

        match sign_in_res {
            Ok(_) => Ok(SignInStatus::Authorized),
            Err(SignInError::PasswordRequired(token)) => {
                info!("Telegram account requires 2FA");
                Ok(SignInStatus::PasswordRequired(token))
            }
            Err(error) => {
                warn!(error = %error, "Telegram sign-in failed");
                Err(AuthError::SignIn(Box::new(error)).into())
            }
        }
    }

    async fn check_password(
        &self,
        pending: &Self::PendingLogin,
        token: Self::PasswordToken,
        password: &str,
    ) -> Result<(), OxideError> {
        tokio::time::timeout(
            NETWORK_TIMEOUT,
            pending.client.check_password(token, password),
        )
        .await
        .map_err(|_| AuthError::Timeout("Check 2FA password".to_string()))?
        .map_err(|error| AuthError::SignIn(Box::new(error)))?;
        Ok(())
    }

    async fn capture_session(
        &self,
        pending: &Self::PendingLogin,
        password: &str,
    ) -> Result<SavedSession, OxideError> {
        let bytes = tokio::time::timeout(IO_TIMEOUT, tokio::fs::read(&pending.session_path))
            .await
            .map_err(|_| AuthError::Timeout("Read session path".to_string()))?
            .map_err(|error| AuthError::SessionStorage(error.to_string()))?;
        let salt = crypto::generate_salt()?;
        let encrypted = crypto::encrypt_string_async(password, &salt, &hex::encode(bytes)).await?;
        info!("Encrypted Telegram session captured");
        Ok(SavedSession {
            salt: URL_SAFE_NO_PAD.encode(salt),
            api_id: crate::domain::ApiId::new(pending.api_id),
            api_hash: crate::domain::ApiHash::new(pending.api_hash.clone()),
            session_string: encrypted,
        })
    }

    fn complete(&self, mut pending: Self::PendingLogin, password: &str) -> Self::Connected {
        AuthenticatedClient {
            client: pending.client.clone(),
            updates: std::mem::replace(&mut pending.updates, mpsc::channel(1).1),
            phone: pending.phone.clone(),
            session_password: Some(password.to_string()),
            session_guard: pending.session_guard.take(),
            pool_handle: pending.pool_handle.clone(),
            runner_task: pending.runner_task.take(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_file_guard_cleans_up_on_drop_when_armed() {
        let temp_dir = std::env::temp_dir().join(format!("guard_test_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let session_file = temp_dir.join("test.session");
        let wal_file = temp_dir.join("test.session-wal");
        let shm_file = temp_dir.join("test.session-shm");

        std::fs::write(&session_file, b"sqlite data").unwrap();
        std::fs::write(&wal_file, b"wal data").unwrap();
        std::fs::write(&shm_file, b"shm data").unwrap();

        assert!(session_file.exists());
        assert!(wal_file.exists());
        assert!(shm_file.exists());

        {
            let _guard = SessionFileGuard::new(session_file.clone());
            // Guard goes out of scope here
        }

        assert!(!session_file.exists());
        assert!(!wal_file.exists());
        assert!(!shm_file.exists());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_session_file_guard_does_not_delete_when_disarmed() {
        let temp_dir =
            std::env::temp_dir().join(format!("guard_disarm_test_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let session_file = temp_dir.join("test.session");
        std::fs::write(&session_file, b"sqlite data").unwrap();

        {
            let mut guard = SessionFileGuard::new(session_file.clone());
            guard.disarm();
        }

        assert!(session_file.exists());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
