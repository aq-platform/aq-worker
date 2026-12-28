//! The worker as a service (spec 0007): configuration, state layout, the server
//! link, the aq-git child, the slot supervisor and the OS service layer. It
//! knows nothing about the native pipeline; `aq-worker` supplies a `SlotBackend`.

pub mod agent_checkpoint;
pub mod artifacts;
pub mod config;
pub mod disk;
pub mod enrollment_file;
pub mod git;
#[cfg(feature = "provider_records")]
pub mod harness_bundles;
pub mod layout;
pub mod lifecycle;
pub mod lifecycle_journal;
pub mod link;
pub mod ollama_inventory;
pub mod os_service;
pub mod supervisor;
pub mod suspension;
pub mod template_allowlist;

pub use config::{AqGitConfig, ManualConfig, ObservationConfig, RetryConfig, ServiceConfig};
pub use enrollment_file::{EnrollmentFile, write_private};
pub use git::AqGit;
pub use layout::{Layout, ManagedCheckout, write_machine_json};
pub use link::{KeptPushReport, LinkError, ServerLink, checked_origin, default_machine_key};
pub use os_service::{Preflight, ServiceManager, ServiceState, UnitSpec, detect, preflight};
pub use supervisor::{
    AdmissionRaceExhausted, AqGitFactory, AttemptOutcome, BACKOFF_MAX, BACKOFF_START,
    CONTROL_INTERVAL, ControlSource, FailureKind, GitChild, GitFactory, KeptPush, LaunchFailure,
    MachineLink, RECOVERY_EXHAUSTED, RECOVERY_RETRY_BOUND, RecoverOutcome, RecoveringAttempt,
    SlotBackend, SlotContext, Supervisor, mark_handoff, recorded_handoff,
};

pub mod polling;
pub mod session;

pub mod source_hash;

pub mod backoff;
pub mod native_transport;
pub mod transport_health;

pub mod owner_lock;
