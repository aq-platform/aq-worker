//! Fixed launch policy. Resources come from the reservation and mounts only
//! from node-owned inputs and operator-declared aliases.
use super::config::{CHANNEL_TARGET, DockerLocalConfig, WORK_TARGET};
use super::transport::bind;
use crate::backend::{CreateRequest, ResourceLimits, SandboxState};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub use super::transport::sandbox_labels::*;

/// SBX20 per-attempt limit: reservation disk bytes, else the node default.
pub fn disk_limit_bytes(config: &DockerLocalConfig, request: &CreateRequest) -> u64 {
    request
        .resources
        .and_then(|resources| resources.disk_bytes)
        .unwrap_or(config.disk_limit_bytes)
}

/// Limit recorded at create; absent label means the node default.
pub fn disk_limit_from_labels(config: &DockerLocalConfig, labels: &Value) -> Option<u64> {
    match labels.get(LABEL_DISK_LIMIT) {
        None => Some(config.disk_limit_bytes),
        Some(value) => value.as_str()?.parse().ok().filter(|limit| *limit > 0),
    }
}

/// Work-volume create body; hard mode adds a size quota (XFS prjquota).
pub fn volume_body(
    config: &DockerLocalConfig,
    request: &CreateRequest,
    labels: &BTreeMap<String, String>,
) -> Value {
    let mut body = json!({
        "Name": volume_name(&request.name),
        "Driver": "local",
        "Labels": labels,
    });
    if config.hard_disk_limit {
        body["DriverOpts"] = json!({ "o": format!("size={}", disk_limit_bytes(config, request)) });
    }
    body
}

pub fn volume_name(name: &str) -> String {
    format!("{name}-work")
}

/// The complete create body. Callers have already validated `request` against
/// the config: resources present, digest allowlisted, aliases declared.
pub fn create_body(
    config: &DockerLocalConfig,
    request: &CreateRequest,
    image: &str,
    resources: ResourceLimits,
) -> Value {
    let mut mounts = vec![json!({
        "Type": "volume",
        "Source": volume_name(&request.name),
        "Target": WORK_TARGET,
        "ReadOnly": false,
    })];
    for alias in &request.mount_aliases {
        let alias = &config.mount_aliases[alias];
        mounts.push(bind(&alias.host_path, &alias.target, alias.read_only));
    }
    if let (true, Some(root)) = (request.agent_channel, &config.channel_root) {
        let channel = root.join(request.owner.attempt_id.hyphenated().to_string());
        mounts.push(bind(channel, CHANNEL_TARGET, false));
    }
    mounts.extend(config.checkpoint_worker.iter().map(|worker| worker.mount()));
    #[cfg(feature = "provider_records")]
    mounts.extend(config.harness_bundle.iter().map(|bundle| bundle.mount()));
    if let Some((host, target)) = &config.transcript {
        mounts.push(bind(host, target, false));
    }
    for (project, path) in &config.readonly_projects {
        let target = aq_node_git::workspaces::sandbox_path(*project);
        mounts.push(bind(path, target, true));
    }
    let mut body = json!({
        "Image": image,
        "Labels": labels(request),
        "Env": [],
        "WorkingDir": WORK_TARGET,
        "ExposedPorts": {},
        "AttachStdin": config.runner_tty,
        "OpenStdin": config.runner_tty,
        "Tty": config.runner_tty,
        "HostConfig": {
            "Privileged": false,
            "CapAdd": [],
            "CapDrop": ["ALL"],
            "Devices": [],
            "DeviceCgroupRules": [],
            "SecurityOpt": ["no-new-privileges"],
            "NanoCpus": u64::from(resources.cpu_millis) * 1_000_000,
            "Memory": resources.memory_bytes,
            "MemorySwap": resources.memory_bytes,
            "PidsLimit": resources.pids,
            "NetworkMode": if config.loopback_only { "none" } else { "bridge" },
            "PortBindings": {},
            "PublishAllPorts": false,
            "Binds": config.cache_binds,
            "Mounts": mounts,
            "IpcMode": "private",
            "RestartPolicy": { "Name": "no" },
            "AutoRemove": false,
        },
    });
    if config.loopback_only && config.antigravity_login_egress {
        body["HostConfig"]["ExtraHosts"] =
            json!(aq_antigravity_mapper::login_egress::hosts_entries());
        // The login routes listen on loopback port 443 without capabilities; Podman,
        // unlike Docker, leaves the unprivileged port floor at 1024 in a new namespace.
        body["HostConfig"]["Sysctls"] = json!({ "net.ipv4.ip_unprivileged_port_start": "0" });
    }
    if request.postgres {
        use aq_sandbox_archive::task_postgres as postgres;
        body["HostConfig"]["Tmpfs"] = json!({ (postgres::ROOT): postgres::TMPFS });
    }
    if config.hard_disk_limit {
        body["HostConfig"]["StorageOpt"] =
            json!({ "size": disk_limit_bytes(config, request).to_string() });
    }
    if let Some(command) = &config.runner_command {
        body["Cmd"] = json!(command);
    }
    body
}

/// Maps a daemon container status to a backend state and process count.
pub fn container_state(status: &str, running: bool) -> (SandboxState, Option<u64>) {
    match (status, running) {
        ("created", false) => (SandboxState::Created, Some(0)),
        ("running", true) => (SandboxState::Running, None),
        ("exited" | "dead", false) => (SandboxState::Stopped, Some(0)),
        _ => (SandboxState::Unknown, None),
    }
}

pub use super::transport::encode;
