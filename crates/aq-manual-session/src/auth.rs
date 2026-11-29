//! Shared login lease metadata and atomic sandbox installation.
pub use aq_agent_channel::login::LoginLease;
pub const CODEX_AUTH: &str = "/aq/home/.codex/auth.json";
// Under Codex's own write lock (an exclusive flock on `auth.lock`, which Codex holds across
// its read, refresh and write: codex-rs `login/src/auth/storage.rs` `lock_for_write`), so a
// refresh in flight cannot write over the installed login. Replaced by rename: Codex reads
// the file by path and never sees a part of it.
pub const INSTALL_AUTH: &str = "umask 077; d=/aq/home/.codex; exec 9>>\"$d/auth.lock\" && flock 9 && cat > \"$d/auth.json.aq\" && mv -f \"$d/auth.json.aq\" \"$d/auth.json\"";

use crate::transport::container_cli;
use anyhow::Result;
use std::{future::Future, path::Path};
use uuid::Uuid;
use zeroize::Zeroizing;

/// The embedding host supplies its login routes; no worker identity or slot is required.
pub trait LoginStore {
    fn lease(
        &self,
        session: Uuid,
    ) -> impl Future<Output = Result<(Zeroizing<Vec<u8>>, i64)>> + Send;
    fn refresh(
        &self,
        session: Uuid,
        base_version: i64,
        bytes: &[u8],
    ) -> impl Future<Output = Result<(bool, i64)>> + Send;
}
/// Sandbox login synchronization using the manual session's existing write-back rules.
pub struct LoginEndpoint<'a> {
    pub executable: &'a Path,
    pub socket: &'a Path,
    pub container: &'a str,
}
impl LoginEndpoint<'_> {
    pub async fn sync(
        &self,
        store: &impl LoginStore,
        session: Uuid,
        lease: &mut Option<LoginLease>,
        install: bool,
    ) -> Result<()> {
        let (exe, socket, container) = (self.executable, self.socket, self.container);
        let Some(current_lease) = lease.clone() else {
            return Ok(());
        };
        let valid = aq_session_host::PrivateLaunchInput::validate_chatgpt_auth_json;
        let read = ["exec", container, "cat", CODEX_AUTH];
        let current = Zeroizing::new(container_cli(exe, socket, &read, None).await?);
        let mut superseded = false;
        if valid(&current).is_ok() && current_lease.refreshed(&current) {
            match store
                .refresh(session, current_lease.base_version, &current)
                .await?
            {
                (true, version) => {
                    *lease = Some(LoginLease::of_session(&current, session, version)?);
                    return Ok(());
                }
                (false, _) => superseded = true,
            }
        }
        if !install {
            return Ok(());
        }
        let (newest, version) = store.lease(session).await?;
        if superseded || version > current_lease.base_version {
            valid(&newest)?;
            let write = ["exec", "-i", container, "/bin/sh", "-c", INSTALL_AUTH];
            container_cli(exe, socket, &write, Some(&newest)).await?;
            *lease = Some(LoginLease::of_session(&newest, session, version)?);
        }
        Ok(())
    }
}
