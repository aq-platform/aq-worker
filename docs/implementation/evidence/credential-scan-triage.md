# Credential-shaped matches in aq-worker source: triage

Task `84a0156f-0000-4000-8000-0000000001d0`. Trigger: the global supervisor scan
(comment 975e0741 on task `87b7ecb6-e317-4913-979b-da2a4488a230`) reported
1 API-key-shaped string in the patch of retained result
`355c3e09-baed-4b81-81d2-279abc87d1de` (`opencode-probe-1.md`), and 38
credential-shaped matches across 17 files in a full source scan at `e20ac30a`.
The scan did not establish whether they were real.

**Conclusion: none of the matches is plausibly real.** All 31 matches on current
main are test fixtures, recorded test output of those fixtures, or not credentials
at all (an `sk-` inside an ordinary word). Nothing needed a placeholder, so this
task changes no source and files no rotation follow-up tasks.

No value is reproduced here. Every match is referred to by `path:line`, family,
its first 4 characters at most, and its length. All classifications use structural
evidence only. No value was used to authenticate anywhere.

## Scan

| | |
|---|---|
| Tool | Python 3 pattern scan over every blob of a Git tree (below). No gitleaks or other scanner is installed in the sandbox. Its patterns are the token families of the repository's own scanner, `packaging/sandbox/credential_scan.py` `TOKEN_PATTERN`, plus the agent credential shape of `crates/aq-agent-channel/src/lib.rs` (`aqa_` and at least 32 token characters). |
| Versions | Python 3.11.2, git 2.56.0; scan script sha256 `a64ec11a342418cb03c4ef8aaca7e29800ad9fc82cde78b677a85ef92b7f2712` (the script block below, extracted with ``awk '/^```python/{f=1;next} /^```/{f=0} f'``; an earlier revision of this doc recorded a hash that did not match the printed script) |
| Commit scanned | main `4ac1f5f2586fb47b79a38f7d5bb575a906e352a5`, rescanned at main `fc1845173c868f363b0760b0dfbf93a203048333` (2026-12-23) with byte-identical output (same 31 `path:line` rows), and `e20ac30a51f607c2e75659b634c7c1cd83688f0b` to reconcile |
| Command | `python3 -I scan.py /aq/git-source 4ac1f5f2` (and `… e20ac30a`, `… fc184517`) |
| Scope | Every tracked blob of the commit, line by line. Worker logs are out of scope (task `…01c9`). |

Script (`scan.py`). It prints only the first 4 characters of a match:

```python
#!/usr/bin/env python3
import re, subprocess, sys
gitdir, rev = sys.argv[1], sys.argv[2]
G = ["git", "-c", "safe.directory=" + gitdir, "--git-dir=" + gitdir]
FAM = [
  ("aq-token",   re.compile(rb"aqa_[A-Za-z0-9_-]{32,}")),
  ("api-key",    re.compile(rb"sk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AIza[A-Za-z0-9_-]{30,}|AKIA[A-Z0-9]{16}")),
  ("jwt",        re.compile(rb"eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{16,}")),
  ("private-key",re.compile(rb"-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----")),
]
ls = subprocess.run(G + ["ls-tree", "-r", "-z", rev], capture_output=True, check=True).stdout
for ent in ls.split(b"\0"):
    if not ent: continue
    meta, path = ent.split(b"\t", 1)
    mode, typ, oid = meta.split()
    if typ != b"blob": continue
    data = subprocess.run(G + ["cat-file", "blob", oid.decode()], capture_output=True, check=True).stdout
    for n, line in enumerate(data.split(b"\n"), 1):
        for fam, rx in FAM:
            for m in rx.finditer(line):
                v = m.group(0)
                print(f"{path.decode()}:{n}\t{fam}\t{v[:4].decode(errors='replace')}…\tlen={len(v)}")
```

The `sk-` pattern deliberately has no left word boundary. That is what reproduces
the supervisor's counts exactly (see the reconciliation below). Adding
`credential_scan.py`'s `(?<![A-Za-z0-9])` boundary removes the 10 in-word
false positives (`disk-…`, `task-…`).

