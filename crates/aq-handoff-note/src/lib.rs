//! The handoff marker the service writes beside a driver, and the handoff note
//! the driver (or a restarted node's salvage) claims for a stopped attempt.
use serde::Deserialize;
use std::path::Path;
mod preserve;
mod secret_file;
pub use preserve::{
    CopyBackIncomplete, PRESERVED_MARKER, driver_exit_success, mark_preserved, platform_failed,
    preserved, preserved_claim, preserved_claim_bytes, preserved_conclusion, write_exit,
    write_platform_failure, write_transcript,
};
pub mod claim;
pub mod final_message;
pub mod harness;
mod stream;
mod turns;
pub use secret_file::{parse_token, read_private};
pub use stream::{conclusion, conclusion_of, final_text, proven_success, provider_limit};
pub use turns::agent_turns;

/// `println!` for a driver line on the pane, without its panic. The pane may be what
/// failed (a broken pane write ends the attempt): a line that cannot be written is
/// dropped, so the driver still reaches its exit marker and claim.
#[macro_export]
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// Review R2-M3, R3-M2: a character the result text keeps. Dropped: control
/// characters other than tab; every Unicode format (Cf) character (bidi embeddings,
/// overrides and isolates, zero-width and joiner characters, marks, the soft hyphen,
/// the BOM, interlinear annotation and prefixed-format characters); the tag block
/// U+E0000-U+E007F; variation selectors; Hangul fillers; U+2028 and U+2029.
pub fn visible(c: char) -> bool {
    (!c.is_control() || c == '\t')
        && !matches!(c,
            '\u{00AD}' | '\u{0600}'..='\u{0605}' | '\u{061C}' | '\u{06DD}' | '\u{070F}'
            | '\u{0890}'..='\u{0891}' | '\u{08E2}' | '\u{115F}' | '\u{1160}' | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}'
            | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}' | '\u{110CD}' | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E007F}' | '\u{E0100}'..='\u{E01EF}')
}

/// Unix milliseconds now (0 before the epoch).
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Folds whitespace and bounds a claim to 500 bytes.
pub fn fold_claim(text: String) -> String {
    let mut text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.len() > 500 {
        let mut cut = 497;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str("...");
    }
    text
}

/// File beside `driver.json`, written by the service, asking the driver to stop and hand off.
pub const HANDOFF_MARKER: &str = "handoff";
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffMarker {
    pub schema_version: u32,
    pub reason: aq_protocol::HandoffReason,
}
/// None when absent; None (and a println) when unreadable or invalid; never panics.
pub fn read_handoff_marker(path: &Path) -> Option<aq_protocol::HandoffReason> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            println!("aq-sandbox-harness: handoff marker unreadable: {e}");
            return None;
        }
    };
    parse_handoff_marker(&bytes)
}

fn parse_handoff_marker(bytes: &[u8]) -> Option<aq_protocol::HandoffReason> {
    match serde_json::from_slice::<HandoffMarker>(bytes) {
        Ok(m) if m.schema_version == 1 => Some(m.reason),
        _ => {
            println!("aq-sandbox-harness: handoff marker invalid; ignored");
            None
        }
    }
}

/// The text of the last stream-json `assistant` event, if it has any.
fn last_assistant_text(stream: &[u8]) -> Option<String> {
    let event = stream
        .split(|b| *b == b'\n')
        .rev()
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
        .find(|v| v["type"] == "assistant")?;
    let text: String = event["message"]["content"]
        .as_array()?
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect();
    (!text.trim().is_empty()).then_some(text)
}

/// Why the node driver stopped an unfinished attempt and saved its work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Handoff(aq_protocol::HandoffReason),
    /// The transcript mount passed the node's byte or entry limit.
    TranscriptBytes,
    TranscriptFiles,
    /// The attempt's build-cache slot passed the node's size limit (SBX20).
    BuildCacheBytes,
}
impl From<aq_protocol::HandoffReason> for Stop {
    fn from(reason: aq_protocol::HandoffReason) -> Self {
        Self::Handoff(reason)
    }
}
/// The reason a stop at a disk limit carries in its claim (SBX20).
pub const DISK_LIMIT: &str = "sandbox_disk_limit_exceeded";
/// The reason a transcript-limit stop carries in its claim.
pub const TRANSCRIPT_LIMIT: &str = "transcript_limit_exceeded";

