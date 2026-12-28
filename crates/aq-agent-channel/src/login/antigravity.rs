//! The file-stored Antigravity consumer login, shared by delivery and C5b.
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer};
use zeroize::Zeroizing;

pub const HOME: &str = "/aq/home/antigravity";
pub const RELATIVE_FILE: &str = ".gemini/antigravity-cli/antigravity-oauth-token";
pub const FILE: &str = "/aq/home/antigravity/.gemini/antigravity-cli/antigravity-oauth-token";
pub const MAX_BYTES: usize = 65536;

pub fn is_login(material: &[u8]) -> bool {
    material.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{')
}

#[derive(Deserialize)]
pub struct Login {
    token: Token,
    auth_method: String,
    id_token_email: String,
}

#[derive(Deserialize)]
struct Token {
    #[serde(deserialize_with = "secret")]
    access_token: Zeroizing<String>,
    #[serde(deserialize_with = "secret")]
    refresh_token: Zeroizing<String>,
    token_type: String,
    expiry: DateTime<Utc>,
}

fn secret<'de, D: Deserializer<'de>>(de: D) -> Result<Zeroizing<String>, D::Error> {
    String::deserialize(de).map(Zeroizing::new)
}

impl Login {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_BYTES, "Antigravity login byte bound");
        let login: Self = serde_json::from_slice(bytes)
            .map_err(|_| anyhow::anyhow!("invalid Antigravity login JSON"))?;
        ensure!(
            login.auth_method == "consumer"
                && login.token.token_type == "Bearer"
                && !login.id_token_email.trim().is_empty()
                && login.tokens().iter().all(|token| !token.trim().is_empty()),
            "invalid Antigravity consumer login"
        );
        Ok(login)
    }

    pub fn email(&self) -> &str {
        &self.id_token_email
    }

    pub fn expiry(&self) -> DateTime<Utc> {
        self.token.expiry
    }

    pub fn tokens(&self) -> [&str; 2] {
        [&self.token.access_token, &self.token.refresh_token]
    }

    pub fn markers(&self) -> [&str; 3] {
        let [access, refresh] = self.tokens();
        [access, refresh, self.email()]
    }

    pub fn secrets(&self) -> Vec<Zeroizing<Vec<u8>>> {
        self.markers()
            .map(|token| Zeroizing::new(token.as_bytes().to_vec()))
            .into()
    }
}
