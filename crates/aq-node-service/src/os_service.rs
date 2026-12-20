//! The OS service layer: systemd user units on Linux (spec 0007 §7.2). macOS launchd is reserved
//! for phase 5. Nothing here runs systemctl except through a `HostProbe`.
use crate::enrollment_file::write_private;
use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};

pub struct UnitSpec {
    pub profile: String,
    pub aq_worker: PathBuf,
    pub service_toml: PathBuf,
    pub requires_sandbox_unit: bool,
    /// systemd's TimeoutStopSec for this instance (`ServiceConfig::stop_timeout_secs`).
    pub stop_timeout_secs: u64,
}
#[derive(Debug, PartialEq, Eq)]
pub enum ServiceState {
    Active,
    Inactive,
    Failed,
    NotInstalled,
    Other(String),
}
pub trait ServiceManager {
    fn kind(&self) -> &'static str;
    /// Writes the unit and the instance's stop timeout, reloads, and enables
    /// `aq-node@<profile>.service`: started now, or restarted when already active (a new
    /// enrollment's credentials take effect).
    fn install(&self, spec: &UnitSpec) -> Result<()>;
    /// Disables and stops the instance; the template stays while other instances use it.
    fn uninstall(&self, profile: &str) -> Result<()>;
    fn start(&self, profile: &str) -> Result<()>;
    fn stop(&self, profile: &str) -> Result<()>;
    fn status(&self, profile: &str) -> Result<ServiceState>;
    /// The umask the instance runs with: its main process's while it runs, else the one its
    /// unit (with drop-ins) gives it. `None` when the service manager does not say.
    fn umask(&self, _profile: &str) -> Result<Option<u32>> {
        Ok(None)
    }
}
/// The umask the worker service runs with (`UMask=` in the unit). A worker's Git creates the
/// slot worktrees, and the result source check (aq-worker `native/result/roots.rs`) refuses a
/// Git root or workspace that is group- or world-writable; under Ubuntu's default user umask
/// 0002 every attempt would fail that check.
pub const WORKER_UMASK: u32 = 0o022;
/// Whether `mask` lets the worker create group- or world-writable directories, which the
/// result source check refuses.
pub fn permissive_umask(mask: u32) -> bool {
    mask & WORKER_UMASK != WORKER_UMASK
}
/// The `Umask:` line of a `/proc/<pid>/status`.
fn status_umask(status: &str) -> Option<u32> {
    let value = status.lines().find_map(|l| l.strip_prefix("Umask:"))?;
    u32::from_str_radix(value.trim(), 8).ok()
}
pub trait HostProbe {
    fn read(&self, path: &str) -> Option<String>;
    /// Exit code and the combined trimmed output.
    fn run(&self, argv: &[&str]) -> Result<(i32, String)>;
}
pub struct RealHost;
impl HostProbe for RealHost {
    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
    fn run(&self, argv: &[&str]) -> Result<(i32, String)> {
        let (program, args) = argv.split_first().context("empty command")?;
        let out = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("run {program}"))?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok((out.status.code().unwrap_or(-1), text.trim().to_owned()))
    }
}

#[derive(Debug)]
pub struct Preflight {
    pub wsl: bool,
    pub linger: bool,
}
/// Linux only. Errors when PID 1 is not systemd (on WSL with the wsl.conf instruction) or the
/// user manager is offline. `linger` says whether the service survives logout.
pub fn preflight(host: &dyn HostProbe) -> Result<Preflight> {
    let wsl = host
        .read("/proc/sys/kernel/osrelease")
        .is_some_and(|r| r.to_lowercase().contains("microsoft"));
    if host
        .read("/proc/1/comm")
        .is_none_or(|c| c.trim() != "systemd")
    {
        if wsl {
            bail!(
                "WSL2 needs systemd: add\n[boot]\nsystemd=true\nto /etc/wsl.conf, then run `wsl --shutdown` from Windows"
            );
        }
        bail!(
            "systemd is not PID 1 on this machine; the worker service needs a systemd user manager"
        );
    }
    let (code, out) = host.run(&["systemctl", "--user", "is-system-running"])?;
    if code == 1 && out.contains("offline") {
        bail!(
            "the systemd user manager is offline; log in with a full session or run `loginctl enable-linger $USER`"
        );
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "unknown".into());
    let linger = host
        .run(&["loginctl", "show-user", &user, "-p", "Linger", "--value"])
        .is_ok_and(|(code, out)| code == 0 && out == "yes");
    Ok(Preflight { wsl, linger })
}

