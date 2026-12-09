//! Session and encrypted store management port abstractions.

use crate::application::authentication::SessionRepository;
use crate::errors::OxideError;
use async_trait::async_trait;
use std::path::Path;

/// Persistence and lifecycle operations on encrypted Telegram sessions.
#[async_trait]
pub trait SessionVaultRepository: SessionRepository + Send + Sync {
    /// Removes a stored session by phone number, returning `true` if one existed.
    async fn remove_session(&mut self, phone: &str) -> Result<bool, OxideError>;

    /// Verifies that `password` can decrypt every stored session.
    async fn verify_password(&self, password: &str) -> Result<bool, OxideError>;

    /// Re-encrypts every stored session under `new_password` after validating `current_password`.
    async fn reencrypt_all_sessions(
        &mut self,
        current_password: &str,
        new_password: &str,
    ) -> Result<usize, OxideError>;

    /// Exports decrypted session credentials to `out_path`.
    async fn export_decrypted_sessions(
        &self,
        password: &str,
        out_path: &Path,
    ) -> Result<usize, OxideError>;

    /// Imports plaintext backup sessions from `in_path` and encrypts them with `password`.
    async fn import_decrypted_sessions(
        &mut self,
        password: &str,
        in_path: &Path,
    ) -> Result<usize, OxideError>;
}
