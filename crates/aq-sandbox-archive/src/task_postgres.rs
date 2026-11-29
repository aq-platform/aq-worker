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
