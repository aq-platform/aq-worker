use super::*;
use aq_session_protocol::{ArtifactRef, BudgetBasis, Capability, Digest, SpendingBudget, Text};

fn text(value: &str) -> Text {
    Text::new(value).unwrap()
}

fn harness() -> HarnessSettings {
    let fixture = ArtifactRef {
        id: text("fixture"),
        version: text("1"),
        digest: Digest::of(b"fixture"),
    };
    HarnessSettings {
        harness: text("antigravity"),
        cli_version: text("1.5.25"),
        adapter: fixture.clone(),
        environment: fixture,
        required_capabilities: vec![Capability {
            id: text(CONTAINER_CONFINEMENT_CAPABILITY),
            version: 1,
        }],
    }
}

fn model() -> ModelSettings {
    ModelSettings {
        provider: text("google"),
        model: text("gemini-3.8-flash-medium"),
        reasoning: text("default"),
        max_output_tokens: 4096,
        spending_budget: None,
    }
}

const ORIGIN: &str = "http://127.0.0.1:4321";

fn paths() -> AntigravityPaths<'static> {
    AntigravityPaths {
        workspace: Path::new("/workspace"),
        private_home: Path::new("/home/agent"),
        settings_dir: Path::new("/run/aq/antigravity/attempt"),
    }
}

fn capability() -> String {
    format!("{CAPABILITY_PREFIX}{}", "0abf".repeat(16))
}

fn route(capability: &str) -> AntigravityRoute<'_> {
    AntigravityRoute {
        origin: ORIGIN,
        capability,
        caller_environment: &[],
    }
}

