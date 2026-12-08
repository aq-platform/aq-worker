//! File-backed entry point for the local runner's Gemini API proxy.
use super::private::RunnerFiles;
use anyhow::Result;
use aq_antigravity_mapper::gemini_proxy;
use reqwest::Url;
use std::path::Path;

pub use gemini_proxy::GEMINI_UPSTREAM;

pub struct GeminiApiProxy(gemini_proxy::GeminiApiProxy);

impl GeminiApiProxy {
    pub async fn start(key_file: &Path) -> Result<Self> {
        Self::start_at(Url::parse(GEMINI_UPSTREAM)?, key_file).await
    }

    async fn start_at(origin: Url, key_file: &Path) -> Result<Self> {
        let key = gemini_proxy::parse_key(&RunnerFiles::read_secret(key_file)?)?;
        Ok(Self(gemini_proxy::GeminiApiProxy::tcp(origin, key).await?))
    }

    #[cfg(any(test, feature = "test-support", feature = "backend-conformance"))]
    pub async fn development_loopback(upstream: &str, key_file: &Path) -> Result<Self> {
        let url = Url::parse(upstream)?;
        anyhow::ensure!(
            url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some(),
            "fixture requires numeric loopback"
        );
        Self::start_at(url, key_file).await
    }

    pub async fn stop(self) -> Result<()> {
        self.0.stop().await
    }
}

impl std::ops::Deref for GeminiApiProxy {
    type Target = gemini_proxy::GeminiApiProxy;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
mod tests;
