//! Bounded volatile tail only. It cannot mint snapshots or clear unknown input.
use anyhow::{Result, ensure};
use aq_session_host::terminal_output::ControlEvent;
use aq_session_protocol::{
    Digest, OutputFrame, OutputGap, TerminalIdentity, TerminalPolicy, Validate,
};
use std::collections::{BTreeMap, VecDeque};
use uuid::Uuid;
pub const MAX_TAIL_FRAMES: usize = 1024;
pub const MAX_TAIL_GAPS: usize = 64;
pub const MAX_NODE_TAILS: usize = 32;
pub const MAX_NODE_TAIL_BYTES: usize = 16 * 1024 * 1024;
/// Volatile node owner: reserves full per-tail byte capacity before attachment,
/// so empty buffers cannot overcommit aggregate policy. Runtime adoption remains
/// separate; standalone OutputTail is a reusable local primitive.
#[derive(Default)]
pub struct OutputTails {
    tails: BTreeMap<Uuid, OutputTail>,
    reserved: usize,
}
impl OutputTails {
    pub fn attach(&mut self, terminal: TerminalIdentity, policy: &TerminalPolicy) -> Result<()> {
        ensure!(
            !self.tails.contains_key(&terminal.terminal_id),
            "output tail already installed; no reset"
        );
        let tail = OutputTail::new(terminal.clone(), policy)?;
        ensure!(
            self.tails.len() < MAX_NODE_TAILS
                && self.reserved + tail.maximum_bytes <= MAX_NODE_TAIL_BYTES,
            "node output reserve exhausted"
        );
        self.reserved += tail.maximum_bytes;
        self.tails.insert(terminal.terminal_id, tail);
        Ok(())
    }
    pub fn tail_mut(&mut self, terminal: &TerminalIdentity) -> Result<&mut OutputTail> {
        let tail = self
            .tails
            .get_mut(&terminal.terminal_id)
            .ok_or_else(|| anyhow::anyhow!("output tail absent"))?;
        ensure!(
            tail.terminal == *terminal,
            "output tail incarnation mismatch"
        );
        Ok(tail)
    }
    pub fn reserved_bytes(&self) -> usize {
        self.reserved
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TailState {
    InitialIncomplete,
    Discontinuous,
}
pub struct OutputTail {
    terminal: TerminalIdentity,
    maximum_frame: usize,
    maximum_bytes: usize,
    bytes: usize,
    next: u64,
    frames: VecDeque<OutputFrame>,
    gaps: VecDeque<OutputGap>,
    state: TailState,
}
impl OutputTail {
    pub fn new(terminal: TerminalIdentity, policy: &TerminalPolicy) -> Result<Self> {
        terminal.validate()?;
        ensure!(
            policy.max_frame_bytes > 0
                && policy.max_frame_bytes as usize <= aq_session_protocol::MAX_FRAME_BYTES
                && policy.replay_bytes >= policy.max_frame_bytes
                && policy.replay_bytes as usize <= aq_session_protocol::MAX_REPLAY_BYTES,
            "output tail sealed policy bounds"
        );
        Ok(Self {
            terminal,
            maximum_frame: policy.max_frame_bytes as usize,
            maximum_bytes: policy.replay_bytes as usize,
            bytes: 0,
            next: 1,
            frames: VecDeque::new(),
            gaps: VecDeque::new(),
            state: TailState::InitialIncomplete,
        })
    }
    /// A tail that continues an earlier producer's sequence after `through`, the highest
    /// sequence the server holds. It waits for its read client's `Attached`, which records
    /// the bytes lost meanwhile as one missing sequence.
    pub fn resume_after(
        terminal: TerminalIdentity,
        policy: &TerminalPolicy,
        through: u64,
    ) -> Result<Self> {
        let mut tail = Self::new(terminal, policy)?;
        tail.next = through
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("output sequence exhausted"))?;
        tail.state = TailState::Discontinuous;
        Ok(tail)
    }
    pub fn state(&self) -> TailState {
        self.state
    }
    pub fn retained_bytes(&self) -> usize {
        self.bytes
    }
    pub fn next_sequence(&self) -> u64 {
        self.next
    }
    pub fn frames(&self) -> impl Iterator<Item = &OutputFrame> {
        self.frames.iter()
    }
    pub fn gaps(&self) -> impl Iterator<Item = &OutputGap> {
        self.gaps.iter()
    }
    pub fn accept(&mut self, event: &ControlEvent) -> Result<()> {
        if self.state == TailState::Discontinuous {
            ensure!(
                matches!(event, ControlEvent::Attached),
                "tail producer discontinuous until a new read client attaches"
            );
            // The bytes lost between the two clients get one missing sequence.
            let sequence = self.next;
            self.next = self
                .next
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("output sequence exhausted"))?;
            self.add_gap(sequence)?;
            self.state = TailState::InitialIncomplete;
            return Ok(());
        }
        match event {
            ControlEvent::Bytes(bytes) => {
                ensure!(
                    bytes.len() <= aq_session_host::terminal_output::MAX_CONTROL_READ,
                    "output tail input byte bound"
                );
                for chunk in bytes.chunks(self.maximum_frame) {
                    if chunk.is_empty() {
                        continue;
                    }
                    let sequence = self.next;
                    self.next = self
                        .next
                        .checked_add(1)
                        .ok_or_else(|| anyhow::anyhow!("output sequence exhausted"))?;
                    let frame = OutputFrame {
                        terminal: self.terminal.clone(),
                        sequence,
                        bytes: chunk.to_vec(),
                        byte_length: chunk.len() as u32,
                        digest: Digest::of(chunk),
                    };
                    frame.validate()?;
                    self.bytes += frame.bytes.len();
                    self.frames.push_back(frame);
                    while self.bytes > self.maximum_bytes || self.frames.len() > MAX_TAIL_FRAMES {
                        let old = self.frames.pop_front().unwrap();
                        self.bytes -= old.bytes.len();
                        self.add_gap(old.sequence)?;
                    }
                }
            }
            ControlEvent::Paused
            | ControlEvent::Continued
            | ControlEvent::Exited
            | ControlEvent::CommandError => {
                // Unknown missing bytes have no invented exact sequence range.
                self.state = TailState::Discontinuous;
            }
            ControlEvent::LayoutChanged | ControlEvent::Attached => {} // no renderer/dimension-state claim
        }
        Ok(())
    }
    /// Gaps stay ordered and merged, so eviction reaching a re-attach gap joins it.
    fn add_gap(&mut self, sequence: u64) -> Result<()> {
        let at = self.gaps.partition_point(|g| g.last_missing < sequence);
        let before = at
            .checked_sub(1)
            .filter(|&i| self.gaps[i].last_missing.checked_add(1) == Some(sequence));
        let after = self
            .gaps
            .get(at)
            .is_some_and(|g| Some(g.first_missing) == sequence.checked_add(1))
            .then_some(at);
        match (before, after) {
            (Some(before), Some(after)) => {
                self.gaps[before].last_missing = self.gaps[after].last_missing;
                self.gaps.remove(after);
            }
            (Some(before), None) => self.gaps[before].last_missing = sequence,
            (None, Some(after)) => self.gaps[after].first_missing = sequence,
            (None, None) => {
                ensure!(
                    self.gaps.len() < MAX_TAIL_GAPS,
                    "output gap metadata capacity"
                );
                self.gaps.insert(
                    at,
                    OutputGap {
                        terminal: self.terminal.clone(),
                        first_missing: sequence,
                        last_missing: sequence,
                    },
                );
            }
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use aq_session_protocol::SessionIdentity;
    use uuid::Uuid;
    fn tail() -> OutputTail {
        let terminal = TerminalIdentity {
            session: SessionIdentity::Central {
                authority_id: Uuid::from_u128(1),
                session_id: Uuid::from_u128(2),
                generation: 1,
            },
            terminal_id: Uuid::from_u128(3),
            epoch: 1,
        };
        OutputTail::new(
            terminal,
            &TerminalPolicy {
                host: aq_session_protocol::TerminalHost::Tmux,
                input_enabled: false,
                max_input_bytes: 1,
                max_pending_input_bytes: 1,
                max_frame_bytes: 4,
                replay_bytes: 8,
            },
        )
        .unwrap()
    }
    /// P18: a re-adopted terminal continues above the server's sequence, after one missing
    /// sequence for the bytes written while no client read them.
    #[test]
    fn a_resumed_tail_continues_above_the_server_sequence_after_one_gap() {
        let t = tail();
        let policy = TerminalPolicy {
            host: aq_session_protocol::TerminalHost::Tmux,
            input_enabled: false,
            max_input_bytes: 1,
            max_pending_input_bytes: 1,
            max_frame_bytes: 4,
            replay_bytes: 8,
        };
        let mut tail = OutputTail::resume_after(t.terminal.clone(), &policy, 41).unwrap();
        assert!(tail.accept(&ControlEvent::Bytes(b"lost".to_vec())).is_err());
        tail.accept(&ControlEvent::Attached).unwrap();
        tail.accept(&ControlEvent::Bytes(b"abc".to_vec())).unwrap();
        let gap = tail.gaps().next().unwrap();
        assert_eq!((gap.first_missing, gap.last_missing), (42, 42));
        assert_eq!(tail.frames().next().unwrap().sequence, 43);
    }
    #[test]
    fn exact_eviction_ranges_keep_physical_epoch_and_monotonic_sequence() {
        let mut tail = tail();
        tail.accept(&ControlEvent::Bytes(b"abcdefghijkl".to_vec()))
            .unwrap();
        assert_eq!(tail.retained_bytes(), 8);
        assert_eq!(tail.next_sequence(), 4);
        let frames: Vec<_> = tail.frames().collect();
        assert_eq!(frames[0].sequence, 2);
        assert_eq!(frames[1].sequence, 3);
        assert!(frames.iter().all(|f| f.terminal.epoch == 1));
        assert_eq!(tail.gaps().next().unwrap().first_missing, 1);
        tail.accept(&ControlEvent::Bytes(b"mnop".to_vec())).unwrap();
        assert_eq!(tail.gaps().next().unwrap().last_missing, 2);
        assert_eq!(tail.state(), TailState::InitialIncomplete);
    }
    #[test]
    fn pause_refuses_bytes_until_a_new_client_attaches_then_one_sequence_marks_the_loss() {
        let mut tail = tail();
        tail.accept(&ControlEvent::Bytes(vec![0xe9, 0x9b])).unwrap();
        tail.accept(&ControlEvent::Paused).unwrap();
        assert_eq!(tail.state(), TailState::Discontinuous);
        assert_eq!(tail.gaps().count(), 0);
        assert_eq!(tail.next_sequence(), 2);
        assert!(tail.accept(&ControlEvent::Bytes(vec![0xaa])).is_err());
        tail.accept(&ControlEvent::Attached).unwrap();
        tail.accept(&ControlEvent::Bytes(vec![0xbb])).unwrap();
        assert_eq!(tail.state(), TailState::InitialIncomplete);
        let gaps: Vec<_> = tail
            .gaps()
            .map(|g| (g.first_missing, g.last_missing))
            .collect();
        assert_eq!(gaps, [(2, 2)]);
        let frames: Vec<_> = tail
            .frames()
            .map(|f| (f.sequence, f.bytes.clone()))
            .collect();
        assert_eq!(frames, [(1, vec![0xe9, 0x9b]), (3, vec![0xbb])]);
    }
    #[test]
    fn eviction_joins_re_attach_gaps_so_gap_metadata_stays_bounded() {
        let mut tail = tail();
        for _ in 0..2 * MAX_TAIL_GAPS {
            tail.accept(&ControlEvent::Bytes(b"abcd".to_vec())).unwrap();
            tail.accept(&ControlEvent::Exited).unwrap();
            tail.accept(&ControlEvent::Attached).unwrap();
        }
        tail.accept(&ControlEvent::Bytes(b"abcdefgh".to_vec()))
            .unwrap();
        let gaps: Vec<_> = tail
            .gaps()
            .map(|g| (g.first_missing, g.last_missing))
            .collect();
        assert_eq!(gaps, [(1, tail.next_sequence() - 3)]);
    }
    #[test]
    fn node_reserves_policy_capacity_and_never_rebinds_a_terminal_id() {
        let mut owner = OutputTails::default();
        let template = tail();
        let policy = TerminalPolicy {
            host: aq_session_protocol::TerminalHost::Tmux,
            input_enabled: false,
            max_input_bytes: 1,
            max_pending_input_bytes: 1,
            max_frame_bytes: 4096,
            replay_bytes: 1048576,
        };
        for n in 1..=16 {
            let mut terminal = template.terminal.clone();
            terminal.terminal_id = Uuid::from_u128(n);
            owner.attach(terminal, &policy).unwrap();
        }
        assert_eq!(owner.reserved_bytes(), MAX_NODE_TAIL_BYTES);
        let mut terminal = template.terminal.clone();
        terminal.terminal_id = Uuid::from_u128(17);
        assert!(owner.attach(terminal, &policy).is_err());
        let mut old = template.terminal.clone();
        old.terminal_id = Uuid::from_u128(1);
        old.epoch += 1;
        assert!(owner.tail_mut(&old).is_err());
        assert!(owner.attach(old, &policy).is_err());
    }
}