/// The node's limits on one attempt's transcript mount. The mount is outside the
/// sandbox's disk limit, so the node driver stops an attempt that outgrows them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptBound {
    /// Disk space of all files under the mount.
    pub max_bytes: u64,
    /// Directory entries under the mount, of any kind.
    pub max_files: u64,
}
impl TranscriptBound {
    /// The limit `directory` is over, if any. The sandbox wrote the tree: a link is
    /// one entry and is never followed, and the walk ends at the first entry past
    /// `max_files`, so it reads at most `max_files + 1` entries.
    pub fn exceeded(&self, directory: &Path) -> Option<Stop> {
        let mut walk = TranscriptWalk::default();
        walk.pending.push(directory.to_owned());
        while let Some(directory) = walk.pending.pop() {
            for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
                if let Some(stop) = walk.count(entry, self) {
                    return Some(stop);
                }
            }
        }
        None
    }
}

#[derive(Default)]
struct TranscriptWalk {
    bytes: u64,
    files: u64,
    pending: Vec<std::path::PathBuf>,
}
impl TranscriptWalk {
    fn count(&mut self, entry: std::fs::DirEntry, bound: &TranscriptBound) -> Option<Stop> {
        use std::os::unix::fs::MetadataExt;
        self.files += 1;
        if self.files > bound.max_files {
            return Some(Stop::TranscriptFiles);
        }
        // DirEntry::metadata reports a link itself. Charge regular files for allocated blocks.
        let metadata = entry.metadata().ok()?;
        if metadata.is_dir() {
            self.pending.push(entry.path());
        } else if metadata.is_file() {
            self.bytes = self
                .bytes
                .saturating_add(metadata.blocks().saturating_mul(512));
            if self.bytes > bound.max_bytes {
                return Some(Stop::TranscriptBytes);
            }
        }
        None
    }
}

/// What a stop's claim says of the copied-back work. The claim is written before
/// the node retains anything: the work is saved only when the result report names a
/// confirmed source receipt or pushed commit (a push conflict or an unconfirmed
/// upload is neither).
pub const UNPROVEN_SAVE: &str = "its work so far was copied back; it is saved only if this result names a source receipt or pushed commit.";

/// The claim text for a stopped attempt whose work was copied back (at most 500
/// characters): a handoff, or a stop at the node's transcript limit.
pub fn handoff_note(
    reason: impl Into<Stop>,
    changed: &[String],
    stream: &[u8],
    token: &[u8],
) -> String {
    use aq_protocol::HandoffReason::*;
    let head = match reason.into() {
        Stop::Handoff(OwnerStop) => "Handoff (owner stop)".to_owned(),
        Stop::Handoff(ServiceStop) => "Handoff (service stop)".to_owned(),
        Stop::Handoff(Restart) => "Handoff (node restart)".to_owned(),
        Stop::TranscriptBytes => format!("Stopped ({TRANSCRIPT_LIMIT}: bytes)"),
        Stop::TranscriptFiles => format!("Stopped ({TRANSCRIPT_LIMIT}: files)"),
        Stop::BuildCacheBytes => format!("Stopped ({DISK_LIMIT}: build cache slot)"),
    };
    let paths = if changed.is_empty() {
        "none".to_string()
    } else {
        let more = changed.len().saturating_sub(20);
        let shown = changed[..changed.len() - more].join(", ");
        if more > 0 {
            format!("{shown} (+{more} more)")
        } else {
            shown
        }
    };
    // Written before the node commits, pushes or uploads anything, so it never says
    // the work is saved: only the report's source receipt or pushed commit proves that.
    let mut note = format!(
        "{head}: the agent was stopped before it finished; {UNPROVEN_SAVE} Changed: {paths}."
    );
    if let Some(text) = last_assistant_text(stream).filter(|t| !holds_secret(t.as_bytes(), token)) {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        note.push_str(&format!(
            " Last agent message: {}.",
            text.chars().take(200).collect::<String>()
        ));
    }
    fold_claim(note)
}