## Reconciliation with the reported counts

| Scan | AQ token | API key | JWT | Private-key header | Total | Files |
|---|---|---|---|---|---|---|
| Supervisor, `e20ac30a` (reported) | 5 | 21 | 8 | 4 | 38 | 17 |
| This scan, `e20ac30a` | 5 | 21 | 8 | 4 | **38** | **17** |
| This scan, main `4ac1f5f2` | 0 | 19 | 8 | 4 | **31** | **13** |
| This scan, main `fc184517` | 0 | 19 | 8 | 4 | **31** | **13** |

- **`e20ac30a`: identical.** All 38 matches and all 17 files agree per family.
  The 10 API-key matches that a word-bounded `sk-` pattern would not report are
  `sk-` substrings inside words: `persistent-disk-during-attempt…` ×4, the
  `task-postgres…` path ×5 and the `task-0123…` identifier ×1.
- **Main has 7 fewer matches, in 4 fewer files.** All 7 were removed by
  `c1b96298` ("Keep mock credentials out of stopped worker checkouts",
  2026-12-15). That commit builds the fixtures at test run time instead of
  keeping them as literals, and it redacted the duplicate from the probe log:
  - `crates/aq-handoff-note/src/lib.rs:406,412,415,416`: aq-token `aqa_` ×4
    (lengths 40, 40, 41, 39). Secrets-matcher test fixtures, now built with
    `format!("aqa_{tail}")` from an `abcdefghijklmnopqrstuvwxyz0123456789` tail.
  - `crates/aq-sandbox-archive/src/redact.rs:62`: aq-token `aqa_` (len 40),
    a redactor test fixture with the same alphabet tail, now built at run time.
  - `crates/aq-worker/tests/sandbox_runner/login.rs:15`: api-key `sk-a`
    (len 39). The `TOKEN` const of the login tests, now
    `format!("sk-ant-{tail}")` with `tail = "oat01-fixture-subscription-token"`.
    The removed literal is byte-identical to this runtime value (checked by
    comparing the two, without printing either).
  - `docs/implementation/evidence/live-probes/opencode-probe-1.md:54`:
    api-key `sk-a` (len 39), the same string as the login.rs fixture, now
    redacted. See the next section.
- Two lines moved without changing their matches: `packaging/service/tests/test_install.py`
  went from line 1451 at `e20ac30a` to 1403 on main, and `docs/operations/task-postgres.md` went from 178 and 181 to 198 and 201.

## The opencode-probe-1.md match (result 355c3e09)

- `aq run result.review.patch -p report_id=355c3e09-baed-4b81-81d2-279abc87d1de
  -p revision=e47f90658ed358b56343781af4c30ba839ba947228e4a255e174f9556ab69a1f`
  served the patch: 4985 bytes, sha256 `8da6f8cf5ecbc1f2e46ba25a67f42cd8cd078e456686ddf2f25d71552183f1d4`
  (verified locally), base `f92754e2`, head `e20ac30a`. Attempt `2cb3257a`
  pushed it to `aq/d26cbd97-…`. It changes only
  `docs/implementation/evidence/live-probes/opencode-probe-1.md`.
- Its one added credential-shaped string (`sk-a…`, len 39) is **byte-identical**
  to the sandbox-runner login test fixture `TOKEN`. That value spells out its
  own role: `sk-ant-` + `oat01-fixture-subscription-token`. The probe agent
  quoted it while reporting a workspace grep of the baseline tree. The
  surrounding text calls it "an explicit named test fixture".
- **Classification: test fixture (quoted duplicate).** Not a real credential, so
  there is nothing to rotate. It is already off main: `c1b96298` replaced the quote
  with "example value redacted after the probe" and made the fixture a run-time
  value. Current main has no match in this file.

## Classification of every match on main `4ac1f5f2` (unchanged at `fc184517`)