const TEMPLATE: &str = "aq-node@.service";
pub struct SystemdUser<H: HostProbe> {
    pub unit_dir: PathBuf,
    pub host: H,
}
/// The template unit; `%i` is the profile. A user unit cannot order itself after the system's
/// network-online.target, so none is named: the slots retry the server with backoff instead.
/// TimeoutStopSec is per instance (`render_stop_dropin`); 150 s is the default grace's.
/// UMask is [`WORKER_UMASK`], whatever the user manager's default umask is.
/// KillMode=process: a stop or restart signals only the worker. The session hosts it started
/// keep their agents running and the next start re-adopts them; the worker's aq-git children
/// die with it (parent-death signal).
pub fn render_unit(spec: &UnitSpec) -> String {
    let sandbox = if spec.requires_sandbox_unit {
        "Requires=aq-sandbox-podman.service\nAfter=aq-sandbox-podman.service\n"
    } else {
        ""
    };
    format!(
        "# AQ worker service (spec 0007 §7.2). Installed by `aq-worker service install`.\n\
[Unit]\n\
Description=AQ worker service (%i)\n\
{sandbox}StartLimitIntervalSec=0\n\
\n\
[Service]\n\
Type=exec\n\
UMask={:04o}\n\
ExecStart={} run --service-config %h/.config/agent-q/service/%i/service.toml\n\
Restart=always\n\
RestartSec=10\n\
KillMode=process\n\
TimeoutStopSec=150\n\
Environment=RUST_LOG=info\n\
\n\
[Install]\n\
WantedBy=default.target\n",
        WORKER_UMASK,
        spec.aq_worker.display()
    )
}
/// `aq-node@<profile>.service.d/stop.conf`: the profile's shutdown grace plus the margin.
pub fn render_stop_dropin(spec: &UnitSpec) -> String {
    format!(
        "# Installed by `aq-worker service install`: shutdown_grace_ms plus the stop margin.\n[Service]\nTimeoutStopSec={}\n",
        spec.stop_timeout_secs
    )
}
impl<H: HostProbe> SystemdUser<H> {
    fn dropin_dir(&self, instance: &str) -> PathBuf {
        self.unit_dir.join(format!("{instance}.d"))
    }
    fn systemctl(&self, args: &[&str]) -> Result<String> {
        let argv: Vec<&str> = ["systemctl", "--user"]
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        let (code, out) = self.host.run(&argv)?;
        ensure!(
            code == 0,
            "systemctl {} failed ({code}): {out}",
            args.join(" ")
        );
        Ok(out)
    }
    fn instance(profile: &str) -> Result<String> {
        ensure!(
            crate::config::valid_profile(profile),
            "invalid profile name"
        );
        Ok(format!("aq-node@{profile}.service"))
    }
    fn others_enabled(&self) -> bool {
        std::fs::read_dir(self.unit_dir.join("default.target.wants")).is_ok_and(|d| {
            d.flatten().any(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with("aq-node@") && n.ends_with(".service")
            })
        })
    }
}
impl<H: HostProbe> ServiceManager for SystemdUser<H> {
    fn kind(&self) -> &'static str {
        "systemd-user"
    }
    fn install(&self, spec: &UnitSpec) -> Result<()> {
        let instance = Self::instance(&spec.profile)?;
        ensure!(
            spec.aq_worker.is_absolute(),
            "the aq-worker path must be absolute"
        );
        write_unit(&self.unit_dir.join(TEMPLATE), render_unit(spec).as_bytes())?;
        let dropin = self.dropin_dir(&instance).join("stop.conf");
        write_unit(&dropin, render_stop_dropin(spec).as_bytes())?;
        self.systemctl(&["daemon-reload"])?;
        if self.status(&spec.profile)? == ServiceState::Active {
            self.systemctl(&["enable", &instance])?;
            return self.systemctl(&["restart", &instance]).map(drop);
        }
        self.systemctl(&["enable", "--now", &instance]).map(drop)
    }
    fn uninstall(&self, profile: &str) -> Result<()> {
        let instance = Self::instance(profile)?;
        self.systemctl(&["disable", "--now", &instance])?;
        match std::fs::remove_dir_all(self.dropin_dir(&instance)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("remove the instance drop-in"),
        }
        if !self.others_enabled() {
            match std::fs::remove_file(self.unit_dir.join(TEMPLATE)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).context("remove the unit template"),
            }
            self.systemctl(&["daemon-reload"])?;
        }
        Ok(())
    }
    fn start(&self, profile: &str) -> Result<()> {
        self.systemctl(&["start", &Self::instance(profile)?])
            .map(drop)
    }
    fn stop(&self, profile: &str) -> Result<()> {
        self.systemctl(&["stop", &Self::instance(profile)?])
            .map(drop)
    }
    fn status(&self, profile: &str) -> Result<ServiceState> {
        let instance = Self::instance(profile)?;
        if !self.unit_dir.join(TEMPLATE).exists() {
            return Ok(ServiceState::NotInstalled);
        }
        let (_, out) = self
            .host
            .run(&["systemctl", "--user", "is-active", &instance])?;
        Ok(match out.as_str() {
            "active" => ServiceState::Active,
            "inactive" => ServiceState::Inactive,
            "failed" => ServiceState::Failed,
            other => ServiceState::Other(other.to_owned()),
        })
    }
    fn umask(&self, profile: &str) -> Result<Option<u32>> {
        let instance = Self::instance(profile)?;
        let show = |property: &str| -> Result<String> {
            let property = format!("--property={property}");
            let argv = [
                "systemctl",
                "--user",
                "show",
                &instance,
                &property,
                "--value",
            ];
            Ok(self.host.run(&argv)?.1)
        };
        if let Ok(pid) = show("MainPID")?.parse::<u32>()
            && pid > 0
            && let Some(mask) = (self.host.read(&format!("/proc/{pid}/status")))
                .as_deref()
                .and_then(status_umask)
        {
            return Ok(Some(mask));
        }
        Ok(u32::from_str_radix(show("UMask")?.trim(), 8).ok())
    }
}
/// A unit file is world-readable by convention, but written through the same private rename.
fn write_unit(path: &Path, body: &[u8]) -> Result<()> {
    write_private(path, body)
}

