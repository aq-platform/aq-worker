use super::*;
use crate::docker_local::{
    OpenCodeDockerHost, OpenCodeDockerSettings, launch_recipe, manifest_route, validate_material,
};
use aq_session_protocol::{
    ArtifactRef, CONTAINER_CONFINEMENT_CAPABILITY, Capability, Digest, HarnessSettings,
    ModelSettings, Text,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

fn endpoint(text: &str) -> Result<OllamaEndpoint> {
    Ok(serde_json::from_value(serde_json::json!(text))?)
}

fn settings(provider: &str) -> (HarnessSettings, ModelSettings) {
    let artifact = ArtifactRef {
        id: Text::new("fixture").unwrap(),
        version: Text::new("1").unwrap(),
        digest: Digest::of(b"fixture"),
    };
    let harness = HarnessSettings {
        harness: Text::new("opencode").unwrap(),
        cli_version: Text::new(crate::OPENCODE_CLI_VERSION).unwrap(),
        adapter: artifact.clone(),
        environment: artifact,
        required_capabilities: vec![Capability {
            id: Text::new(CONTAINER_CONFINEMENT_CAPABILITY).unwrap(),
            version: 1,
        }],
    };
    let model = ModelSettings {
        provider: Text::new(provider).unwrap(),
        model: Text::new("qwen3.5:9b").unwrap(),
        reasoning: Text::new("default").unwrap(),
        max_output_tokens: 4096,
        spending_budget: None,
    };
    (harness, model)
}

#[test]
fn endpoint_origin_is_loopback_or_link_local_with_a_port() {
    for good in ["127.0.0.1:11434", "127.0.0.2:8080", "169.254.1.2:11434"] {
        let parsed = endpoint(good).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), good, "round trip");
    }
    for bad in [
        "192.168.1.5:11434",
        "10.0.0.1:11434",
        "0.0.0.0:11434",
        "8.8.8.8:11434",
        "127.0.0.1:0",
        "localhost:11434",
        "[::1]:11434",
        "127.0.0.1",
    ] {
        assert!(endpoint(bad).is_err(), "{bad}");
    }
    // The in-sandbox route itself satisfies the mapper's origin rule.
    let (harness, model) = settings(PROVIDER);
    crate::validate_settings(&harness, &model, true, SANDBOX_ROUTE).unwrap();
}

fn host(ollama: Option<&str>, subscription: bool) -> OpenCodeDockerHost {
    OpenCodeDockerHost {
        executable: "/opt/aq/bin/opencode".into(),
        ollama: ollama.map(|e| endpoint(e).unwrap()),
        subscription,
    }
}

#[test]
fn route_follows_the_provider_and_the_node_enabled_routes_only() {
    let desktop = host(Some("127.0.0.1:11434"), false);
    let expected = endpoint("127.0.0.1:11434").unwrap();
    assert_eq!(desktop.route("ollama").unwrap(), Some(expected));
    let refused = desktop.route("openai").unwrap_err().to_string();
    assert!(
        refused.contains("openai (ChatGPT subscription) is not enabled"),
        "{refused}"
    );

    let laptop = host(None, false);
    let refused = laptop.route("ollama").unwrap_err().to_string();
    assert!(refused.contains("names no Ollama endpoint"), "{refused}");
    assert!(laptop.route("openai").is_err());

    let subscription = host(None, true);
    assert_eq!(subscription.route("openai").unwrap(), None);
    assert!(subscription.route("ollama").is_err());
    let both = host(Some("169.254.1.2:11434"), true);
    assert!(both.route("ollama").unwrap().is_some() && both.route("openai").unwrap().is_none());
    for other in ["anthropic", "Ollama", ""] {
        assert!(both.route(other).is_err(), "{other}");
    }
}

#[test]
fn settings_enable_routes_explicitly_and_subscription_is_off_by_default() {
    let artifact = serde_json::json!({"id": "a", "version": "1", "digest": Digest::of(b"a")});
    let base = serde_json::json!({
        "adapter": artifact, "environment": artifact,
        "composite_definition": "/etc/aq/opencode.json", "executable": "/opt/aq/bin/opencode",
    });
    let parse = |extra: serde_json::Value| {
        let mut value = base.clone();
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value::<OpenCodeDockerSettings>(value)
    };
    let ollama = parse(serde_json::json!({"ollama": "127.0.0.1:11434"})).unwrap();
    let profile = ollama.host().unwrap();
    assert!(!profile.subscription && profile.ollama.is_some());
    assert!(
        parse(serde_json::json!({})).unwrap().host().is_err(),
        "no route"
    );
    assert!(parse(serde_json::json!({"ollama": "192.168.1.5:11434"})).is_err());
    assert!(parse(serde_json::json!({"ollama": "http://127.0.0.1:11434"})).is_err());
    // The host profile digest input omits disabled routes.
    let plain = serde_json::to_value(host(None, false)).unwrap();
    assert_eq!(
        plain,
        serde_json::json!({"executable": "/opt/aq/bin/opencode"})
    );
}

