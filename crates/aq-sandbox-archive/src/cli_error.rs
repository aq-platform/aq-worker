//! CLI failure diagnostics. Keep a 16 KiB stderr tail and redact diagnostics
//! before clipping to 256 UTF-8 bytes. Conclusions retain their 500-byte cap.
use crate::{pane::ExactRedactor, redact::Redactor};
use aq_handoff_note::harness::DriverHarness;
use zeroize::Zeroizing;

pub const STDERR_FILE: &str = "/aq/out/cli-stderr";
pub const ERROR_BYTES: usize = 256;

// The catalog pins OpenCode's runner, which only publishes a marker on exit 0.
// Recover the last structured error from its transcript when no marker exists.
const OPENCODE_ERROR_MARKER: &str = r#"
events=/aq/home/opencode/events/run.jsonl
out=/aq/out
if [ ! -s "$out/stop.json" ] && [ -r "$events" ]; then
    perl -MJSON::PP -e '
        my $last = "";
        while (<>) {
            my $event = eval { decode_json($_) };
            $last = $_ if ref($event) eq "HASH" && ($event->{type} // "") eq "error";
        }
        print $last;
    ' "$events" > "$out/stop.tmp"
    [ -s "$out/stop.tmp" ] && mv "$out/stop.tmp" "$out/stop.json"
fi
"#;

/// Keep stdout attached to the terminal and wait for the stderr tail before
/// returning the exit status. Antigravity keeps its CLI stderr private because
/// it may contain login tokens refreshed during the turn.
pub fn capture(runner: &str, harness: DriverHarness) -> String {
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\"'\"'"));
    // Publish a live tail too: interactive StopFailure hooks can end the turn
    // before the CLI exits. Atomic replacement keeps readers off partial writes.
    // Perl is installed by the sandbox OS, including on minimal templates.
    let drain = r#"
use strict;
use warnings;
my ($path, $forward) = @ARGV;
my $tail = "";
$SIG{PIPE} = "IGNORE";
while (sysread(STDIN, my $chunk, 8192)) {
    $tail .= $chunk;
    substr($tail, 0, length($tail) - 16384, "") if length($tail) > 16384;
    if (open my $out, ">", "$path.tmp") {
        print {$out} $tail;
        rename "$path.tmp", $path if close $out;
    }
    print STDERR $chunk if $forward;
}
"#;
    let after_runner = if harness == DriverHarness::OpenCode {
        OPENCODE_ERROR_MARKER
    } else {
        ""
    };
    format!(
        "umask 077\nmkdir -p /aq/out\nexec 3> >(perl -e {} -- {STDERR_FILE} {})\naq_stderr_pid=$!\nbash -c {} 2>&3 3>&-\naq_cli_rc=$?\nexec 3>&-\nwait \"$aq_stderr_pid\"\n{after_runner}\nexit \"$aq_cli_rc\"",
        quote(drain),
        u8::from(harness != DriverHarness::Antigravity),
        quote(runner)
    )
}