/// Omit agent text if any credential in this login would appear in the note.
pub fn handoff_note_for_login(
    reason: Stop,
    changed: &[String],
    stream: &[u8],
    secrets: &[zeroize::Zeroizing<Vec<u8>>],
) -> String {
    let note = handoff_note(reason, changed, stream, &secrets[0]);
    if secrets
        .iter()
        .skip(1)
        .any(|token| holds_token(note.as_bytes(), token))
    {
        handoff_note(reason, changed, &[], &[])
    } else {
        note
    }
}

/// A salvaged handoff's note, with the interrupted host's recorded stop reason, if any.
pub fn salvage_note(
    reason: aq_protocol::HandoffReason,
    changed: &[String],
    stopped: Option<&Option<String>>,
) -> String {
    let note = handoff_note(reason, changed, &[], &[]);
    match stopped.and_then(Option::as_deref) {
        Some(proof) => fold_claim(format!("{note} Host stop: {proof}.")),
        None => note,
    }
}

/// Whether `haystack` contains the token's exact bytes.
pub fn holds_token(haystack: &[u8], token: &[u8]) -> bool {
    !token.is_empty()
        && haystack.len() >= token.len()
        && haystack.windows(token.len()).any(|w| w == token)
}

/// The exact login token, or anything shaped like an AQ agent credential
/// (`aqa_…`, 0006 §8: no AQ secret exists in the sandbox, so any is a leak).
pub fn holds_secret(haystack: &[u8], token: &[u8]) -> bool {
    holds_token(haystack, token) || aq_agent_channel::holds_agent_credential(haystack)
}

/// What the driver refuses to copy back, record or print: the exact login token
/// anywhere, and any AQ agent credential shape that the base workspace did not
/// already hold. A credential-shaped string that was in the repository before the
/// agent ran (a test fixture in AQ's own source) is not a leak; the same shape with
/// any other value is, and so is the login token wherever it appears.
pub struct Secrets<'a> {
    tokens: Vec<&'a [u8]>,
    base: std::collections::BTreeSet<[u8; 32]>,
}
impl<'a> Secrets<'a> {
    /// `base`: every path, file content and link target of the workspace as it was
    /// given to the sandbox.
    pub fn new(token: &'a [u8], base: impl IntoIterator<Item = &'a [u8]>) -> Self {
        Self::of_tokens(vec![token], base)
    }
    /// `new` for a login made of several secrets (a Codex ChatGPT login: its id,
    /// access and refresh tokens). Each one is refused wherever it appears.
    pub fn of_tokens(tokens: Vec<&'a [u8]>, base: impl IntoIterator<Item = &'a [u8]>) -> Self {
        use sha2::{Digest, Sha256};
        let shapes =
            |bytes| aq_agent_channel::agent_credentials(bytes).map(|b| Sha256::digest(b).into());
        Self {
            tokens,
            base: base.into_iter().flat_map(shapes).collect(),
        }
    }
    /// Extend baseline custody from a disk-backed worker workspace without
    /// retaining file contents or credential strings in memory.
    pub fn extend_base_reader(
        &mut self,
        input: impl std::io::Read + std::io::Seek,
    ) -> std::io::Result<()> {
        credential_digests(input, |digest| {
            self.base.insert(digest);
        })
    }
    /// Exact login matches and complete credential identities, including across
    /// chunk boundaries. A long credential run uses constant working memory.
    pub fn holds_reader(
        &self,
        mut input: impl std::io::Read + std::io::Seek,
    ) -> std::io::Result<bool> {
        use std::io::SeekFrom;
        let overlap = self.window_overlap();
        let mut bytes = vec![0; 64 * 1024 + overlap];
        let mut held = 0;
        loop {
            let n = input.read(&mut bytes[held..])?;
            if n == 0 {
                break;
            }
            let end = held + n;
            if self
                .tokens
                .iter()
                .any(|token| holds_token(&bytes[..end], token))
            {
                return Ok(true);
            }
            held = end.min(overlap);
            bytes.copy_within(end - held..end, 0);
        }
        input.seek(SeekFrom::Start(0))?;
        let mut leaked = false;
        credential_digests(input, |digest| leaked |= !self.base.contains(&digest))?;
        Ok(leaked)
    }
    /// Overlap required by a bounded workspace scan for exact login tokens.
    pub fn window_overlap(&self) -> usize {
        self.tokens
            .iter()
            .map(|t| t.len())
            .max()
            .unwrap_or(0)
            .max(256)
    }
    pub fn holds(&self, haystack: &[u8]) -> bool {
        self.tokens.iter().any(|token| holds_token(haystack, token))
            || aq_agent_channel::agent_credentials(haystack).any(|c| {
                use sha2::{Digest, Sha256};
                !self.base.contains(&<[u8; 32]>::from(Sha256::digest(c)))
            })
    }
}

