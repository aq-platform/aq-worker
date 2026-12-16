# Antigravity signed-in model observation

Source: the assigned task records the owner running `agy models` and `agy usage`
on the owner's host on 2026-12-12, signed in with Google, using agy 1.5.27.
This sandbox cannot sign in. These are transcribed owner observations, not a
sandbox execution or an independently verified transcript; no exit code or
verbatim display labels were provided. `models-oauth-route.txt` expands the
owner's listed IDs exactly (20 models).

Route: provider `google`, harness `antigravity`, credential kind
`antigravity_oauth_token`, transport `google_login_egress`.
The owner reports two quota pools from `agy usage`, each with a weekly and a
five-hour window: `Gemini Models` for Gemini models and `Claude and GPT models`
for Claude models. No GPT model was listed; none is added.

The 25-model API-key list remains as recorded under
`../antigravity-cli-1.5.25/runtime/models-api-key-route.txt`.
Signed-in excludes gemini-4-argon variants, gemini-3.8/3.7/3.6-flash variants and
gemini-3.1-pro variants. Its orchestrators and Claude models are not enabled for
the API-key route. The catalog executable remains pinned to 1.5.25; this task
updates model metadata, not CLI qualification or sandbox image pins.

Catalog release: aq-harness-catalog 0.1.2 with aq-admission 0.3.6 companion.
In aq-server, re-vendor the complete `aq-harness-catalog-0.1.2` crate using
`python3 scripts/vendor-harness-catalog.py --output /tmp/aq-server-vendor/aq-harness-catalog-0.1.2`,
install it under `vendor/aq-harness-catalog-0.1.2`, and advance the pinned
path/patch dependency. Sandbox admission consumers also re-vendor
`protocol/releases/aq-admission-0.3.6.tar.gz`. Server admission must use route-aware
model checks and the model's quota pool. No aq-server files were changed here.
