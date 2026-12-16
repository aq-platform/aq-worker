//! Authenticated node inventory for the desktop's explicitly configured Ollama endpoint.
//! Only the catalog route and the local tool-capable model names leave this node.
use anyhow::{Result, ensure};
use aq_opencode_mapper::{
    magnitude,
    ollama::{Endpoints, OllamaEndpoint, QUALIFICATION},
};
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

pub fn magnitude_qualification() -> ArtifactRef {
    const BODY: &[u8] =
        br#"{"harness":"opencode","provider":"magnitude","cli_version":"1.18.35","credentials":[]}"#;
    ArtifactRef {
        id: Text::new(magnitude::QUALIFICATION).unwrap(),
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
    endpoint: Option<Endpoints>,
) -> (Vec<ArtifactRef>, Option<Endpoints>) {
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
            .filter(|(name, _)| !matches!(name.as_str(), QUALIFICATION | magnitude::QUALIFICATION))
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
    pub async fn discover(endpoint: Option<Endpoints>) -> Self {
        let Some(endpoint) = endpoint else {
            return Self::default();
        };
        let mut routes = BTreeMap::from([(QUALIFICATION.into(), qualification())]);
        let mut local = Vec::new();
        if let Some(address) = endpoint.magnitude {
            if SocketAddrV4::from(address) == endpoint.ollama.into() {
                return Self {
                    routes,
                    models: local,
                };
            }
            routes.insert(magnitude::QUALIFICATION.into(), magnitude_qualification());
        }
        let (ollama, magnitude) = tokio::join!(
            bounded(models(endpoint.ollama)),
            bounded(magnitude_models(endpoint.magnitude))
        );
        local.extend(ollama);
        local.extend(magnitude);
        local.sort();
        local.truncate(128);
        Self {
            routes,
            models: local,
        }
    }
}

async fn bounded(f: impl Future<Output = Result<Vec<String>>>) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(3), f)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

#[derive(Deserialize)]
struct ModelList {
    data: Vec<MagnitudeModel>,
}
#[derive(Deserialize)]
struct MagnitudeModel {
    id: String,
    owned_by: Option<String>,
    #[serde(default)]
    supported_parameters: Vec<String>,
}
async fn magnitude_models(endpoint: Option<magnitude::Endpoint>) -> Result<Vec<String>> {
    let Some(endpoint) = endpoint else {
        return Ok(vec![]);
    };
    let url = format!(
        "http://{}/inference/v1/models",
        SocketAddrV4::from(endpoint)
    );
    let list: ModelList = json(client()?.get(url)).await?;
    let names: BTreeSet<_> = list
        .data
        .into_iter()
        .filter(|m| {
            m.owned_by.as_deref() == Some("magnitude")
                && magnitude::valid_model(&m.id)
                && ["tools", "tool_choice"]
                    .iter()
                    .all(|p| m.supported_parameters.iter().any(|s| s == p))
        })
        .map(|m| format!("{}{}", magnitude::PREFIX, m.id))
        .collect();
    Ok(names.into_iter().take(128).collect())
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
        "OpenCode local inventory unavailable"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 512 * 1024,
            "OpenCode local inventory too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

async fn models(endpoint: OllamaEndpoint) -> Result<Vec<String>> {
    let base = format!("http://{}/api", SocketAddrV4::from(endpoint));
    let client = client()?;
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
                && matches!(magnitude::selected(n), Ok(None))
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
        let endpoint = Endpoints {
            ollama: endpoint,
            magnitude: None,
        };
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

#[cfg(test)]
mod magnitude_tests {
    use super::*;
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use serde_json::json;

    #[tokio::test]
    async fn independent_routes_reject_spoofed_reserved_models_and_keep_the_other_route_live() {
        let ollama = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let magnitude = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoints = Endpoints {
            ollama: serde_json::from_value(json!(ollama.local_addr().unwrap())).unwrap(),
            magnitude: Some(
                serde_json::from_value(json!(magnitude.local_addr().unwrap())).unwrap(),
            ),
        };
        let tags = || async {
            Json(json!({"models":[
                {"name":"qwen3.8:27b-96k"},
                {"name":"hf:magnitudedev/spoof"},
                {"name":"magnitude/hf:magnitudedev/spoof"},
                {"name":"ollama/OLLAMA/Magnitude/hf:magnitudedev/spoof"}
            ]}))
        };
        let show = || async { Json(json!({"capabilities":["completion","tools"]})) };
        let app = Router::new()
            .route("/api/tags", get(tags))
            .route("/api/show", post(show));
        let primary = tokio::spawn(async move { axum::serve(ollama, app).await.unwrap() });
        let models = || async {
            let mut valid = json!({"id":"hf:magnitudedev/Qwen4/model.gguf","owned_by":"magnitude","supported_parameters":["tools","tool_choice"]});
            let mut rows = vec![valid.clone(), valid.clone()];
            for id in [
                "local:qwen",
                "hf:other/remote",
                "hf:magnitudedev/..",
                "hf:magnitudedev/no space",
            ] {
                valid["id"] = json!(id);
                rows.push(valid.clone());
            }
            valid["id"] = json!("hf:magnitudedev/spoof");
            valid["owned_by"] = json!("ollama");
            rows.push(valid.clone());
            valid["owned_by"] = json!("magnitude");
            valid["supported_parameters"] = json!(["tools"]);
            rows.push(valid);
            Json(json!({"data":rows}))
        };
        let app = Router::new().route("/inference/v1/models", get(models));
        let secondary = tokio::spawn(async move { axum::serve(magnitude, app).await.unwrap() });
        let both = Inventory::discover(Some(endpoints)).await;
        assert_eq!(both.routes.len(), 2);
        assert_eq!(
            both.routes[magnitude::QUALIFICATION].digest.as_str(),
            "d87784a375bcfa1b250dd508ef2ea994e7c0d5330e684de8ebeee75693cabc48"
        );
        let qwen = "magnitude/hf:magnitudedev/Qwen4/model.gguf";
        assert_eq!(both.models, [qwen, "qwen3.8:27b-96k"]);
        let pins = profile(&[], &both.routes, true, Some(endpoints));
        assert!(pins.0.is_empty());
        assert!(pins.1.is_some());
        let legacy = Inventory::discover(Some(Endpoints {
            magnitude: None,
            ..endpoints
        }))
        .await;
        assert_eq!(legacy.routes.len(), 1);
        assert_eq!(legacy.models, ["qwen3.8:27b-96k"]);
        primary.abort();
        let _ = primary.await;
        let secondary_only = Inventory::discover(Some(endpoints)).await;
        assert_eq!(secondary_only.models, [qwen]);
        secondary.abort();
        let _ = secondary.await;
        let down = Inventory::discover(Some(endpoints)).await;
        assert!(down.models.is_empty());
        assert_eq!(down.routes, both.routes);
    }
}
