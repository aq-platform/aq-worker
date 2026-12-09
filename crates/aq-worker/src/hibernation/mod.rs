//! H5 physical suspension (worker spec 0004 §3) and continuation bootstrap (§4).
//!
//! The state machines here are durable and port-driven: every external effect
//! (AQ lifecycle API, guardian stop, central retention, compute/disk release,
//! session launch) goes through a trait so the H4 route adapter, the aq-git
//! snapshot owner and the common tmux host can plug in without changing the
//! journal, credential and ordering rules enforced here.
pub mod continuation;
pub mod http;
pub mod journal;
pub mod launcher;
pub mod ports;

<<<<<<< HEAD
pub use aq_node_service::agent_checkpoint::{HarnessCheckpoint, HarnessLifecycle};
=======
pub use aq_node_service::agent_checkpoint::HarnessCheckpoint;
>>>>>>> refs/remotes/central/main
pub use continuation::{ContinuationBootstrap, OperationsGate, SessionLauncher, Woken};
pub use credentials::{CredentialLayout, ScrubbedSecrets};
pub use http::{Directives, HttpLifecycleApi, LifecycleStatus};
pub use launcher::{
    FreshSessionLauncher, IssuedCredentials, SessionHostStart, SuccessorCredentials,
};
pub use ports::{AgentLifecycle, LocalGuardian, NodePorts, WriterGuardian};
pub type HarnessLifecycle =
    aq_node_service::agent_checkpoint::HarnessLifecycle<crate::artifact_client::ArtifactClient>;
pub use suspend::{
    CheckpointRequest, InputFence, InputGate, Suspended, Suspender, SuspensionPorts, WriterStop,
    agent_checkpoint_claim,
};

pub use aq_node_service::suspension::{
    Boundaries, CentralRetention, Crashed, LifecycleApi, archive, credentials, suspend,
};
use aq_node_service::suspension::{require, send_exact};
