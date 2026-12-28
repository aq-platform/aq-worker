# Manual Codex runtime helpers

Manual sessions keep the installed sandbox template and native qualification
unchanged. If that template contains only the Codex CLI, configure the optional
`manual.codex.runtime_bundle` directory on that worker instance. It supplies
`codex-code-mode-host`, `codex-path/rg`, and `codex-resources/bwrap` from the
same catalog-pinned Codex package as the installed executable.

The launcher bounds and hashes each helper against the checked-in native-runtime
pins before sandbox creation. Before a queued Codex attempt is granted, a node
whose helpers differ from the pins reinstalls them once from the pinned Codex
npm package (`@openai/codex@<catalog version>-linux-x64`, the source
`scripts/prepare-native-runtime-inputs.py` uses), checks them again, and
otherwise declines the attempt naming the file, the expected and the found value. Nonsecret helper files enter through the sandbox's
created-only archive API. Startup verifies the installed CLI hash, copies it and
its helpers into the session's private home, and launches the complete runtime
there. Other sessions, templates, native permission/qualification inputs and
host binaries are unchanged. Provider authentication remains a separate private
ChatGPT subscription document; no host configuration directory or API key is
copied. Startup failure and explicit Stop remove its auth cache while retaining
project source.

Do not disable `features.code_mode_host` to compensate for a missing executable:
that disables the installed CLI's tool runtime. A text answer, including a model's
predicted command output, is insufficient validation. Verify a real tool-call
output in the CLI rollout as well as the browser terminal. This is manual-mode
acceptance, not a new finite-task/native resource qualification.