/// Only missing final messages or explicit error results need a diagnostic.
/// Structured messages win over stderr, including errors with a zero exit code.
pub fn failure_stream(
    stream: &[u8],
    stderr: &[u8],
    rc: Option<i32>,
    secrets: &[Zeroizing<Vec<u8>>],
) -> Option<Vec<u8>> {
    let result = stream
        .split(|b| *b == b'\n')
        .rev()
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
        .find(|v| v["type"] == "result");
    let failed = result.as_ref().is_some_and(|r| {
        r["is_error"] == true
            || r["error"].is_string()
            || r["error"].is_object()
            || r["error_message"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
            || r["errors"]
                .as_array()
                .is_some_and(|errors| !errors.is_empty())
            || r["subtype"]
                .as_str()
                .is_some_and(|s| s.starts_with("error"))
    });
    let normal_final = result
        .as_ref()
        .and_then(|r| r["result"].as_str())
        .is_some_and(|s| !s.trim().is_empty());
    if !failed && (normal_final || rc == Some(0)) {
        return None;
    }
    let text = result
        .as_ref()
        .and_then(|r| {
            [
                r["error"]["data"]["message"].as_str(),
                r["error"]["message"].as_str(),
                r["error"].as_str(),
                r["error_message"].as_str(),
                r["result"].as_str(),
                r["message"].as_str(),
            ]
            .into_iter()
            .flatten()
            .find(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| {
                r["errors"].as_array().map(|errors| {
                    errors
                        .iter()
                        .filter_map(|e| e.as_str())
                        .collect::<Vec<_>>()
                        .join("; ")
                })
            })
        })
        .filter(|t| !t.trim().is_empty());
    let text_is_structured = text.is_some();
    let bytes = text.as_deref().map(str::as_bytes).unwrap_or(stderr);
    let mut exact = ExactRedactor::new(secrets.to_vec());
    let mut masked = exact.frame(bytes);
    // Flush a nonmatching suffix at EOF; the sentinel is removed below.
    masked.extend(exact.frame(b"\0"));
    let masked = Redactor::default().frame(&masked);
    let text = String::from_utf8_lossy(&masked);
    let mut text: String = text
        .chars()
        .filter(|c| aq_handoff_note::visible(*c) || *c == '\n')
        .collect();
    text = text.trim().to_owned();
    if text.is_empty() {
        return None;
    }
    if text.len() > ERROR_BYTES {
        let mut end = ERROR_BYTES - " [clipped]".len();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if text_is_structured {
            text.truncate(end);
        } else {
            let mut start = text.len() - (ERROR_BYTES - " [clipped]".len());
            while !text.is_char_boundary(start) {
                start += 1;
            }
            text = text[start..].to_owned();
        }
        text.push_str(" [clipped]");
    }
    Some(
        format!(
            "{}\n",
            serde_json::json!({
                "type":"result", "subtype":"error", "is_error":true, "result":text
            })
        )
        .into_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_handoff_note::{conclusion_of, final_text, harness::stop_stream};

    #[test]
    fn structured_errors_win_and_stderr_is_the_fallback_for_every_adapter() {
        for harness in ["Antigravity", "Claude", "Codex", "OpenCode"] {
            for rc in [Some(0), Some(2)] {
                let marker = serde_json::json!({"hook_event_name":"StopFailure", "last_assistant_message":"",
                    "error_message":"invalid model selection: unknown model"});
                let stream = stop_stream(marker.to_string().as_bytes()).unwrap();
                let error = failure_stream(&stream, b"less useful stderr", rc, &[]).unwrap();
                let conclusion = conclusion_of(harness, &error, rc, &[], false);
                assert!(
                    conclusion.contains("invalid model selection: unknown model"),
                    "{conclusion}"
                );
                assert!(!conclusion.contains("less useful stderr"));
                assert!(aq_handoff_note::proven_success(&error, rc, &[]).is_err());
            }
            let error = failure_stream(
                b"",
                b"invalid model selection: unknown model\n",
                Some(2),
                &[],
            )
            .unwrap();
            let conclusion = conclusion_of(harness, &error, Some(2), &[], false);
            assert!(conclusion.contains("invalid model selection: unknown model"));
            assert!(!conclusion.contains("no final message"));
        }
        let message = serde_json::json!({"type":"result","message":"model rejected"});
        let error =
            failure_stream(message.to_string().as_bytes(), b"stderr", Some(2), &[]).unwrap();
        assert_eq!(final_text(&error).as_deref(), Some("model rejected"));
        let errors = serde_json::json!({"type":"result","subtype":"error_during_execution", "is_error":true,"errors":["model refused", "try another model"]});
        let stream = stop_stream(errors.to_string().as_bytes()).unwrap();
        assert_eq!(
            final_text(&failure_stream(&stream, b"other", Some(0), &[]).unwrap()).as_deref(),
            Some("model refused; try another model")
        );
        let marker =
            serde_json::json!({"type":"error","error":{"data":{"message":"provider refused"}}});
        let stream = stop_stream(marker.to_string().as_bytes()).unwrap();
        assert_eq!(
            final_text(&failure_stream(&stream, b"other", Some(1), &[]).unwrap()).as_deref(),
            Some("provider refused")
        );
        let marker = serde_json::json!({"hook_event_name":"StopFailure", "error":"authentication_failed",
            "error_details":"provider refused the login", "last_assistant_message":"Previous turn"});
        let stream = stop_stream(marker.to_string().as_bytes()).unwrap();
        assert_eq!(
            final_text(&failure_stream(&stream, b"other", Some(0), &[]).unwrap()).as_deref(),
            Some("provider refused the login")
        );
    }

    #[test]
    fn diagnostic_redaction_precedes_utf8_clipping_for_antigravity_and_codex() {
        let secret = format!("login-{}", "q".repeat(40));
        let shaped = ["aqa_", &"Q".repeat(43)].concat();
        let message = format!("invalid model {secret} {shaped} {}", "é".repeat(2000));
        let secrets = vec![Zeroizing::new(secret.as_bytes().to_vec())];
        for harness in ["Antigravity", "Codex"] {
            for structured in [false, true] {
                let stream = if structured {
                    format!("{}\n", serde_json::json!({"type":"result","subtype":"error", "is_error":true,"result":message})).into_bytes()
                } else {
                    vec![]
                };
                let error = failure_stream(&stream, message.as_bytes(), Some(2), &secrets).unwrap();
                let text = final_text(&error).unwrap();
                assert!(!text.contains(&secret));
                assert!(!text.contains(&shaped));
                if structured {
                    assert!(text.contains("*****"));
                }
                let short = failure_stream(
                    b"",
                    format!("{secret} {shaped}").as_bytes(),
                    Some(2),
                    &secrets,
                )
                .unwrap();
                assert!(final_text(&short).unwrap().contains("*****"));
                assert!(text.len() <= ERROR_BYTES);
                assert!(text.ends_with(" [clipped]"));
                let conclusion = conclusion_of(harness, &error, Some(2), &[], false);
                assert!(conclusion.len() <= 500);
                assert!(!conclusion.contains(&secret));
                assert!(!conclusion.contains(&shaped));
            }
        }
    }

    #[test]
    fn success_and_normal_final_messages_are_unchanged() {
        let marker = serde_json::json!({"last_assistant_message":"Done.\nChanges: none"});
        let stream = stop_stream(marker.to_string().as_bytes()).unwrap();
        for rc in [Some(0), Some(2), None] {
            assert!(failure_stream(&stream, b"warning", rc, &[]).is_none());
        }
        assert!(failure_stream(b"", b"warning", Some(0), &[]).is_none());
        assert!(failure_stream(b"", b"", Some(2), &[]).is_none());
        let secrets = vec![Zeroizing::new(b"model-private-login".to_vec())];
        let error = failure_stream(b"", b"invalid model", Some(2), &secrets).unwrap();
        assert_eq!(final_text(&error).as_deref(), Some("invalid model"));
    }

    #[test]
    fn capture_preserves_exit_stdout_and_only_a_bounded_stderr_tail() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("stderr");
        for harness in [DriverHarness::Codex, DriverHarness::Antigravity] {
            let script = capture(
                "printf 'normal stdout'; printf '%20000s' '' >&2; printf 'invalid model selection' >&2; exit 2",
                harness,
            )
            .replace("mkdir -p /aq/out", "true")
            .replace(STDERR_FILE, path.to_str().unwrap());
            let output = std::process::Command::new("bash")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2));
            assert_eq!(output.stdout, b"normal stdout");
            assert_eq!(
                output.stderr.len(),
                usize::from(harness != DriverHarness::Antigravity)
                    * (20000 + "invalid model selection".len())
            );
            let stderr = std::fs::read(&path).unwrap();
            assert_eq!(stderr.len(), 16384);
            assert!(stderr.ends_with(b"invalid model selection"));
            let error = failure_stream(b"", &stderr, Some(2), &[]).unwrap();
            assert_eq!(
                final_text(&error).as_deref(),
                Some("invalid model selection")
            );
        }
    }
}