#[test]
fn maps_the_pinned_recipe() {
    let capability = capability();
    let recipe = map(
        &harness(),
        &model(),
        paths(),
        true,
        AntigravityRoute {
            caller_environment: &["UNRELATED_VARIABLE"],
            ..route(&capability)
        },
    )
    .unwrap();
    assert_eq!(ANTIGRAVITY_CLI_VERSION, "1.5.25");
    assert_eq!(
        recipe.executable,
        Path::new("/opt/aq/harnesses/antigravity/agy")
    );
    assert_eq!(recipe.working_directory, Path::new("/workspace"));
    assert_eq!(
        recipe.arguments,
        [
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--mode",
            "accept-edits",
            "--disable-slash-commands",
            "--model",
            "gemini-3.8-flash-medium",
            "--settings",
            "/run/aq/antigravity/attempt/settings.json",
        ]
    );
    assert_eq!(
        recipe.environment,
        [
            ("HOME", "/home/agent"),
            ("PATH", "/usr/local/bin:/usr/bin:/bin"),
            ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
            ("GOOGLE_GEMINI_BASE_URL", ORIGIN),
            ("GEMINI_API_KEY", &capability),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into()
    );
}

#[test]
fn refuses_unqualified_harness_or_model_settings() {
    let capability = capability();
    let map = |harness: &HarnessSettings, model: &ModelSettings| {
        map(harness, model, paths(), true, route(&capability))
    };
    assert!(
        map(
            &HarnessSettings {
                harness: text("gemini"),
                ..harness()
            },
            &model()
        )
        .is_err()
    );
    assert!(
        map(
            &HarnessSettings {
                cli_version: text("1.5.24"),
                ..harness()
            },
            &model()
        )
        .is_err()
    );
    for invalid_model in [
        ModelSettings {
            provider: text("openai"),
            ..model()
        },
        ModelSettings {
            reasoning: text("medium"),
            ..model()
        },
        ModelSettings {
            spending_budget: Some(SpendingBudget {
                currency: text("USD"),
                basis: BudgetBasis::TaskCumulativeEstimatedCost,
                limit_microunits: 1,
            }),
            ..model()
        },
    ] {
        assert!(map(&harness(), &invalid_model).is_err());
    }
    for model_id in ["google/model", "--model other", "gém ini", "gemini:latest"] {
        assert!(
            map(
                &harness(),
                &ModelSettings {
                    model: text(model_id),
                    ..model()
                }
            )
            .is_err(),
            "{model_id}"
        );
    }
}

#[test]
fn requires_container_mode_and_declaration_without_native() {
    let capability = capability();
    let route = route(&capability);
    let mut harness = harness();
    assert!(map(&harness, &model(), paths(), false, route).is_err());
    harness.required_capabilities.push(Capability {
        id: text(NATIVE_CONFINEMENT_CAPABILITY),
        version: 1,
    });
    assert!(map(&harness, &model(), paths(), true, route).is_err());
    harness.required_capabilities.clear();
    assert!(map(&harness, &model(), paths(), true, route).is_err());
}

#[test]
fn refuses_relative_non_normalized_or_overlapping_paths() {
    let capability = capability();
    let refused =
        |paths| assert!(map(&harness(), &model(), paths, true, route(&capability)).is_err());
    for path in [
        "relative",
        "/a/../b",
        "/a/./b",
        "/a//b",
        "/a/b/",
        "/invalid\0path",
    ] {
        let path = Path::new(path);
        refused(AntigravityPaths {
            workspace: path,
            ..paths()
        });
        refused(AntigravityPaths {
            private_home: path,
            ..paths()
        });
        refused(AntigravityPaths {
            settings_dir: path,
            ..paths()
        });
    }
    for (home, workspace, settings) in [
        ("/workspace", "/workspace", "/settings"),
        ("/workspace/home", "/workspace", "/settings"),
        ("/home", "/home/workspace", "/settings"),
        ("/home", "/workspace", "/home/settings"),
        ("/settings/home", "/workspace", "/settings"),
        ("/home", "/workspace", "/workspace/settings"),
        ("/home", "/settings/workspace", "/settings"),
        ("/tmp/home", "/workspace", "/settings"),
    ] {
        refused(AntigravityPaths {
            private_home: Path::new(home),
            workspace: Path::new(workspace),
            settings_dir: Path::new(settings),
        });
    }
}

#[test]
fn only_accepts_the_gemini_proxy_origin_and_capability() {
    let capability = capability();
    let map = |route: AntigravityRoute<'_>| map(&harness(), &model(), paths(), true, route);
    for origin in [
        "http://localhost:4321",
        "http://192.0.2.10:4321",
        "http://127.1:4321",
        "https://127.0.0.1:4321",
        "http://127.0.0.1",
        "http://127.0.0.1:0",
        "http://127.0.0.1:65536",
        "http://127.0.0.1:4321/path",
        "http://127.0.0.1:4321?x=1",
        "http://127.0.0.1:4321#fragment",
        "http://user@127.0.0.1:4321",
    ] {
        assert!(
            map(AntigravityRoute {
                origin,
                ..route(&capability)
            })
            .is_err(),
            "{origin}"
        );
    }
    for invalid in [
        "fixture-provider-key".to_owned(),
        capability[..capability.len() - 1].to_owned(),
        format!("{capability}0"),
        capability.to_uppercase(),
        format!("{CAPABILITY_PREFIX}{}", "g".repeat(64)),
    ] {
        assert!(!is_capability(&invalid));
        assert!(
            map(AntigravityRoute {
                capability: &invalid,
                ..route(&capability)
            })
            .is_err()
        );
    }
}

#[test]
fn refuses_every_forbidden_environment_key_and_prefix() {
    let capability = capability();
    for entry in FORBIDDEN_ENVIRONMENT {
        let name = match entry.strip_suffix('*') {
            Some(prefix) => format!("{prefix}ENDPOINT"),
            None => entry.to_string(),
        };
        let route = AntigravityRoute {
            caller_environment: &[&name],
            ..route(&capability)
        };
        match map(&harness(), &model(), paths(), true, route) {
            Err(error) => assert_eq!(
                error.to_string(),
                format!("forbidden Antigravity environment variable {name}")
            ),
            Ok(_) => panic!("{name} accepted"),
        }
    }
}

#[test]
fn claude_opus_on_antigravity_resolves_to_google_and_keeps_its_launch_model() {
    let harness = harness();
    let catalog = aq_harness_catalog::catalog()
        .harness(harness.harness.as_str())
        .unwrap();
    let route = catalog
        .routes
        .iter()
        .find(|r| r.credential_kind == "antigravity_oauth_token")
        .unwrap();
    assert_eq!(catalog.name, "antigravity");
    assert_eq!(route.provider, "google");
    assert_eq!(
        route.transport,
        aq_harness_catalog::Transport::GoogleLoginEgress
    );
    let model = ModelSettings {
        provider: text(&route.provider),
        model: text("claude-opus-5-5-high"),
        ..model()
    };
    assert!(catalog.supports_model_on_route(
        harness.cli_version.as_str(),
        &route.provider,
        &route.credential_kind,
        model.model.as_str()
    ));
    let args = docker_local::arguments(&harness, &model, true).unwrap();
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--model", "claude-opus-5-5-high"])
    );
    assert_eq!(EXECUTABLE, "/opt/aq/harnesses/antigravity/agy");
    let wrong_provider = ModelSettings {
        provider: text("anthropic"),
        ..model
    };
    assert!(docker_local::arguments(&harness, &wrong_provider, true).is_err());
}
