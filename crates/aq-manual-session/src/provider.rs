//! Shared interactive provider recipes. Credentials are read only inside the sandbox.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
pub const CLAUDE: &str = r#"set -euo pipefail
umask 077
m=/aq/private/material
[ -s "$m" ] || { echo 'Subscription login is unavailable'; exit 90; }
token=$(cat "$m"); rm -f "$m"
export HOME=/aq/home TERM=xterm-256color IS_SANDBOX=1
mkdir -p "$HOME/.claude"
printf '%s' '{"hasCompletedOnboarding":true,"projects":{"/aq/work":{"hasTrustDialogAccepted":true}}}' > "$HOME/.claude.json"
printf '%s' '{"theme":"dark"}' > "$HOME/.claude/settings.json"
cd /aq/work
exe=$(cat /aq/in/executable); model=$(cat /aq/in/model); effort=$(cat /aq/in/effort)
args=(--model "$model" --permission-mode acceptEdits --strict-mcp-config --setting-sources user --append-system-prompt-file /aq/in/context)
if [ "$effort" = off ]; then export MAX_THINKING_TOKENS=0; elif [ "$effort" != default ]; then args+=(--effort "$effort"); fi
CLAUDE_CODE_OAUTH_TOKEN="$token" exec "$exe" "${args[@]}"
"#;
pub const CODEX: &str = r#"set -euo pipefail
umask 077
export HOME=/aq/home CODEX_HOME=/aq/home/.codex TERM=xterm-256color
mkdir -p "$CODEX_HOME"
[ -s /aq/private/material ] || { echo 'ChatGPT subscription login is unavailable'; exit 90; }
cat /aq/private/material > "$CODEX_HOME/auth.json"
rm -f /aq/private/material
cat /aq/in/codex-config > "$CODEX_HOME/config.toml"
cd /aq/work
exe=$(cat /aq/in/executable)
if [ -d /aq/in/codex-runtime ]; then
  actual=$(sha256sum "$exe"); actual=${actual%% *}
  [ "$actual" = "$(cat /aq/in/codex-digest)" ] || { echo 'Installed Codex does not match its pinned helpers'; exit 91; }
  runtime="$HOME/.codex-runtime"
  mkdir -p "$runtime"
  cp -L "$exe" "$runtime/codex"
  cp -R /aq/in/codex-runtime/. "$runtime/"
  chmod 700 "$runtime/codex" "$runtime/codex-code-mode-host" "$runtime/codex-path/rg" "$runtime/codex-resources/bwrap"
  exe="$runtime/codex"
  export PATH="$runtime/codex-path:$PATH"
fi
model=$(cat /aq/in/model); effort=$(cat /aq/in/effort)
"$exe" --no-daemon --no-alt-screen --sandbox danger-full-access --ask-for-approval never --model "$model" -c "model_reasoning_effort=\"$effort\"" -c 'model_provider="openai"' -c 'forced_login_method="chatgpt"' 
"#;
pub fn validate_material(spec: &Value, bytes: &[u8]) -> Result<()> {
    if spec["provider"] == "openai" {
        aq_session_host::PrivateLaunchInput::validate_chatgpt_auth_json(bytes)
    } else {
        ensure!(
            !bytes.is_empty()
                && bytes.len() <= 65536
                && std::str::from_utf8(bytes).is_ok_and(
                    |s| !s.trim().is_empty() && s.trim().bytes().all(|b| b.is_ascii_graphic())
                ),
            "subscription login is unavailable"
        );
        Ok(())
    }
}
pub fn validated_model(spec: &Value) -> Result<&str> {
    let model = spec["model"].as_str().context("interactive model")?;
    ensure!(
        !model.is_empty()
            && model.len() <= 128
            && !model.starts_with('-')
            && model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._:/".contains(&b)),
        "invalid interactive model"
    );
    Ok(model)
}
pub fn codex_config(spec: &Value) -> Result<String> {
    // JSON strings are valid TOML basic strings; only these known scalar options
    // cross into CLI configuration. Never copy a host config or arbitrary options.
    let quote = |v: &str| serde_json::to_string(v).expect("string serializes");
    let model = spec["model"].as_str().context("model missing")?;
    let effort = spec["reasoning"].as_str().context("effort missing")?;
    let context = "You are an interactive coding agent in an isolated project workspace. Wait for the owner's instructions. Read AGENTS.md and .aq/PRIME.md before project work. Do not change host services, credentials, pools or other projects. This session stays open until the owner stops it.";
    let mut config = format!(
        "model = {}\nmodel_reasoning_effort = {}\nforced_login_method = \"chatgpt\"\ncli_auth_credentials_store = \"file\"\ncheck_for_update_on_startup = false\ndeveloper_instructions = {}\n[projects.\"/aq/work\"]\ntrust_level = \"trusted\"\n",
        quote(model),
        quote(effort),
        quote(context)
    );
    if let Some(tier) = spec["options"]["service_tier"].as_str() {
        ensure!(
            ["fast", "flex", "priority", "default", "auto"].contains(&tier),
            "unsupported service tier"
        );
        config = format!("service_tier = {}\n{config}", quote(tier));
    }
    Ok(config)
}

/// Hook for open-ended sessions: unlike managed task handoff hooks, every completed
/// turn is idle. The marker is atomically replaced and cleared before new input.
pub const IDLE_HOOK: &str =
    "umask 077; p=$(mktemp /aq/out/idle.XXXXXX) && cat > \"$p\" && mv \"$p\" /aq/out/stop.json";
/// Codex passes its notify JSON as the last shell argument.
pub const CODEX_NOTIFY: &str = "umask 077; p=$(mktemp /aq/out/idle.XXXXXX) && printf '%s' \"$1\" > \"$p\" && mv \"$p\" /aq/out/stop.json";

/// The same manual launch recipes with turn markers enabled for supervisors.
/// Manual sessions continue using CLAUDE/CODEX and codex_config unchanged.
pub fn supervised_script(codex: bool) -> String {
    if codex {
        return CODEX.into();
    }
    let hook = serde_json::json!([{"hooks":[{"type":"command","command":IDLE_HOOK}]}]);
    let settings =
        serde_json::json!({"theme":"dark","hooks":{"Stop":hook,"StopFailure":hook}}).to_string();
    CLAUDE.replace("{\"theme\":\"dark\"}", &settings.replace('\'', "'\\''"))
}

pub fn supervised_codex_config(spec: &Value) -> Result<String> {
    let notify = serde_json::to_string(&["/bin/sh", "-c", CODEX_NOTIFY, "aq-notify"])?;
    Ok(format!("notify = {notify}\n{}", codex_config(spec)?))
}

pub use aq_handoff_note::read_private as read_claude_token;
