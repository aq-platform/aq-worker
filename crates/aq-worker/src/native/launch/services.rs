//! One frozen-plan decision shared by every host launcher.
use anyhow::Result;
use aq_node_git::workspaces::{Service, Workspaces};
use serde::{Deserialize, Serialize};
use std::{fmt, path::Path};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    NativeHost,
    Synthetic,
    DockerLocal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ServiceRefusal {
    RequiredServiceUnavailable { service: Service, backend: Backend },
}
impl fmt::Display for ServiceRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequiredServiceUnavailable {
                service: Service::Postgres,
                backend,
            } => write!(
                f,
                "required_service_unavailable: service=postgres backend={}",
                backend.as_str()
            ),
        }
    }
}
impl std::error::Error for ServiceRefusal {}
impl Backend {
    fn as_str(self) -> &'static str {
        match self {
            Self::NativeHost => "native_host",
            Self::Synthetic => "synthetic",
            Self::DockerLocal => "docker_local",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PostgresProvisioning {
    NotRequired,
    /// The runner must prove readiness before it can exec the harness. Host
    /// Running alone does not establish database readiness.
    PendingGate,
    Refused {
        refusal: ServiceRefusal,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provisioning {
    pub workspace_required: bool,
    pub services: Vec<Service>,
    pub backend: Backend,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only_git: bool,
    pub postgres_gate: bool,
    pub postgres: PostgresProvisioning,
}
impl Provisioning {
    pub fn from_plan(required: bool, workspace: &Path, backend: Backend) -> Result<Self> {
        let plan = aq_node_git::workspaces::load(workspace)?;
        let environments = cfg!(feature = "project_environments");
        Ok(Self::decide(required, plan, backend, environments))
    }
    fn decide(required: bool, plan: Workspaces, backend: Backend, environments: bool) -> Self {
        let requested = plan.services.contains(&Service::Postgres);
        let postgres_gate = requested && backend == Backend::DockerLocal && environments;
        let postgres = if !requested {
            PostgresProvisioning::NotRequired
        } else if postgres_gate {
            PostgresProvisioning::PendingGate
        } else {
            PostgresProvisioning::Refused {
                refusal: ServiceRefusal::RequiredServiceUnavailable {
                    service: Service::Postgres,
                    backend,
                },
            }
        };
        Self {
            workspace_required: required,
            services: plan.services,
            read_only_git: plan.read_only_git,
            backend,
            postgres_gate,
            postgres,
        }
    }
    pub(super) fn require_available(&self) -> Result<()> {
        if let PostgresProvisioning::Refused { refusal } = &self.postgres {
            return Err(refusal.clone().into());
        }
        Ok(())
    }
    pub(super) fn log(&self, attempt_id: Uuid) {
        let (postgres, refusal) = match &self.postgres {
            PostgresProvisioning::NotRequired => ("not_required", None),
            PostgresProvisioning::PendingGate => ("pending_gate", None),
            PostgresProvisioning::Refused { refusal } => ("refused", Some(refusal.to_string())),
        };
        // JSON preserves the plan's tagged service names in journal readers.
        let services = serde_json::to_string(&self.services).expect("service names serialize");
        tracing::info!(%attempt_id, workspace_required = self.workspace_required,
            %services, backend = self.backend.as_str(), postgres_gate = self.postgres_gate,
            postgres, refusal = refusal.as_deref().unwrap_or(""),
            "workspace service provisioning");
    }
}

#[cfg(feature = "test-support")]
impl Provisioning {
    pub fn decide_for_test(
        required: bool,
        plan: Workspaces,
        backend: Backend,
        environments: bool,
    ) -> Self {
        Self::decide(required, plan, backend, environments)
    }
    pub fn require_available_for_test(&self) -> Result<()> {
        self.require_available()
    }
    pub fn log_for_test(&self, attempt_id: Uuid) {
        self.log(attempt_id)
    }
}

/// Additive bd9a1c5e evidence, deliberately outside the frozen protocol DTOs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceProvisioning {
    pub workspace_required: bool,
    pub backend: String,
    pub services: Vec<ServiceOutcome>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceOutcome {
    pub service: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}
impl Provisioning {
    /// Only an observed successful gate may turn PendingGate into provided.
    pub fn evidence(
        &self,
        gate: Option<&aq_sandbox_archive::task_postgres::GateOutcome>,
    ) -> Option<ServiceProvisioning> {
        if self.services.is_empty() && !self.workspace_required {
            return None;
        }
        let provided = self.postgres_gate && gate.is_some_and(|g| g.provided);
        Some(ServiceProvisioning {
            workspace_required: self.workspace_required,
            backend: match self.backend {
                Backend::NativeHost => "native",
                Backend::Synthetic => "synthetic",
                Backend::DockerLocal => "docker_local",
            }
            .into(),
            services: self
                .services
                .iter()
                .map(|service| match service {
                    Service::Postgres => ServiceOutcome {
                        service: "postgres".into(),
                        status: if provided { "provided" } else { "unavailable" }.into(),
                        reason: (!provided).then(|| "required_service_unavailable".into()),
                        detail: (!provided)
                            .then(|| "required PostgreSQL service was unavailable".into()),
                        version: gate.filter(|_| provided).and_then(|g| g.version.clone()),
                    },
                })
                .collect(),
        })
    }
}

/// Read the driver's retained final gate observation, including on recovery.
/// Host Running by itself only proves that the Docker driver started.
pub(crate) async fn evidence(
    history: &crate::native::journal::launch::NativeHostHistory,
    wait: bool,
) -> Result<Option<ServiceProvisioning>> {
    let Some(plan) = &history.intent.provisioning else {
        return Ok(None);
    };
    let dir = super::claude_driver_dir(&history.intent.host_root, history.intent.launch_id);
    let path = dir.join("postgres-gate.json");
    loop {
        match std::fs::read(&path) {
            Ok(bytes) => return Ok(plan.evidence(Some(&serde_json::from_slice(&bytes)?))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if !wait
            || !plan.postgres_gate
            || history.stopped.is_some()
            || dir.join("exit.json").exists()
            || super::boot_ns()?
                >= history
                    .intent
                    .deadline_ns
                    .min(history.intent.hard_deadline_ns)
        {
            return Ok(plan.evidence(None));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}
