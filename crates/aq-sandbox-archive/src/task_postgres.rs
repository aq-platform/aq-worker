//! Fixed, disposable DockerLocal PostgreSQL service.
pub const ROOT: &str = "/run/aq-postgres";
// Concurrent test databases and WAL share this on-demand space within the sandbox memory limit.
pub const TMPFS: &str = "rw,nosuid,nodev,noexec,mode=1777,size=2g";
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

/// The template accounts a task PostgreSQL needs mapped in the sandbox: the runner (10001) and
/// the database account `agent` (10002). Packaging's `Dockerfile.os` creates both.
pub const ACCOUNTS: [u64; 2] = [10001, 10002];

/// Wrap the harness in the readiness gate only for a provisioned attempt.
pub fn command(runner: String, required: bool) -> Vec<String> {
    let mut argv = vec!["/bin/bash".into(), "-c".into()];
    if required {
        argv.push(include_str!("task-postgres-gate.sh").into());
        argv.push("aq-task-postgres".into());
    }
    argv.push(runner);
    argv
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
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    #[test]
    fn gate_launches_only_after_success_and_reserves_provisioning_exit_codes() {
        let dir = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(dir.path()).unwrap().uid();
        let id = dir.path().join("id");
        std::fs::write(&id, format!("#!/bin/sh\necho {uid}\n")).unwrap();
        std::fs::set_permissions(&id, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = include_str!("task-postgres-gate.sh")
            .replace("/run/aq-postgres", dir.path().to_str().unwrap())
            .replace(
                "/aq/private/material",
                dir.path().join("material").to_str().unwrap(),
            );
        let marker = dir.path().join("harness-ran");
        let gate = dir.path().join("gate-status");
        for (status, harness_exit, expected, ran) in [
            ("0", 0, 0, true),
            ("95", 0, 95, false),
            ("96", 0, 96, false),
            ("invalid", 0, 96, false),
            ("0", 95, 97, true),
            ("0", 96, 97, true),
        ] {
            let _ = std::fs::remove_file(&marker);
            let _ = std::fs::remove_file(&gate);
            std::fs::write(dir.path().join("status"), format!("{status}\n")).unwrap();
            let harness = format!("touch '{}'; exit {harness_exit}", marker.display());
            let output = Command::new("/bin/bash")
                .args(["-c", &script, "aq-task-postgres", &harness])
                .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(expected));
            assert_eq!(marker.exists(), ran);
            assert_eq!(gate.exists(), ran);
            if ran {
                assert_eq!(std::fs::read(&gate).unwrap(), b"0\n");
            }
        }
    }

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
        let argv = super::command(harness, true);
        let out = Command::new(&argv[0])
            .args(&argv[1..])
            .env("PATH", path)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(95));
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
    const FILE: &str = "postgres-gate.json";

    pub fn retain(&self, dir: &std::path::Path) -> anyhow::Result<()> {
        let pending = dir.join("postgres-gate.tmp");
        crate::private_write(&pending, &serde_json::to_vec(self)?)?;
        std::fs::rename(pending, dir.join(Self::FILE))?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    pub fn load(dir: &std::path::Path) -> anyhow::Result<Option<Self>> {
        match std::fs::read(dir.join(Self::FILE)) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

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
