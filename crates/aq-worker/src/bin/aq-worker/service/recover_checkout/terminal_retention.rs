//! The v1 custody operation and its outbox, under the slot's recovery lock.
//! Core protocol types and journaled outbox live in `aq_worker::native::result::terminal_retention`.
#[cfg(test)]
use anyhow::{Context, Result};
#[cfg(test)]
use aq_admission::{Digest, LaunchBinding, SessionIdentity};
#[cfg(test)]
use aq_node_service::{ServerLink, write_private};
pub(crate) use aq_worker::native::result::terminal_retention::{
    Identity, Operation, journaled_attempt, read, started, stopped_receipt, valid_checkpoint,
};
#[cfg(test)]
use aq_worker::native::result::terminal_retention::{
    MAX_BYTES, Receipt, Request, Retention, encode, path,
};
#[cfg(test)]
use std::{
    fs::File,
    path::{Path, PathBuf},
};
#[cfg(test)]
use uuid::Uuid;

#[cfg(test)]
mod tests;
