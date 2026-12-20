//! P18: the output relay of a re-adopted terminal. It resumes the saved output claim, and
//! continues above the highest sequence the server holds. Terminal and peer keep the launch
//! boot; the server accepts that for an attempt the current boot re-adopted.
use super::*;
use crate::native::terminal_output::{OutputBatch, OutputRate, TerminalOutput};
use aq_session_host::{
    SessionHandle,
    terminal_io::TerminalHandle,
    terminal_output::{ControlEvent, OutputObserver},
};
use aq_session_protocol::TerminalPolicy;
use aq_terminal_bridge::http::RelayHttp;
use aq_terminal_relay_protocol::{Peer, Register};

/// What `launch::adopted_registration` gives: the registration, the sealed policy it
/// expects and the tail's local framing.
pub(super) type Registration = (Register, TerminalPolicy, TerminalPolicy);

pub(super) struct AdoptedRelay {
    observer: OutputObserver,
    tail: TerminalOutput,
    http: RelayHttp,
    registration: Register,
    policy: TerminalPolicy,
    peer: Peer,
    registered: bool,
    through: u64,
    pending: Option<OutputBatch>,
    rate: OutputRate,
    failing: bool,
}
impl AdoptedRelay {
    pub(super) fn open(
        host: &SessionHandle,
        http: RelayHttp,
        (registration, policy, framing): Registration,
        through: u64,
    ) -> Result<Self> {
        let terminal = TerminalHandle::recover(host, &registration.terminal)?;
        let observer = OutputObserver::resume(&terminal)?;
        let tail = TerminalOutput::resumed(registration.terminal.clone(), &framing, through)?;
        Ok(Self {
            observer,
            tail,
            http,
            peer: registration.peer.clone(),
            registration,
            policy,
            registered: false,
            through,
            pending: None,
            rate: OutputRate::default(),
            failing: false,
        })
    }
    /// Drains the terminal and uploads its output until dropped.
    pub(super) async fn run(mut self) {
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let step = self.step().await;
            // One line per change, not one per tick.
            match (&step, self.failing) {
                (Err(error), false) => {
                    tracing::warn!("re-adopted terminal output not uploaded: {error:#}")
                }
                (Ok(()), true) => tracing::info!("re-adopted terminal output uploads again"),
                _ => {}
            }
            self.failing = step.is_err();
        }
    }
    async fn step(&mut self) -> Result<()> {
        match self.observer.poll() {
            // A refused event leaves the tail discontinuous until the next `Attached`.
            Ok(events) => events.iter().for_each(|e| drop(self.tail.accept(e))),
            Err(_) => drop(self.tail.accept(&ControlEvent::CommandError)),
        }
        if !self.registered {
            // The same operation is resent until the server answers it.
            self.http.register(&self.registration, &self.policy).await?;
            self.registered = true;
        }
        if self.pending.is_none() {
            self.pending = self.tail.prepare(&self.peer, self.through, false)?;
        }
        let Some(pending) = &self.pending else {
            return Ok(());
        };
        if !self.rate.admit(pending.payload_bytes)? {
            return Ok(());
        }
        self.http.output_upload(&pending.request).await?;
        self.through = pending.through;
        self.pending = None;
        Ok(())
    }
}