Classes: **test fixture**, **documented placeholder**, **redacted sample** (recorded
output of a fixture), **plausibly real**, and **not a credential** (an `sk-`
inside an ordinary word, which only the unbounded pattern matches).

| # | path:line | Type | First 4 / len | Classification | Rationale |
|---|---|---|---|---|---|
| 1 | `crates/aq-session-host/src/private_inputs/tests.rs:85` | api-key | `sk-p` / 23 | test fixture | Unit-test `key` written into a temp dir. The value is three lowercase dictionary words joined by hyphens (`sk-private-…`), with no entropy. |
| 2 | `crates/aq-session-host/src/private_inputs/tests.rs:179` | api-key | `sk-p` / 23 | test fixture | Same literal as #1, asserted back from the temp dir. |
| 3 | `crates/aq-session-host/tests/fixtures/native-stdin-peer.c:11` | api-key | `sk-p` / 23 | test fixture | Same literal as #1 inside a synthetic C test peer (`tests/fixtures/`, "synthetic image"). |
| 4 | `crates/aq-session-host/tests/local_tmux/native_private.rs:77` | api-key | `sk-p` / 23 | test fixture | Same literal as #1, an integration-test assertion. |
| 5 | `crates/aq-session-host/tests/local_tmux/native_private.rs:88` | api-key | `sk-p` / 23 | test fixture | Same literal as #1, written as `material.bin` in a test temp dir. |
| 6 | `crates/aq-session-host/tests/local_tmux/native_private.rs:240` | api-key | `sk-p` / 23 | test fixture | Same literal as #1 in an `OPENAI_API_KEY` JSON test blob. |
| 7 | `docs/implementation/C3b-evidence/review-red.log:81` | jwt | `eyJh` / 62 | redacted sample | Recorded red-test output quoting the `test_template_tool.py:251` fixture (#28). HS256, header `{alg}` only, payload `{sub}` only, 22-character signature containing the run `abcdef`. |
| 8 | `docs/implementation/C3b-evidence/review-red.log:104` | jwt | `eyJh` / 62 | redacted sample | Same as #7 (later run in the same log). |
| 9 | `docs/implementation/C3b-evidence/review-red.log:127` | jwt | `eyJh` / 62 | redacted sample | Same as #7. |
| 10 | `docs/implementation/C3b-evidence/review-red.log:150` | jwt | `eyJh` / 62 | redacted sample | Same as #7. |
| 11 | `docs/implementation/C3b-evidence/secret-shapes-red.log:24` | jwt | `eyJh` / 62 | redacted sample | Same fixture as #7, in another recorded red-test log. |
| 12 | `docs/implementation/C3b-evidence/secret-shapes-red.log:45` | jwt | `eyJh` / 62 | redacted sample | Same as #11. |
| 13 | `docs/implementation/C3b-evidence/secret-shapes-red.log:66` | jwt | `eyJh` / 62 | redacted sample | Same as #11. |
| 14 | `docs/implementation/C3b-public-constants-evidence/capability-label-root-cause.log:4` | api-key | `sk-d` / 23 | not a credential | The `sk-` inside `persistent-disk-during-attempt`, a public Serde label in the worker binary. This is the scanner false positive that log documents. |
| 15 | `docs/implementation/C3b-public-constants-evidence/metadata-red.log:22` | api-key | `sk-d` / 33 | not a credential | Same Serde label (`…disk-during-attempt_…`) quoted in a red-test log. |
| 16 | `docs/implementation/C3b-public-constants-evidence/regression-red.log:48` | private-key | `----` / 27 | redacted sample | A bare `BEGIN PRIVATE KEY` marker between `public-prefix` and `public-suffix` in recorded test output. The next line is not a base64 key body, so no key material is present. |
| 17 | `docs/implementation/C3b-public-constants.md:102` | api-key | `sk-d` / 33 | not a credential | Same Serde label as #15, explained in prose ("The `sk-` within `disk-`"). |
| 18 | `docs/operations/task-postgres.md:8` | api-key | `sk-p` / 29 | not a credential | The `sk-` inside a relative link path `../implementation/task-postgres…/`. |
| 19 | `docs/operations/task-postgres.md:8` | api-key | `sk-p` / 29 | not a credential | Second link on the same line, same path. |
| 20 | `docs/operations/task-postgres.md:9` | api-key | `sk-p` / 29 | not a credential | Same path in a `README.md` link. |
| 21 | `docs/operations/task-postgres.md:198` | api-key | `sk-p` / 29 | not a credential | Same path in a `probe.sh` link. |
| 22 | `docs/operations/task-postgres.md:201` | api-key | `sk-p` / 29 | not a credential | Same path in a `postgres-packages.txt` link. |
| 23 | `packaging/service/tests/test_install.py:1403` | api-key | `sk-a` / 23 | test fixture | A fake `journalctl` line fed to `worker_service_report`. The test asserts that it comes out as `token [redacted] seen`. The value is the sequential runs `abc`, `DEF`, `123`. |
| 24 | `scripts/tests/test_boat_materialize.py:86` | api-key | `sk-d` / 23 | not a credential | Same Serde label as #14, in the test `test_public_serde_labels_do_not_hide_adjacent_credentials`, which asserts that it is not secret-shaped. |
| 25 | `scripts/tests/test_template_tool.py:145` | api-key | `sk-0` / 29 | not a credential | `task-0123456789abcdef…`, a task identifier. `test_task_identifier_is_not_a_provider_key` asserts that it is not a key. |
| 26 | `scripts/tests/test_template_tool.py:151` | api-key | `sk-0` / 29 | test fixture | The same `0123456789` + `abcdef…` sequential body prefixed with `sk-` to show that the scanner catches it. |
| 27 | `scripts/tests/test_template_tool.py:182` | private-key | `----` / 35 | test fixture | A bare `BEGIN OPENSSH PRIVATE KEY` marker in a scanner test's input list, with no key body. |
| 28 | `scripts/tests/test_template_tool.py:251` | jwt | `eyJh` / 62 | test fixture | Scanner test input ("These catch credentials supplied through … JWTs"). HS256, payload `{sub}` only, no issuer, audience or expiry, and the signature has the run `abcdef`. |
| 29 | `scripts/tests/test_template_tool.py:307` | api-key | `sk-d` / 33 | test fixture | A standalone `sk-` followed by the public label text `during-attempt_…`, with `'x' * 40` appended at run time. The test asserts that the scanner *does* flag it (`assertTrue(secret_shaped)`). The body is a public Serde label, not a secret. |
| 30 | `scripts/tests/test_template_tool.py:343` | private-key | `----` / 35 | test fixture | Bare `BEGIN OPENSSH PRIVATE KEY` marker that the scanner must refuse. No key body. |
| 31 | `scripts/tests/test_template_tool.py:396` | private-key | `----` / 27 | test fixture | Bare `BEGIN PRIVATE KEY` marker inside a public-constant fixture. No key body. |

### Counts on main `4ac1f5f2`

| Classification | Count |
|---|---|
| test fixture | 13 (#1–6, 23, 26–31) |
| documented placeholder | 0 |
| redacted sample | 8 (#7–13, 16) |
| not a credential (`sk-` inside a word) | 10 (#14, 15, 17–22, 24, 25) |
| plausibly real | **0** |
| **Total** | **31** |

The 7 matches found only at `e20ac30a` (5 aq-token, 2 api-key, listed above) are
all test fixtures, counting the probe-file quote of one. That gives the following split
for all 38 at `e20ac30a`: 20 test fixtures, 8 redacted samples, 10 not credentials
and 0 plausibly real.

## Remediation and follow-ups

- **Placeholders:** none needed. No match is plausibly real, and the one string
  that came from a result (the probe-file quote) was already removed by `c1b96298`.
- **Allowlist entries:** none added.
- **Rotation follow-up tasks:** none filed, because no credential family has a
  plausibly real member. Rotation by an operator is not needed.
