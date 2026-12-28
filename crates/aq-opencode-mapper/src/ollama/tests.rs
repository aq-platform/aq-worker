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
        magnitude: None,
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

const RAW: &str =
    "hf:magnitudedev/Qwen4-35B-A3B-GGUF/NVFP4/Qwen4-35B-A3B-NVFP4-00001-of-00002.gguf";

#[test]
fn magnitude_uses_one_private_provider_and_never_falls_back() {
    let (harness, mut model) = settings(PROVIDER);
    let wire = format!("magnitude/{RAW}");
    model.model = Text::new(wire.clone()).unwrap();
    let mut desktop = host(Some("127.0.0.1:11434"), true);
    assert!(desktop.launch(vec![], &harness, &model, true).is_err());
    for bad in [
        "169.254.1.2:10100",
        "10.0.0.1:10100",
        "127.0.0.1:0",
        "localhost:10100",
    ] {
        assert!(serde_json::from_value::<magnitude::Endpoint>(serde_json::json!(bad)).is_err());
    }
    desktop.magnitude = Some(serde_json::from_str(r#""127.0.0.1:11434""#).unwrap());
    assert!(desktop.launch(vec![], &harness, &model, true).is_err());
    desktop.magnitude = Some(serde_json::from_str(r#""127.0.0.1:10100""#).unwrap());
    let (recipe, login, target) = desktop.launch(vec![], &harness, &model, true).unwrap();
    assert_eq!(recipe.arguments.last(), Some(&wire));
    assert_eq!(login.as_slice(), MATERIAL);
    let config: serde_json::Value = serde_json::from_slice(&recipe.config_json).unwrap();
    assert_eq!(config["model"], wire);
    assert_eq!(config["small_model"], wire);
    assert_eq!(
        config["enabled_providers"],
        serde_json::json!(["magnitude"])
    );
    let providers = config["provider"].as_object().unwrap();
    assert_eq!(providers.len(), 1);
    let p = &providers["magnitude"];
    assert_eq!(
        p["options"]["baseURL"],
        "http://127.0.0.1:11434/inference/v1"
    );
    assert_eq!(p["options"]["headerTimeout"], 1_800_000);
    assert_eq!(p["options"]["chunkTimeout"], 1_800_000);
    assert_eq!(p["options"]["timeout"], false);
    assert_eq!(p["models"][RAW]["limit"]["context"], 65536);
    let bytes = serde_json::to_vec(&target).unwrap();
    let actual = serde_json::from_slice::<Target>(&bytes).unwrap();
    assert!(
        matches!(actual, Target::Magnitude{endpoint,model} if Some(endpoint)==desktop.magnitude && model==RAW)
    );
    assert!(
        desktop
            .launch(vec![Zeroizing::new(vec![0])], &harness, &model, true)
            .is_err()
    );
    assert!(manifest_route(&model, 1).is_err());
    for bad in [
        RAW,
        "magnitude/foo",
        "magnitude/hf:magnitudedev/../a",
        "magnitude/hf:magnitudedev/a//b",
        "ollama/ollama/Magnitude/hf:magnitudedev/test",
        "OLLAMA/hf:magnitudedev/abc",
        "MAGNITUDE/foo",
    ] {
        model.model = Text::new(bad).unwrap();
        assert!(
            desktop.launch(vec![], &harness, &model, true).is_err(),
            "{bad}"
        );
    }
    model.model = Text::new("qwen3.8:27b-96k").unwrap();
    let (recipe, _, target) = desktop.launch(vec![], &harness, &model, true).unwrap();
    let ollama: serde_json::Value = serde_json::from_slice(&recipe.config_json).unwrap();
    let options = &ollama["provider"]["ollama"]["options"];
    assert_eq!(options["headerTimeout"], 1_800_000);
    assert_eq!(options["timeout"], false);
    assert_eq!(options["chunkTimeout"], 1_800_000);
    assert_eq!(recipe.arguments.last().unwrap(), "ollama/qwen3.8:27b-96k");
    assert_eq!(serde_json::to_value(target).unwrap(), "127.0.0.1:11434");
}

#[tokio::test]
async fn magnitude_relay_forwards_only_selected_chat_and_no_ambient_headers() {
    use http_body_util::BodyExt;
    use hyper::{Request, Response, body::Incoming, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mount = (root.path().to_owned(), transcript_dir());
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint =
        serde_json::from_value(serde_json::json!(upstream.local_addr().unwrap())).unwrap();
    let (observed, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        loop {
            let (peer, _) = upstream.accept().await.unwrap();
            let observed = observed.clone();
            tokio::spawn(async move {
                let serve = service_fn(move |request: Request<Incoming>| {
                    let observed = observed.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let bytes = body.collect().await.unwrap().to_bytes();
                        let redirect = bytes.windows(8).any(|s| s == b"redirect");
                        observed.send((parts, bytes)).unwrap();
                        let result = if redirect {
                            Response::builder()
                                .status(307)
                                .header("location", "/admin")
                                .body("redirect".to_owned())
                        } else {
                            Response::builder()
                                .header("content-type", "text/event-stream")
                                .header("set-cookie", "fixture")
                                .body("data: [DONE]\n\n".to_owned())
                        };
                        Ok::<_, std::convert::Infallible>(result.unwrap())
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(peer), serve)
                    .await;
            });
        }
    });
    let _relay = NodeRelay::start(
        Some(&mount),
        Target::Magnitude {
            endpoint,
            model: RAW.into(),
        },
    )
    .unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .unix_socket(root.path().join(SOCKET))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let url = format!("http://localhost{}", magnitude::relay::PATH);
    let payload = serde_json::json!({"model":RAW,"stream":true,"messages":[]}).to_string();
    let post = |url: &str, body: String| {
        client
            .post(url)
            .header("authorization", "fixture")
            .body(body)
            .send()
    };
    assert_eq!(client.get(&url).send().await.unwrap().status(), 403);
    for path in [
        "/admin",
        "/inference/v1/models",
        "/inference/v1/chat/completions?bad=1",
    ] {
        assert_eq!(
            post(&format!("http://localhost{path}"), payload.clone())
                .await
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(
        post(&url, r#"{"model":"other"}"#.into())
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        post(&url, format!(r#"{{"model":"{RAW}","model":"other"}}"#))
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(requests.try_recv().is_err());
    let response = post(&url, payload.clone()).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert!(!response.headers().contains_key("set-cookie"));
    assert_eq!(response.text().await.unwrap(), "data: [DONE]\n\n");
    let (parts, raw) = requests.recv().await.unwrap();
    assert_eq!(parts.uri, magnitude::relay::PATH);
    assert!(!parts.headers.contains_key("authorization"));
    assert_eq!(raw, payload);
    let redirect = serde_json::json!({"model":RAW,"messages":["redirect"]}).to_string();
    assert_eq!(post(&url, redirect).await.unwrap().status(), 502);
    assert!(requests.try_recv().is_ok());
    assert!(requests.try_recv().is_err());
    task.abort();
}
