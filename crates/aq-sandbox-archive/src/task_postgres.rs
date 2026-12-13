//! Fixed, disposable DockerLocal PostgreSQL service.
pub const ROOT: &str = "/run/aq-postgres";
pub const TMPFS: &str = "rw,nosuid,nodev,noexec,mode=1777,size=256m";
/// The URL has CI's service-container shape (user postgres, password test,
/// port 5432). The server listens on the sandbox's own loopback only.
pub const ENV: [(&str, &str); 5] = [
    ("PGHOST", "127.0.0.1"),
    ("PGPORT", "5432"),
    ("PGUSER", "postgres"),
    ("PGDATABASE", "postgres"),
    (
        "DATABASE_URL",
        "postgres://postgres:test@127.0.0.1:5432/postgres",
    ),
];
pub const NOTE: &str = "\nTask PostgreSQL is ready before the harness starts, empty, on this sandbox's loopback at 127.0.0.1:5432. Connect with `psql \"$DATABASE_URL\"` (postgres://postgres:test@127.0.0.1:5432/postgres, as in CI) or use the PGHOST, PGPORT, PGUSER and PGDATABASE variables. Its data is local to this attempt and is discarded when the sandbox stops.\n";

pub fn command(runner: &str) -> Vec<String> {
    [
        "/bin/bash",
        "-c",
        include_str!("task-postgres-gate.sh"),
        "aq-task-postgres",
        runner,
    ]
    .map(str::to_owned)
    .into()
}

pub fn startup_failure(code: i32) -> Option<&'static str> {
    match code {
        95 => {
            Some("Required PostgreSQL tools or the unprivileged database account are unavailable.")
        }
        96 => Some("Required task PostgreSQL did not become ready before launch."),
        _ => None,
    }
}

/// Only the DockerLocal backend invokes this fixed setup, as an unprivileged user.
pub const BOOTSTRAP: &str = include_str!("task-postgres.sh");

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// A sandbox whose daemon maps no UID for the database account (single-UID)
    /// is refused at once with 95, and the harness never runs.
    #[test]
    fn gate_refuses_at_once_without_a_mapped_database_account() {
        let dir = tempfile::tempdir().unwrap();
        let id = dir.path().join("id");
        std::fs::write(&id, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&id, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:/usr/bin:/bin", dir.path().display());
        let marker = dir.path().join("harness-ran");
        let harness = format!("touch '{}'", marker.display());
        let argv = super::command(&harness);
        let started = Instant::now();
        let out = Command::new(&argv[0])
            .args(&argv[1..])
            .env("PATH", path)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(95));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(String::from_utf8_lossy(&out.stderr).contains("postgres_capability_missing"));
        assert!(!marker.exists());
        assert_eq!(
            super::startup_failure(95),
            Some("Required PostgreSQL tools or the unprivileged database account are unavailable.")
        );
    }
}

/// Retained by the node-side driver after observing the fixed gate's marker.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct GateOutcome {
    pub provided: bool,
    pub version: Option<String>,
}
pub const GATE_STATUS: &str = "/run/aq-postgres/gate-status";
pub const VERSION: &str = "/run/aq-postgres/version";
impl GateOutcome {
    pub fn observed(status: &[u8], version: &[u8]) -> Self {
        let version = std::str::from_utf8(version)
            .ok()
            .map(str::trim)
            .filter(|v| !v.is_empty() && v.len() <= 64 && !v.chars().any(char::is_control))
            .map(str::to_owned);
        Self {
            provided: status == b"0\n",
            version,
        }
    }
}
