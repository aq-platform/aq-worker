Reduced public release-feed responses captured on 2026-12-12 with Python
urllib.request (User-Agent aq-harness-release-check). Only fields used by the
checker are retained. No archive bytes or credentials are recorded.

- https://api.github.com/repos/openai/codex/releases?per_page=100
- https://registry.npmjs.org/@anthropic-ai%2fclaude-code-linux-x64
- https://registry.npmjs.org/opencode-linux-x64

The npm snapshots retain the latest stable dist-tag and its platform tarball;
the GitHub snapshot retains tags, release flags and matching Linux musl assets.
Tests replace archive transport with a local in-memory tar to verify hashes.
