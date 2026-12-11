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
    pub postgres_gate: bool,
    pub postgres: PostgresProvisioning,
}
impl Provisioning {
    pub fn from_plan(required: bool, workspace: &Path, backend: Backend) -> Result<Self> {
        let plan = aq_node_git::workspaces::load(workspace)?;
        Ok(Self::decide(
            required,
            plan,
            backend,
            cfg!(feature = "project_environments"),
        ))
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

#[cfg(test)]
mod tests {
    use super::*;
    fn plan() -> Workspaces {
        Workspaces {
            workspaces: vec![],
            services: vec![Service::Postgres],
        }
    }
    #[test]
    fn required_postgres_refuses_host_synthetic_and_featureless_docker_before_harness() {
        for (backend, environments) in [
            (Backend::NativeHost, true),
            (Backend::Synthetic, true),
            (Backend::DockerLocal, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let workspace = dir.path().join("work");
            std::fs::write(
                workspace.with_extension("workspaces.json"),
                serde_json::to_vec(&plan()).unwrap(),
            )
            .unwrap();
            let frozen = aq_node_git::workspaces::load(&workspace).unwrap();
            let decision = Provisioning::decide(true, frozen, backend, environments);
            let marker = dir.path().join("harness-ran");
            let launch = || -> Result<()> {
                decision.require_available()?;
                std::fs::write(&marker, "ran")?;
                Ok(())
            };
            let error = launch().unwrap_err();
            assert_eq!(
                error.downcast_ref::<ServiceRefusal>(),
                Some(&ServiceRefusal::RequiredServiceUnavailable {
                    service: Service::Postgres,
                    backend
                })
            );
            assert!(!marker.exists());
            assert!(!decision.postgres_gate);
            let evidence = serde_json::to_value(&decision).unwrap();
            assert_eq!(evidence["workspace_required"], true);
            assert_eq!(
                evidence["services"],
                serde_json::json!([{"service":"postgres"}])
            );
            assert_eq!(
                evidence["postgres"]["refusal"]["reason"],
                "required_service_unavailable"
            );
        }
    }
    #[test]
    fn launch_logs_structured_service_attribution() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for (required, plan, backend, expected) in [
            (
                true,
                plan(),
                Backend::NativeHost,
                vec![
                    "workspace_required=true",
                    "services=[{\"service\":\"postgres\"}]",
                    "backend=\"native_host\"",
                    "postgres_gate=false",
                    "postgres=\"refused\"",
                    "required_service_unavailable: service=postgres backend=native_host",
                ],
            ),
            (
                true,
                plan(),
                Backend::DockerLocal,
                vec![
                    "workspace_required=true",
                    "services=[{\"service\":\"postgres\"}]",
                    "backend=\"docker_local\"",
                    "postgres_gate=true",
                    "postgres=\"pending_gate\"",
                    "refusal=\"\"",
                ],
            ),
            (
                false,
                Workspaces::default(),
                Backend::DockerLocal,
                vec![
                    "workspace_required=false",
                    "services=[]",
                    "backend=\"docker_local\"",
                    "postgres_gate=false",
                    "postgres=\"not_required\"",
                    "refusal=\"\"",
                ],
            ),
        ] {
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let sink = bytes.clone();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || Capture(sink.clone()))
                .finish();
            let id = Uuid::new_v4();
            tracing::subscriber::with_default(subscriber, || {
                Provisioning::decide(required, plan, backend, true).log(id);
            });
            let log = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
            assert_eq!(log.lines().count(), 1);
            assert!(log.contains(&id.to_string()));
            assert!(log.contains("workspace service provisioning"));
            for expected in expected {
                assert!(log.contains(expected), "missing {expected} in {log}");
            }
        }
    }

    #[test]
    fn docker_postgres_gate_and_absent_service_evidence() {
        let decision = Provisioning::decide(true, plan(), Backend::DockerLocal, true);
        decision.require_available().unwrap();
        assert!(decision.postgres_gate);
        assert_eq!(decision.postgres, PostgresProvisioning::PendingGate);
        for required in [true, false] {
            let decision =
                Provisioning::decide(required, Workspaces::default(), Backend::DockerLocal, true);
            assert_eq!(decision.workspace_required, required);
            assert!(decision.services.is_empty());
            assert!(!decision.postgres_gate);
            assert_eq!(decision.postgres, PostgresProvisioning::NotRequired);
        }
    }
}
