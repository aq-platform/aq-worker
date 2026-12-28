use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{fs, path::Path, process::Command};

/// The Claude Code CLI the C6a recipe (`adapter/claude.rs` `CLAUDE_CLI_VERSION`)
/// admits; any other manifest `cli_version` is refused there.
const CLAUDE_CLI_VERSION: &str = aq_harness_catalog::CLAUDE_CLI_VERSION;
const GEMINI_CLI_VERSION: &str = aq_worker::native::adapter::gemini::GEMINI_CLI_VERSION;

/// A CLI bump must change the catalog, never create another production version pin.
#[test]
fn harness_versions_and_profile_ids_have_no_independent_source_literal() {
    use syn::visit::{self, Visit};
    fn assert_version_free_ids(value: &str) {
        for name in ["codex", "claude", "opencode", "antigravity"] {
            for suffix in value.split(&format!("{name}-")).skip(1) {
                let part = suffix.split('-').next().unwrap();
                assert!(
                    !(part.contains('.')
                        && part.chars().next().is_some_and(|c| c.is_ascii_digit())),
                    "version in harness identifier: {value}"
                );
            }
        }
    }
    struct Versions;
    impl<'ast> Visit<'ast> for Versions {
        fn visit_item(&mut self, item: &'ast syn::Item) {
            // Unit test modules may deliberately name rejected and historical versions.
            if let syn::Item::Mod(module) = item
                && module.attrs.iter().any(|a| {
                    a.path().is_ident("cfg")
                        && a.parse_args::<syn::Path>()
                            .is_ok_and(|p| p.is_ident("test"))
                })
            {
                return;
            }
            visit::visit_item(self, item);
        }
        fn visit_lit_str(&mut self, literal: &'ast syn::LitStr) {
            let value = literal.value();
            assert_version_free_ids(&value);
            for version in aq_harness_catalog::catalog()
                .harnesses
                .iter()
                .map(|h| h.cli_version.as_str())
                .chain(["0.166.0"])
            {
                assert!(
                    !value.contains(version),
                    "independent harness version pin: {value}"
                );
            }
        }
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            let tokens = mac.tokens.to_string();
            assert_version_free_ids(&tokens);
            for version in aq_harness_catalog::catalog()
                .harnesses
                .iter()
                .map(|h| h.cli_version.as_str())
                .chain(["0.166.0"])
            {
                assert!(
                    !tokens.contains(version),
                    "independent harness version in macro: {tokens}"
                );
            }
        }
    }
    fn check(path: &Path) {
        for entry in fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if !matches!(
                    path.file_name().unwrap().to_str().unwrap(),
                    "tests" | "codex_process_scenarios" | "e0-qual" | "qualification"
                ) {
                    check(&path);
                }
            } else if matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("py" | "sh")
            ) && !path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("test_")
            {
                let source = fs::read_to_string(&path).unwrap();
                assert_version_free_ids(&source);
                for version in aq_harness_catalog::catalog()
                    .harnesses
                    .iter()
                    .map(|h| h.cli_version.as_str())
                    .chain(["0.166.0"])
                {
                    assert!(
                        !source.contains(version),
                        "independent harness version in {}",
                        path.display()
                    );
                }
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && path.file_name().unwrap() != "tests.rs"
                && !path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with("_tests.rs")
            {
                let source = fs::read_to_string(&path).unwrap();
                let parsed =
                    syn::parse_file(&source).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                Versions.visit_file(&parsed);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for directory in [
        "crates",
        "protocol",
        "vendor",
        "scripts",
        "tools",
        "packaging",
    ] {
        check(&root.join(directory));
    }
    assert_eq!(
        aq_codex_mapper::CODEX_CLI_VERSION,
        aq_harness_catalog::catalog()
            .harness("codex")
            .unwrap()
            .cli_version
    );
}

#[test]
fn codex_native_runtime_pins_match_the_catalog() {
    let pins: Value =
        serde_json::from_str(include_str!("../../../packaging/native-runtime/pins.json")).unwrap();
    let codex = aq_harness_catalog::catalog().harness("codex").unwrap();
    assert_eq!(codex.cli_version, aq_codex_mapper::CODEX_CLI_VERSION);
    for name in [
        "codex",
        "codex-code-mode-host",
        "codex-path/rg",
        "codex-resources/bwrap",
    ] {
        assert!(pins["inputs"][name].get("version").is_none());
        assert_eq!(pins["inputs"][name]["version_catalog"], "codex", "{name}");
    }
    assert_eq!(pins["inputs"]["codex"]["catalog_binary"], "codex");
    assert!(pins["inputs"]["codex"].get("sha256").is_none());
    assert!(pins["inputs"]["codex"].get("bytes").is_none());
}

fn lowercase_hex(value: &Value, length: usize) -> bool {
    value.as_str().is_some_and(|s| {
        s.len() == length
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn assert_digests(pin: &Value, name: &str, fields: &[&str]) {
    for &field in fields {
        assert!(
            lowercase_hex(&pin[field], 64),
            "{name} {field} must be lowercase hex SHA-256"
        );
    }
}

fn assert_harness_pins(pins: &Value) {
    assert_eq!(
        pins["inputs"]["codex"]["version"],
        aq_codex_mapper::CODEX_CLI_VERSION
    );
    let claude_pin = &pins["inputs"]["claude"];
    assert_eq!(claude_pin["version"], CLAUDE_CLI_VERSION);
    assert_eq!(
        claude_pin["url"],
        format!(
            "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-{CLAUDE_CLI_VERSION}.tgz"
        )
    );
    assert_eq!(claude_pin["archive_member"], "package/claude");
    assert_digests(claude_pin, "claude", &["archive_sha256", "sha256"]);
    let opencode_pin = &pins["inputs"]["opencode"];
    let opencode_version = aq_worker::native::adapter::opencode::OPENCODE_CLI_VERSION;
    assert_eq!(opencode_pin["version"], opencode_version);
    assert_eq!(
        opencode_pin["url"],
        format!(
            "https://registry.npmjs.org/opencode-linux-x64/-/opencode-linux-x64-{opencode_version}.tgz"
        )
    );
    assert_eq!(opencode_pin["archive_member"], "package/bin/opencode");
    assert_digests(opencode_pin, "opencode", &["archive_sha256", "sha256"]);
    // Verified against the 1.19.6 npm archive and its native executable.
    // Checking exact bytes also rejects a different, well-formed digest.
    assert_eq!(
        opencode_pin["archive_sha256"],
        "378f7ba827c63e61390e35b9b26336c56b202bfe71a531cd10b488da771321ff"
    );
    assert_eq!(
        opencode_pin["sha256"],
        "aab0a58cd7fc5a1f17495b76c08e79989d331653d8b63156aca2f6e9e36d1173"
    );
    let antigravity = &pins["inputs"]["antigravity"];
    assert_eq!(
        antigravity["version"],
        aq_antigravity_mapper::ANTIGRAVITY_CLI_VERSION
    );
    assert_eq!(
        antigravity["url"],
        "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.25-4542227695927296/linux-x64/cli_linux_x64.tar.gz"
    );
    assert_eq!(antigravity["archive_member"], "antigravity");
    assert_eq!(
        antigravity["archive_sha256"],
        "1b46028b579c9e14ddff352caa5d921a4e9c6bd81cdfa936ab4c48ec5c217210"
    );
    assert_eq!(
        antigravity["sha256"],
        "f3eb9b40b736feb411c086e41f2bb314af91470c60d4fe1973125482f983e449"
    );
    let gemini_pin = &pins["inputs"]["gemini.tgz"];
    assert_eq!(gemini_pin["version"], GEMINI_CLI_VERSION);
    assert_eq!(
        gemini_pin["url"],
        format!(
            "https://registry.npmjs.org/@google/gemini-cli/-/gemini-cli-{GEMINI_CLI_VERSION}.tgz"
        )
    );
    assert_eq!(gemini_pin["bundle_member"], "package/bundle/gemini.js");
    assert_digests(gemini_pin, "gemini", &["sha256", "bundle_sha256"]);
}

fn assert_agent_pin(pins: &Value) {
    // The agent's CLI is aq-server's static aqv2 (spec 0006 section 9 step 3),
    // pinned by aq-server commit and SHA-256 until a release asset exists.
    let aqv2_pin = &pins["inputs"]["aqv2"];
    assert_eq!(
        aqv2_pin["source"],
        "https://github.com/ElectricJack/aq-server"
    );
    assert!(
        lowercase_hex(&aqv2_pin["source_revision"], 40),
        "aqv2 is pinned by a full aq-server commit"
    );
    assert_digests(aqv2_pin, "aqv2", &["sha256"]);
}

fn write_bundle(root: &Path, pins: &Value) -> Value {
    for (path, contents) in [
        ("bin/aq-worker", "runner"),
        ("bin/aq-session-host", "host"),
        ("bin/aq", "aq"),
        ("bin/aq-agent", "#!/bin/sh\nexec /opt/aq/bin/aq \"$@\"\n"),
        ("bin/aq-git", "git"),
        ("harnesses/codex/codex", "codex"),
        ("harnesses/claude/claude", "claude"),
        ("harnesses/opencode/opencode", "opencode"),
        ("harnesses/antigravity/agy", "antigravity"),
        ("harnesses/gemini/bundle/gemini.js", "gemini"),
        ("node/bin/node", "node"),
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), contents).unwrap();
        if path == "bin/aq" {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.join(path), fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let mut pins = pins.clone();
    pins["inputs"]["aqv2"]["sha256"] = serde_json::json!(format!("{:x}", Sha256::digest(b"aq")));
    fs::write(root.join("pins.json"), serde_json::to_vec(&pins).unwrap()).unwrap();
    let source = serde_json::json!({
        "revision": "a".repeat(40),
        "runner_version": env!("CARGO_PKG_VERSION"),
        "session_host_version": "0.1.5",
        "archive_sha256": "b".repeat(64)
    });
    fs::write(
        root.join("source.json"),
        serde_json::to_vec(&source).unwrap(),
    )
    .unwrap();
    source
}

fn generate_manifest(root: &Path, repo: &Path) -> Value {
    let status = Command::new("python3")
        .arg(repo.join("packaging/sandbox/bundle_manifest.py"))
        .arg(root)
        .status()
        .unwrap();
    assert!(status.success());
    serde_json::from_slice(&fs::read(root.join("manifest.json")).unwrap()).unwrap()
}

fn assert_harness_manifest(manifest: &Value, pins: &Value) {
    assert_eq!(manifest["harnesses"].as_array().unwrap().len(), 5);
    let harnesses = manifest["harnesses"].as_array().unwrap();
    for (entry, name, version) in [
        (&harnesses[0], "codex", &pins["inputs"]["codex"]["version"]),
        (
            &harnesses[1],
            "claude",
            &serde_json::json!(CLAUDE_CLI_VERSION),
        ),
        (
            &harnesses[2],
            "opencode",
            &pins["inputs"]["opencode"]["version"],
        ),
        (
            &harnesses[3],
            "antigravity",
            &pins["inputs"]["antigravity"]["version"],
        ),
        (
            &harnesses[4],
            "gemini",
            &serde_json::json!(GEMINI_CLI_VERSION),
        ),
    ] {
        assert_eq!(entry["name"], name);
        assert_eq!(entry["version"], *version);
    }
    for (entry, path, size) in [
        (
            &harnesses[1],
            "/opt/aq/harnesses/claude/claude",
            Some("claude".len()),
        ),
        (
            &harnesses[2],
            "/opt/aq/harnesses/opencode/opencode",
            Some("opencode".len()),
        ),
        (
            &harnesses[3],
            aq_antigravity_mapper::EXECUTABLE,
            Some("antigravity".len()),
        ),
        (
            &harnesses[4],
            "/opt/aq/harnesses/gemini/bundle/gemini.js",
            None,
        ),
    ] {
        assert_eq!(entry["path"], path);
        if let Some(size) = size {
            assert_eq!(entry["bytes"], size);
        }
    }
}

fn assert_binary_manifest(manifest: &Value, pins: &Value) {
    assert_eq!(
        manifest["aq_git"]["version"],
        pins["inputs"]["aq-git"]["version"]
    );
    assert_eq!(manifest["runner"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        manifest["node"]["version"],
        pins["inputs"]["node.tar.xz"]["version"]
    );
    // B7's "never ship aq" check, inverted (spec 0006 owner decision 5).
    assert_eq!(manifest["agent_client"]["name"], "aq");
    assert_eq!(manifest["agent_client"]["mode"], "0755");
    assert_eq!(
        manifest["agent_client"]["version"],
        pins["inputs"]["aqv2"]["version"]
    );
    assert_eq!(manifest["agent_client"]["path"], "/opt/aq/bin/aq");
    assert_eq!(manifest["agent_client"]["bytes"], "aq".len());
    assert_eq!(manifest["agent_client_wrapper"]["name"], "aq-agent");
    assert_eq!(
        manifest["agent_client_wrapper"]["path"],
        "/opt/aq/bin/aq-agent"
    );
}

fn assert_runtime_build(repo: &Path) {
    let definition = fs::read_to_string(repo.join("packaging/sandbox/Dockerfile.runtime")).unwrap();
    for check in [
        "install -o root -g root -m 0755 aqv2 /opt/aq/bin/aq ",
        "test \"$(stat -c '%a %u %g' /opt/aq/bin/aq)\" = \"755 0 0\"",
        "/opt/aq/bin/aq --help | grep -q '^Usage: aq '",
        "exec /opt/aq/bin/aq \"$@\"",
        // The wrapper's `result` reaches `aq result` (spec 0006 §9 step 4).
        "/opt/aq/bin/aq-agent result status 2>&1 >/dev/null | grep -q '\"invalid_contract_or_private_state\"'",
        // The shared target cache needs the touch step (AGENTS.md).
        "find crates vendor protocol packaging -type f -exec touch {} + \\\n    && cargo build --locked",
    ] {
        assert!(definition.contains(check), "bundle build lacks: {check}");
    }
    assert!(
        definition.contains("test \"$(/opt/aq/bin/aq --version)\" = \"aq $("),
        "the bundle build runs aq --version against the pin"
    );
    assert!(
        !definition.contains("test ! -e /opt/aq/bin/aq"),
        "the bundle must ship aq"
    );
}

fn assert_artifact_digests(root: &Path, manifest: &Value) {
    for artifact in manifest["harnesses"].as_array().unwrap().iter().chain([
        &manifest["agent_client"],
        &manifest["agent_client_wrapper"],
        &manifest["runner"],
        &manifest["session_host"],
        &manifest["aq_git"],
        &manifest["node"],
    ]) {
        let path = artifact["path"]
            .as_str()
            .unwrap()
            .strip_prefix("/opt/aq/")
            .unwrap();
        assert_eq!(
            artifact["sha256"],
            format!("{:x}", Sha256::digest(fs::read(root.join(path)).unwrap()))
        );
    }
}

#[test]
fn runtime_bundle_lists_pinned_harness_versions() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let pins = resolved_sandbox_pins();
    assert_harness_pins(&pins);
    assert_agent_pin(&pins);
    let bundle = tempfile::tempdir().unwrap();
    let source = write_bundle(bundle.path(), &pins);
    let manifest = generate_manifest(bundle.path(), &repo);
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["source"], source);
    assert_harness_manifest(&manifest, &pins);
    assert_binary_manifest(&manifest, &pins);
    assert_runtime_build(&repo);
    assert_artifact_digests(bundle.path(), &manifest);
    assert_eq!(manifest["proxies"]["responses"], "in-process:aq-worker");
    assert_eq!(manifest["proxies"]["gemini"], "in-process:aq-worker");
    assert_eq!(manifest["proxies"]["aq_loopback"], "in-process:aq-worker");
}

mod opencode_advertisement {
    use aq_worker::controller::allowlist::{
        AdvertisedEnvironment, TemplateAllowlistConfig, advertisements,
    };
    use aq_worker::native::adapter::opencode::OPENCODE_CLI_VERSION;
    use serde_json::json;

    fn select(environment: &str) -> AdvertisedEnvironment {
        serde_json::from_value(json!({"environment": environment,
            "estimated_cold_start_ms": 1500,
            "estimated_cold_start_cost": {"currency": "USD", "micros": 20}}))
        .unwrap()
    }

    fn allowlist(opencode_version: &str) -> Vec<u8> {
        let digest = |c: &str| format!("sha256:{}", c.repeat(64));
        serde_json::to_vec(&json!({"schema_version": 1, "entries": [
            {"name": "docker-local", "version": "1", "image_digest": digest("1"),
             "harness_versions": {"codex": aq_codex_mapper::CODEX_CLI_VERSION, "claude": aq_harness_catalog::CLAUDE_CLI_VERSION,
                                  "opencode": opencode_version}},
            {"name": "opencode-only", "version": "1", "image_digest": digest("2"),
             "harness_versions": {"opencode": opencode_version}},
            {"name": "codex-claude", "version": "1", "image_digest": digest("3"),
             "harness_versions": {"codex": aq_codex_mapper::CODEX_CLI_VERSION, "claude": aq_harness_catalog::CLAUDE_CLI_VERSION}}]}))
        .unwrap()
    }

    fn advertised(allowlist: &[u8], environment: &str, opencode: bool) -> Vec<(String, String)> {
        advertisements(allowlist, &[select(environment)], opencode, false).unwrap()[0]
            .harnesses
            .iter()
            .map(|h| (h.harness.clone(), h.version.clone()))
            .collect()
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(h, v)| (h.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn opencode_is_advertised_only_when_the_node_configures_it() {
        assert_eq!(OPENCODE_CLI_VERSION, "1.19.6");
        let list = allowlist(OPENCODE_CLI_VERSION);
        let without = pairs(&[
            ("claude", aq_harness_catalog::CLAUDE_CLI_VERSION),
            ("codex", aq_codex_mapper::CODEX_CLI_VERSION),
        ]);
        assert_eq!(advertised(&list, "docker-local", false), without);
        assert_eq!(
            advertised(&list, "docker-local", true),
            pairs(&[
                ("claude", aq_harness_catalog::CLAUDE_CLI_VERSION),
                ("codex", aq_codex_mapper::CODEX_CLI_VERSION),
                ("opencode", "1.19.6")
            ])
        );
        // Codex and Claude advertisement is the same with or without OpenCode.
        for opencode in [false, true] {
            assert_eq!(advertised(&list, "codex-claude", opencode), without);
        }
        // An environment offering only OpenCode is refused on a node without it.
        assert!(advertisements(&list, &[select("opencode-only")], false, false).is_err());
        assert_eq!(
            advertised(&list, "opencode-only", true),
            pairs(&[("opencode", "1.19.6")])
        );
        // The node opts in with `"opencode": true`; absent means not configured.
        let config = |doc| serde_json::from_value::<TemplateAllowlistConfig>(doc).unwrap();
        assert!(!config(json!({"path": "a.json", "advertise": []})).opencode);
        assert!(config(json!({"path": "a.json", "advertise": [], "opencode": true})).opencode);
    }

    #[test]
    fn antigravity_is_advertised_only_when_configured_and_pinned() {
        let config = |doc| serde_json::from_value::<TemplateAllowlistConfig>(doc).unwrap();
        assert!(!config(json!({"path": "a.json", "advertise": []})).antigravity);
        assert!(
            config(json!({"path": "a.json", "advertise": [], "antigravity": true})).antigravity
        );
        let mut list: serde_json::Value =
            serde_json::from_slice(&allowlist(OPENCODE_CLI_VERSION)).unwrap();
        for version in [aq_antigravity_mapper::ANTIGRAVITY_CLI_VERSION, "1.5.24"] {
            list["entries"][0]["harness_versions"]["antigravity"] = version.into();
            let bytes = serde_json::to_vec(&list).unwrap();
            let selected = [select("docker-local")];
            assert_eq!(
                advertised(&bytes, "docker-local", false),
                pairs(&[
                    ("claude", aq_harness_catalog::CLAUDE_CLI_VERSION),
                    ("codex", aq_codex_mapper::CODEX_CLI_VERSION)
                ])
            );
            let enabled = advertisements(&bytes, &selected, false, true);
            if version == "1.5.25" {
                let enabled = enabled.unwrap();
                let harness = &enabled[0].harnesses[0];
                assert_eq!(
                    (&*harness.harness, &*harness.version),
                    ("antigravity", "1.5.25")
                );
            } else {
                assert!(enabled.unwrap_err().to_string().contains("antigravity"));
            }
        }
    }

    #[test]
    fn configured_opencode_must_be_the_pinned_version() {
        let list = allowlist("1.18.34");
        let error = advertisements(&list, &[select("docker-local")], true, false).unwrap_err();
        assert!(error.to_string().contains("opencode"), "{error:#}");
        // Unconfigured, the mismatched pin is never advertised and the rest still is.
        assert_eq!(
            advertised(&list, "docker-local", false),
            pairs(&[
                ("claude", aq_harness_catalog::CLAUDE_CLI_VERSION),
                ("codex", aq_codex_mapper::CODEX_CLI_VERSION)
            ])
        );
    }
}

/// The legacy image installer consumes pins.json; CI refuses catalog drift.
#[test]
fn harness_pins_match_shared_catalog() {
    let pins = resolved_sandbox_pins();
    for harness in &aq_harness_catalog::catalog().harnesses {
        let bundle = &harness.bundle;
        assert_eq!(pins["platform"], bundle.platform);
        let raw: Value =
            serde_json::from_str(include_str!("../../../packaging/sandbox/pins.json")).unwrap();
        assert_eq!(
            raw["inputs"][&harness.name],
            serde_json::json!({"catalog_harness": harness.name})
        );
        let pin = &pins["inputs"][&harness.name];
        assert_eq!(
            pin,
            &serde_json::json!({
                "version": harness.cli_version,
                "url": bundle.url,
                "archive_sha256": bundle.archive_sha256,
                "archive_member": bundle.member,
                "sha256": bundle.binary_sha256,
            }),
            "{} pin differs from catalog",
            harness.name
        );
    }
}

fn resolved_sandbox_pins() -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new("python3")
        .arg("-B")
        .arg(root.join("packaging/sandbox/catalog_pins.py"))
        .arg(root.join("packaging/sandbox/pins.json"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