#[test]
fn manifest_route_refuses_credentials_on_ollama() {
    let (_, model) = settings(PROVIDER);
    assert_eq!(manifest_route(&model, 0).unwrap(), SANDBOX_ROUTE);
    assert!(manifest_route(&model, 1).is_err());
    let (_, model) = settings("openai");
    assert_eq!(
        manifest_route(&model, 1).unwrap(),
        OpenCodeRoute::Subscription
    );
}

#[test]
fn ollama_recipe_takes_no_login_and_points_at_the_sandbox_loopback() {
    let (harness, model) = settings(PROVIDER);
    let exe = Path::new("/opt/aq/bin/opencode");
    let (recipe, material) = launch_recipe(vec![], &harness, &model, true, exe, true).unwrap();
    assert_eq!(material.as_slice(), MATERIAL);
    validate_material(&material, true).unwrap();
    assert!(validate_material(&material, false).is_err());
    assert!(validate_material(b"{\"openai\":{}}", true).is_err());
    let config: serde_json::Value = serde_json::from_slice(&recipe.config_json).unwrap();
    assert_eq!(config["enabled_providers"], serde_json::json!(["ollama"]));
    assert_eq!(
        config["provider"]["ollama"]["options"]["baseURL"],
        "http://127.0.0.1:11434/v1"
    );
    assert_eq!(recipe.arguments.last().unwrap(), "ollama/qwen3.5:9b");
    assert_eq!(recipe.working_directory, Path::new("/aq/work"));
    assert!(config.get("provider").unwrap().get("openai").is_none());

    let login = Zeroizing::new(b"{\"openai\":{}}".to_vec());
    let refused = launch_recipe(vec![login], &harness, &model, true, exe, true);
    assert!(
        refused
            .err()
            .unwrap()
            .to_string()
            .contains("no login material")
    );
    assert!(launch_recipe(vec![], &harness, &model, false, exe, true).is_err());
    // An `openai` offer never runs on the Ollama route, nor `ollama` on the subscription one.
    let (_, openai) = settings("openai");
    assert!(launch_recipe(vec![], &harness, &openai, true, exe, true).is_err());
    assert!(launch_recipe(vec![], &harness, &model, true, exe, false).is_err());
}

#[test]
fn bridge_fronts_the_runner_only_on_the_ollama_route() {
    assert_eq!(with_bridge("echo run", false), "echo run");
    let script = with_bridge("echo run", true);
    assert!(script.ends_with("\necho run"), "{script}");
    assert!(script.contains("/aq/home/opencode/events/ollama.sock"));
    assert!(script.contains(".listen(11434,\"127.0.0.1\""));
    let syntax = std::process::Command::new("bash")
        .args(["-n", "-c", &script])
        .status()
        .unwrap();
    assert!(syntax.success());
}

#[tokio::test]
async fn node_relay_connects_the_socket_to_the_endpoint_only() {
    use std::os::unix::fs::DirBuilderExt;
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let std::net::SocketAddr::V4(addr) = upstream.local_addr().unwrap() else {
        unreachable!()
    };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("transcript");
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let mount = (dir.clone(), transcript_dir());
    let endpoint = OllamaEndpoint::try_from(addr).unwrap();
    assert!(NodeRelay::start(Some(&(dir.clone(), "/aq/events".into())), endpoint).is_err());
    assert!(NodeRelay::start(None, endpoint).is_err());
    let _relay = NodeRelay::start(Some(&mount), endpoint).unwrap();
    let mode = std::fs::metadata(dir.join(SOCKET))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    let mut client = tokio::net::UnixStream::connect(dir.join(SOCKET))
        .await
        .unwrap();
    client.write_all(b"GET /v1/models").await.unwrap();
    let (mut served, _) = upstream.accept().await.unwrap();
    let mut request = [0u8; 14];
    served.read_exact(&mut request).await.unwrap();
    assert_eq!(&request, b"GET /v1/models");
    served.write_all(b"ok").await.unwrap();
    let mut reply = [0u8; 2];
    client.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"ok");

    let open = tempfile::tempdir().unwrap();
    let shared = (open.path().to_owned(), transcript_dir());
    std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        NodeRelay::start(Some(&shared), endpoint).is_err(),
        "not owner-only"
    );
}
