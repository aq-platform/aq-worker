//! Authenticated node inventory for the desktop's explicitly configured Ollama endpoint.
//! Only the catalog route and the local tool-capable model names leave this node.
use anyhow::{Result, ensure};
use aq_opencode_mapper::ollama::{OllamaEndpoint, QUALIFICATION};
use aq_session_protocol::{ArtifactRef, Digest, Text};
use reqwest::Client;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddrV4,
    time::Duration,
};
use tokio::task::JoinSet;

/// Public reference defined in aq-server's aq-selection harness catalog.
pub fn qualification() -> ArtifactRef {
    const BODY: &[u8] =
        br#"{"harness":"opencode","provider":"ollama","cli_version":"1.18.35","credentials":[]}"#;
    ArtifactRef {
        id: Text::new(QUALIFICATION).unwrap(),
        version: Text::new("1").unwrap(),
        digest: Digest::of(BODY),
    }
}

/// CLI qualifications occupy the original flat list. The Ollama marker
/// qualifies transport only. Never advertise an unresolvable OpenCode bundle
/// without its route, as the scheduler would mistake it for an OpenAI route.
pub fn profile(
    base: &[ArtifactRef],
    pins: &BTreeMap<String, ArtifactRef>,
    resolved: bool,
    endpoint: Option<OllamaEndpoint>,
) -> (Vec<ArtifactRef>, Option<OllamaEndpoint>) {
    let mut harnesses = base.to_vec();
    if !resolved {
        if endpoint.is_some() {
            harnesses.retain(|item| {
                item.id.as_str() != "aq.provider-record-harness-qualification/opencode"
            });
        }
        return (harnesses, None);
    }
    harnesses.extend(
        pins.iter()
            .filter(|(name, _)| name.as_str() != QUALIFICATION)
            .map(|(_, pin)| pin.clone()),
    );
    (harnesses, endpoint)
}

#[derive(Default)]
pub struct Inventory {
    pub routes: BTreeMap<String, ArtifactRef>,
    pub models: Vec<String>,
}

impl Inventory {
    /// Keep the local-only route even if the endpoint is down. An empty model
    /// list blocks Ollama placement without allowing OpenAI as a fallback.
    pub async fn discover(endpoint: Option<OllamaEndpoint>) -> Self {
        let Some(endpoint) = endpoint else {
            return Self::default();
        };
        let models = tokio::time::timeout(Duration::from_secs(3), models(endpoint)).await;
        Self {
            routes: BTreeMap::from([(QUALIFICATION.into(), qualification())]),
            models: models.ok().and_then(Result::ok).unwrap_or_default(),
        }
    }
}

#[derive(Deserialize)]
struct Tags {
    models: Vec<Model>,
}
#[derive(Deserialize)]
struct Model {
    name: String,
    remote_model: Option<String>,
    remote_host: Option<String>,
}

#[derive(Deserialize)]
struct Details {
    capabilities: Vec<String>,
    remote_model: Option<String>,
    remote_host: Option<String>,
}

async fn json<T: serde::de::DeserializeOwned>(request: reqwest::RequestBuilder) -> Result<T> {
    let mut response = request.send().await?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "Ollama inventory unavailable"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 512 * 1024,
            "Ollama inventory too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn models(endpoint: OllamaEndpoint) -> Result<Vec<String>> {
    let base = format!("http://{}/api", SocketAddrV4::from(endpoint));
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let tags: Tags = json(client.get(format!("{base}/tags"))).await?;
    let names: BTreeSet<_> = tags
        .models
        .into_iter()
        .filter(|m| {
            let n = &m.name;
            m.remote_host.is_none()
                && m.remote_model.is_none()
                && !n.is_empty()
                && n.len() <= 256
                && !n.chars().any(char::is_control)
        })
        .map(|m| m.name)
        .collect();
    let mut found = Vec::new();
    let mut work = JoinSet::new();
    let mut names = names.into_iter().take(128);
    loop {
        for name in names.by_ref().take(4 - work.len()) {
            let query = client
                .post(format!("{base}/show"))
                .json(&serde_json::json!({"model":name}));
            work.spawn(async move {
                let info: Details = json(query).await.ok()?;
                let has = |cap| info.capabilities.iter().any(|c| c == cap);
                (info.remote_model.is_none()
                    && info.remote_host.is_none()
                    && has("completion")
                    && has("tools"))
                .then_some(name)
            });
        }
        let Some(next) = work.join_next().await else {
            break;
        };
        if let Ok(Some(name)) = next {
            found.push(name);
        }
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use serde_json::{Value, json};
    #[tokio::test]
    async fn checks_live_models_filters_tools_and_keeps_ollama_only_on_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            serde_json::from_value(json!(listener.local_addr().unwrap().to_string())).unwrap();
        let tags = || async {
            Json(
                json!({"models":[{"name":"local:9b"},{"name":"local:9b"},{"name":"tools:embed"},{"name":"chat:3b"},{"name":"cloud","remote_host":"remote"},{"name":"remote"},{"name":"bad\nname"}]}),
            )
        };
        let show = |Json(model): Json<Value>| async move {
            Json(match model["model"].as_str().unwrap() {
                "tools:embed" => json!({"capabilities":["embedding","tools"]}),
                "chat:3b" => json!({"capabilities":["completion"]}),
                "remote" => json!({"capabilities":["completion","tools"],"remote_model":"remote"}),
                _ => json!({"capabilities":["completion","tools"]}),
            })
        };
        let app = Router::new()
            .route("/api/tags", get(tags))
            .route("/api/show", post(show));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let report = Inventory::discover(Some(endpoint)).await;
        assert_eq!(report.models, ["local:9b"]);
        assert_eq!(
            report.routes[QUALIFICATION].digest.as_str(),
            "9f02f0a084d0156dd3b8d112152a38be3ec75c9d9bf0d7962c8dbb15726f0f1c"
        );
        task.abort();
        let _ = task.await;
        let down = Inventory::discover(Some(endpoint)).await;
        assert_eq!(down.routes, report.routes);
        assert!(down.models.is_empty());
        assert!(Inventory::discover(None).await.routes.is_empty());
    }
}