/// Hash the full run at every credential prefix. Seek back after each candidate
/// so nested prefixes retain the byte scanner's existing semantics.
fn credential_digests(
    input: impl std::io::Read + std::io::Seek,
    mut visit: impl FnMut([u8; 32]),
) -> std::io::Result<()> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom};
    let mut input = std::io::BufReader::new(input);
    let prefix = aq_agent_channel::CREDENTIAL_PREFIX.as_bytes();
    let mut window = [0; 4];
    let mut byte = [0];
    while input.read(&mut byte)? != 0 {
        window.rotate_left(1);
        window[3] = byte[0];
        if window != prefix {
            continue;
        }
        let resume = input.stream_position()?;
        let mut hash = Sha256::new_with_prefix(prefix);
        let mut len = 0;
        while input.read(&mut byte)? != 0
            && (byte[0].is_ascii_alphanumeric() || matches!(byte[0], b'-' | b'_'))
        {
            hash.update(byte);
            len += 1;
        }
        if len >= aq_agent_channel::MIN_CREDENTIAL_TAIL {
            visit(hash.finalize().into());
        }
        input.seek(SeekFrom::Start(resume))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_protocol::HandoffReason::*;
    fn assistant(text: &str) -> Vec<u8> {
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":text}]}})
            .to_string()
            .into_bytes()
    }
    #[test]
    fn handoff_marker_parses_and_ignores_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HANDOFF_MARKER);
        assert_eq!(read_handoff_marker(&path), None);
        std::fs::write(&path, br#"{"schema_version":1,"reason":"owner_stop"}"#).unwrap();
        assert_eq!(read_handoff_marker(&path), Some(OwnerStop));
        std::fs::write(&path, br#"{"schema_version":2,"reason":"owner_stop"}"#).unwrap();
        assert_eq!(read_handoff_marker(&path), None);
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(read_handoff_marker(&path), None);
    }
    #[test]
    fn handoff_note_lists_changes_and_last_message() {
        let changed: Vec<String> = (0..25).map(|i| format!("src/f{i}.rs")).collect();
        let note = handoff_note(
            ServiceStop,
            &changed,
            &assistant("Working on the parser"),
            b"tok",
        );
        assert!(note.starts_with(&format!(
            "Handoff (service stop): the agent was stopped before it finished; {UNPROVEN_SAVE} Changed: src/f0.rs"
        )));
        assert!(!note.contains("is saved."), "never claims an unproven save");
        assert!(note.contains("src/f19.rs") && !note.contains("src/f20.rs"));
        assert!(note.contains("(+5 more)"));
        assert!(note.contains("Last agent message: Working on the parser."));
        assert!(note.len() <= 500);
    }
    /// A directory past the byte limit, and one past the entry limit, each name
    /// their own stop; a link out of the directory is one entry and is not followed.
    #[test]
    fn transcript_bound_names_the_limit_passed_and_follows_no_link() {
        let (inside, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let bound = TranscriptBound {
            max_bytes: 64 * 1024,
            max_files: 4,
        };
        std::fs::write(outside.path().join("big"), vec![1u8; 1 << 20]).unwrap();
        for n in 0..8 {
            std::fs::write(outside.path().join(format!("f{n}")), b"x").unwrap();
        }
        let nested = inside.path().join("2026/11");
        std::fs::create_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(outside.path(), nested.join("out")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("big"), nested.join("big")).unwrap();
        assert_eq!(
            bound.exceeded(inside.path()),
            None,
            "four entries, no bytes"
        );
        assert_eq!(bound.exceeded(&inside.path().join("absent")), None);
        std::fs::remove_file(nested.join("out")).unwrap();
        let transcript = nested.join("session.jsonl");
        std::fs::write(&transcript, vec![1u8; 32 * 1024]).unwrap();
        assert_eq!(bound.exceeded(inside.path()), None);
        std::fs::write(&transcript, vec![1u8; 256 * 1024]).unwrap();
        assert_eq!(bound.exceeded(inside.path()), Some(Stop::TranscriptBytes));
        std::fs::write(&transcript, b"x").unwrap();
        std::fs::write(nested.join("another"), b"x").unwrap();
        assert_eq!(bound.exceeded(inside.path()), Some(Stop::TranscriptFiles));
        let note = handoff_note(Stop::TranscriptFiles, &["a.rs".to_owned()], &[], &[]);
        assert!(note.starts_with("Stopped (transcript_limit_exceeded: files): the agent"));
        assert!(note.contains(&format!("{UNPROVEN_SAVE} Changed: a.rs.")));
    }
    #[test]
    fn handoff_note_never_carries_a_secret() {
        let note = handoff_note(
            Restart,
            &[],
            &assistant("my token is sekrit-token-1"),
            b"sekrit-token-1",
        );
        assert!(!note.contains("Last agent message") && !note.contains("sekrit"));
        assert!(note.contains("node restart"));
    }
    /// Normal handoff can recognize a fixture from the base tree. Stopped
    /// sandbox salvage cannot, so keep the complete value out of source.
    #[test]
    fn a_credential_shape_already_in_the_base_is_not_a_leak_and_a_new_one_is() {
        let token = b"fixture-login-0123456789abcdef";
        let tail = "abcdefghijklmnopqrstuvwxyz0123456789";
        let example = format!("aqa_{tail}");
        let fixture = format!("let sample = b\"x {example}.\";");
        let other = format!("aqa_{}", "Q".repeat(43));
        let base: [&[u8]; 2] = [b"src/redact.rs", fixture.as_bytes()];
        let secrets = Secrets::new(token, base);
        // Unchanged, moved into another file, or read into the transcript.
        assert!(!secrets.holds(fixture.as_bytes()));
        assert!(!secrets.holds(format!("notes: {example} again").as_bytes()));
        // Any other value of the shape, also a longer or shorter one.
        assert!(secrets.holds(other.as_bytes()));
        assert!(secrets.holds(format!("{example}A").as_bytes()));
        assert!(secrets.holds(&example.as_bytes()[..example.len() - 1]));
        // The login token is refused wherever it is, base or not.
        assert!(secrets.holds(b"export T=fixture-login-0123456789abcdef"));
        let with_token: [&[u8]; 1] = [b"T=fixture-login-0123456789abcdef"];
        assert!(Secrets::new(token, with_token).holds(with_token[0]));
        // Without a base, the same fixture is refused (it was newly written).
        assert!(Secrets::new(token, None).holds(fixture.as_bytes()));
        assert!(!Secrets::new(token, None).holds(b"if t.starts_with(\"aqa_\") {}"));
    }
    /// A Codex login is several secrets; each one is refused on its own.
    #[test]
    fn every_token_of_a_multi_token_login_is_refused() {
        let (id, access, refresh) = (
            b"fixture-id-0123456789".as_slice(),
            b"fixture-access-0123456789".as_slice(),
            b"fixture-refresh-0123456789".as_slice(),
        );
        let secrets = Secrets::of_tokens(vec![id, access, refresh], None);
        for token in [id, access, refresh] {
            assert!(secrets.holds(&[b"x=", token].concat()));
        }
        assert!(!secrets.holds(b"fixture-refresh-012345678"));
        assert!(!secrets.holds(b"nothing secret here"));
    }
    #[test]
    fn handoff_note_without_changes_says_none() {
        let note = handoff_note(OwnerStop, &[], b"", b"tok");
        assert!(note.contains("Changed: none."));
        assert!(!note.contains("Last agent message"));
    }
}
