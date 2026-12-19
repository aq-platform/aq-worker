//! Never expose Magnitude's management API to the sandbox. Keep the original
//! stream backpressure and cancel connections when the attempt drops its relay.
use super::*;
use http_body_util::{BodyExt, Limited};
use hyper::{
    Method, Request, Response, StatusCode, body::Incoming, server::conn::http1, service::service_fn,
};
use hyper_util::rt::TokioIo;
use reqwest::{Body, Client};
use std::{convert::Infallible, sync::Arc, time::Duration};

pub(crate) const PATH: &str = "/inference/v1/chat/completions";
const MAX_REQUEST: usize = 8 * 1024 * 1024;

pub(crate) struct Relay {
    client: Client,
    url: String,
    model: String,
}
impl Relay {
    pub(crate) fn new(endpoint: Endpoint, model: String) -> Result<Arc<Self>> {
        ensure!(valid_model(&model), "invalid Magnitude relay model");
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        Ok(Arc::new(Self {
            client,
            url: format!("http://{}{PATH}", endpoint.0),
            model,
        }))
    }

    pub(crate) async fn serve(self: Arc<Self>, client: tokio::net::UnixStream) {
        let service = service_fn(move |request| {
            let relay = self.clone();
            async move {
                let response = relay.forward(request).await.unwrap_or_else(|status| {
                    let mut response = Response::new(Body::default());
                    *response.status_mut() = status;
                    response
                });
                Ok::<_, Infallible>(response)
            }
        });
        let _ = http1::Builder::new()
            .serve_connection(TokioIo::new(client), service)
            .await;
    }

    async fn forward(&self, request: Request<Incoming>) -> Result<Response<Body>, StatusCode> {
        if request.method() != Method::POST || request.uri() != PATH {
            return Err(StatusCode::FORBIDDEN);
        }
        let raw = Limited::new(request.into_body(), MAX_REQUEST)
            .collect()
            .await
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?
            .to_bytes();
        // The derived parser rejects duplicate model keys. Preserve all original
        // tool parameters and message bytes. Never forward sandbox headers.
        #[derive(Deserialize)]
        struct Completion {
            model: String,
        }
        let input: Completion =
            serde_json::from_slice(&raw).map_err(|_| StatusCode::BAD_REQUEST)?;
        if input.model != self.model {
            return Err(StatusCode::FORBIDDEN);
        }
        let response = self
            .client
            .post(&self.url)
            .header("content-type", "application/json")
            .body(raw)
            .send()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        if response.status().is_redirection() {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let mut out = Response::builder().status(response.status());
        if let Some(content_type) = response.headers().get("content-type") {
            out = out.header("content-type", content_type);
        }
        out.body(response.into())
            .map_err(|_| StatusCode::BAD_GATEWAY)
    }
}