/// The service manager of this OS.
#[cfg(target_os = "linux")]
pub fn detect() -> Result<Box<dyn ServiceManager>> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })
        .context("HOME is not set")?;
    Ok(Box::new(SystemdUser {
        unit_dir: base.join("systemd/user"),
        host: RealHost,
    }))
}
#[cfg(target_os = "macos")]
pub fn detect() -> Result<Box<dyn ServiceManager>> {
    bail!("launchd service is spec 0007 phase 5")
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn detect() -> Result<Box<dyn ServiceManager>> {
    bail!("this operating system has no worker service layer")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::HashMap};

    #[derive(Default)]
    struct FakeHost {
        files: HashMap<&'static str, &'static str>,
        replies: HashMap<&'static str, (i32, &'static str)>,
        ran: RefCell<Vec<Vec<String>>>,
    }
    impl HostProbe for FakeHost {
        fn read(&self, path: &str) -> Option<String> {
            self.files.get(path).map(|s| s.to_string())
        }
        fn run(&self, argv: &[&str]) -> Result<(i32, String)> {
            self.ran
                .borrow_mut()
                .push(argv.iter().map(|s| s.to_string()).collect());
            let key = if argv[0] == "loginctl" {
                "loginctl"
            } else if argv.get(2) == Some(&"show") {
                argv.get(4).copied().unwrap_or("")
            } else {
                argv.get(2).copied().unwrap_or("")
            };
            let (code, out) = self.replies.get(key).copied().unwrap_or((0, ""));
            Ok((code, out.to_owned()))
        }
    }
    fn spec(requires: bool) -> UnitSpec {
        UnitSpec {
            profile: "local".into(),
            aq_worker: "/opt/aq/aq-worker".into(),
            service_toml: "/c/service.toml".into(),
            requires_sandbox_unit: requires,
            stop_timeout_secs: 150,
        }
    }

    #[test]
    fn unit_renders_exactly() {
        let golden =
            "# AQ worker service (spec 0007 §7.2). Installed by `aq-worker service install`.
[Unit]
Description=AQ worker service (%i)
Requires=aq-sandbox-podman.service
After=aq-sandbox-podman.service
StartLimitIntervalSec=0

[Service]
Type=exec
UMask=0022
ExecStart=/opt/aq/aq-worker run --service-config %h/.config/agent-q/service/%i/service.toml
Restart=always
RestartSec=10
KillMode=process
TimeoutStopSec=150
Environment=RUST_LOG=info

[Install]
WantedBy=default.target
";
        assert_eq!(render_unit(&spec(true)), golden);
        let bare = render_unit(&spec(false));
        assert!(
            !bare.contains("After=") && !bare.contains("Requires=") && !bare.contains("podman")
        );
        assert!(!render_unit(&spec(true)).contains("network-online"));
    }
    /// 2026-11-28: a hosted worker under the user manager's umask 0002 made group-writable
    /// worktrees, and every attempt failed the result source owner/mode check. The installed
    /// unit sets UMask=0022, so the directories its worker creates pass that check even when
    /// the login umask is 0002.
    #[test]
    fn installed_unit_runs_the_worker_with_umask_0022() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let manager = SystemdUser {
            unit_dir: dir.path().join("systemd/user"),
            host: FakeHost::default(),
        };
        manager.install(&spec(false)).unwrap();
        let unit =
            std::fs::read_to_string(dir.path().join("systemd/user/aq-node@.service")).unwrap();
        let service = unit
            .split("[Service]\n")
            .nth(1)
            .unwrap()
            .split("\n[")
            .next()
            .unwrap();
        let value = service
            .lines()
            .find_map(|l| l.strip_prefix("UMask="))
            .expect("the unit sets UMask");
        assert_eq!(value, "0022");
        // What systemd does with it: the login umask (0002) replaced by the unit's.
        let worktree = dir.path().join("slots/1/current/git/worktrees/attempt");
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("umask 0002 && umask {value} && mkdir -p \"$0\""))
            .arg(&worktree)
            .status()
            .unwrap();
        assert!(status.success());
        for path in [worktree.as_path(), worktree.parent().unwrap()] {
            let m = std::fs::metadata(path).unwrap();
            // The result source check of aq-worker native/result/roots.rs open().
            assert!(
                m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0,
                "{} mode {:o}",
                path.display(),
                m.mode()
            );
        }
    }
    #[test]
    fn umask_is_the_running_workers_else_the_units() {
        let dir = tempfile::tempdir().unwrap();
        let running = SystemdUser {
            unit_dir: dir.path().to_path_buf(),
            host: FakeHost {
                files: [(
                    "/proc/42/status",
                    "Name:\taq-worker\nUmask:\t0002\nState:\tS\n",
                )]
                .into(),
                replies: [
                    ("--property=MainPID", (0, "42")),
                    ("--property=UMask", (0, "0022")),
                ]
                .into(),
                ..Default::default()
            },
        };
        assert_eq!(running.umask("local").unwrap(), Some(0o002));
        assert!(permissive_umask(0o002) && permissive_umask(0o020) && permissive_umask(0));
        assert!(!permissive_umask(0o022) && !permissive_umask(0o077));
        let stopped = SystemdUser {
            unit_dir: dir.path().to_path_buf(),
            host: FakeHost {
                replies: [
                    ("--property=MainPID", (0, "0")),
                    ("--property=UMask", (0, "0022")),
                ]
                .into(),
                ..Default::default()
            },
        };
        assert_eq!(stopped.umask("local").unwrap(), Some(0o022));
        assert_eq!(
            *stopped.host.ran.borrow().last().unwrap(),
            [
                "systemctl",
                "--user",
                "show",
                "aq-node@local.service",
                "--property=UMask",
                "--value"
            ]
        );
        let unknown = SystemdUser {
            unit_dir: dir.path().to_path_buf(),
            host: FakeHost::default(),
        };
        assert_eq!(unknown.umask("local").unwrap(), None);
        assert!(unknown.umask("Bad").is_err());
    }
    #[test]
    fn preflight_explains_wsl_without_systemd() {
        let host = FakeHost {
            files: [
                ("/proc/1/comm", "init\n"),
                (
                    "/proc/sys/kernel/osrelease",
                    "5.15.0-Microsoft-standard-WSL2\n",
                ),
            ]
            .into(),
            ..Default::default()
        };
        let e = preflight(&host).unwrap_err().to_string();
        assert!(
            e.contains("[boot]\nsystemd=true") && e.contains("wsl --shutdown"),
            "{e}"
        );
        let plain = FakeHost {
            files: [("/proc/1/comm", "init\n")].into(),
            ..Default::default()
        };
        assert!(!preflight(&plain).unwrap_err().to_string().contains("wsl"));
        let offline = FakeHost {
            files: [("/proc/1/comm", "systemd\n")].into(),
            replies: [("is-system-running", (1, "offline"))].into(),
            ..Default::default()
        };
        assert!(
            preflight(&offline)
                .unwrap_err()
                .to_string()
                .contains("offline")
        );
    }
    #[test]
    fn preflight_reports_linger() {
        let files = [
            ("/proc/1/comm", "systemd\n"),
            ("/proc/sys/kernel/osrelease", "6.1.0-microsoft\n"),
        ];
        let on = FakeHost {
            files: files.into(),
            replies: [("loginctl", (0, "yes"))].into(),
            ..Default::default()
        };
        let p = preflight(&on).unwrap();
        assert!(p.wsl && p.linger);
        let off = FakeHost {
            files: files.into(),
            replies: [("loginctl", (0, "no"))].into(),
            ..Default::default()
        };
        assert!(!preflight(&off).unwrap().linger);
    }
    #[test]
    fn install_runs_daemon_reload_then_enable_now() {
        let dir = tempfile::tempdir().unwrap();
        let manager = SystemdUser {
            unit_dir: dir.path().join("systemd/user"),
            host: FakeHost::default(),
        };
        manager.install(&spec(true)).unwrap();
        assert_eq!(
            *manager.host.ran.borrow(),
            [
                vec!["systemctl", "--user", "daemon-reload"],
                vec!["systemctl", "--user", "is-active", "aq-node@local.service"],
                vec![
                    "systemctl",
                    "--user",
                    "enable",
                    "--now",
                    "aq-node@local.service"
                ]
            ]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("systemd/user/aq-node@.service")).unwrap(),
            render_unit(&spec(true))
        );
        let failing = SystemdUser {
            unit_dir: dir.path().join("u2"),
            host: FakeHost {
                replies: [("daemon-reload", (1, "boom"))].into(),
                ..Default::default()
            },
        };
        assert!(
            failing
                .install(&spec(true))
                .unwrap_err()
                .to_string()
                .contains("boom")
        );
        assert!(
            manager
                .install(&UnitSpec {
                    profile: "Bad".into(),
                    ..spec(true)
                })
                .is_err()
        );
    }
    /// Review 9a and M3: a re-enrolled, already active instance is restarted (enable --now
    /// alone would keep the old credentials running); the stop timeout follows the grace.
    #[test]
    fn install_restarts_an_active_instance_and_writes_its_stop_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let manager = SystemdUser {
            unit_dir: dir.path().to_path_buf(),
            host: FakeHost {
                replies: [("is-active", (0, "active"))].into(),
                ..Default::default()
            },
        };
        std::fs::write(dir.path().join(TEMPLATE), b"old").unwrap();
        let spec = UnitSpec {
            stop_timeout_secs: 630,
            ..spec(false)
        };
        manager.install(&spec).unwrap();
        let ran: Vec<String> = (manager.host.ran.borrow().iter())
            .map(|a| a[2..].join(" "))
            .collect();
        assert_eq!(
            ran,
            [
                "daemon-reload",
                "is-active aq-node@local.service",
                "enable aq-node@local.service",
                "restart aq-node@local.service"
            ]
        );
        let dropin = dir.path().join("aq-node@local.service.d/stop.conf");
        assert!(
            std::fs::read_to_string(&dropin)
                .unwrap()
                .contains("[Service]\nTimeoutStopSec=630\n")
        );
        assert!(!render_unit(&spec).contains("TimeoutStopSec=630"));
        manager.uninstall("local").unwrap();
        assert!(!dropin.exists());
    }
    #[test]
    fn uninstall_keeps_the_template_while_other_instances_exist() {
        let dir = tempfile::tempdir().unwrap();
        let manager = SystemdUser {
            unit_dir: dir.path().to_path_buf(),
            host: FakeHost::default(),
        };
        manager.install(&spec(false)).unwrap();
        std::fs::create_dir_all(dir.path().join("default.target.wants")).unwrap();
        std::fs::write(
            dir.path()
                .join("default.target.wants/aq-node@other.service"),
            b"",
        )
        .unwrap();
        manager.uninstall("local").unwrap();
        assert!(dir.path().join(TEMPLATE).exists());
        std::fs::remove_file(
            dir.path()
                .join("default.target.wants/aq-node@other.service"),
        )
        .unwrap();
        manager.uninstall("other").unwrap();
        assert!(!dir.path().join(TEMPLATE).exists());
    }
    #[test]
    fn status_maps_is_active_output() {
        let dir = tempfile::tempdir().unwrap();
        let status = |reply: &'static str| {
            let manager = SystemdUser {
                unit_dir: dir.path().to_path_buf(),
                host: FakeHost {
                    replies: [("is-active", (3, reply))].into(),
                    ..Default::default()
                },
            };
            manager.status("local").unwrap()
        };
        assert_eq!(
            status("active"),
            ServiceState::NotInstalled,
            "no template yet"
        );
        std::fs::write(dir.path().join(TEMPLATE), b"").unwrap();
        assert_eq!(status("active"), ServiceState::Active);
        assert_eq!(status("inactive"), ServiceState::Inactive);
        assert_eq!(status("failed"), ServiceState::Failed);
        assert_eq!(
            status("activating"),
            ServiceState::Other("activating".into())
        );
    }
}
