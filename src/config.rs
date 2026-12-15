use std::fmt;
use std::path::PathBuf;

use thiserror::Error;

use crate::auth::{TokenPolicy, TokenRegistry};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("missing required environment variable: {0}")]
    MissingEnv(&'static str),
    #[error("invalid configuration value for {0}: {1}")]
    InvalidValue(&'static str, String),
    #[error("failed to read token registry file: {0}")]
    TokenFileRead(#[from] std::io::Error),
    #[error("invalid token registry JSON: {0}")]
    TokenJson(#[from] serde_json::Error),
    #[error("token registry validation failed: {0}")]
    TokenValidation(String),
}

#[derive(Clone)]
pub struct R2Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
}

impl fmt::Debug for R2Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("R2Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key_id", &"[REDACTED]")
            .field("secret_access_key", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone)]
pub struct AppConfig {
    pub bind_addr: String,
    pub duckdb_bin: String,
    pub cache_db_path: PathBuf,
    pub max_body_bytes: usize,
    pub query_timeout_ms: u64,
    pub max_query_rows: usize,
    pub r2: R2Config,
    pub tokens: TokenRegistry,
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("bind_addr", &self.bind_addr)
            .field("duckdb_bin", &self.duckdb_bin)
            .field("cache_db_path", &self.cache_db_path)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("query_timeout_ms", &self.query_timeout_ms)
            .field("max_query_rows", &self.max_query_rows)
            .field("r2", &self.r2)
            .field("token_count", &self.tokens.len())
            .finish()
    }
}

impl AppConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        let bind_addr =
            std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
        let duckdb_bin = std::env::var("DUCKDB_BIN").unwrap_or_else(|_| "duckdb".to_string());
        let cache_db_path = PathBuf::from(
            std::env::var("CACHE_DB_PATH")
                .unwrap_or_else(|_| "/tmp/memory-gateway/cache.duckdb".to_string()),
        );

        let max_body_bytes = parse_env_usize("MAX_BODY_BYTES", 2 * 1024 * 1024)?;
        let query_timeout_ms = parse_env_u64("QUERY_TIMEOUT_MS", 5_000)?;
        let max_query_rows = parse_env_usize("MAX_QUERY_ROWS", 200)?.clamp(1, 1_000);

        let endpoint = required_env("R2_ENDPOINT")?;
        if !(endpoint.starts_with("https://") || endpoint.starts_with("http://127.0.0.1:") || endpoint.starts_with("http://localhost:")) {
            return Err(ConfigError::InvalidValue(
                "R2_ENDPOINT",
                "must use https:// (or http://127.0.0.1 / localhost for local tests)".to_string(),
            ));
        }

        let bucket = required_env("R2_BUCKET")?;
        let region = std::env::var("R2_REGION").unwrap_or_else(|_| "auto".to_string());
        let access_key_id = required_env("R2_ACCESS_KEY_ID")?;
        let secret_access_key = required_env("R2_SECRET_ACCESS_KEY")?;

        let raw_tokens = if let Ok(path) = std::env::var("MEMORY_TOKENS_FILE") {
            std::fs::read_to_string(path)?
        } else {
            required_env("MEMORY_TOKENS_JSON")?
        };
        let policies: Vec<TokenPolicy> = serde_json::from_str(&raw_tokens)?;
        let tokens = TokenRegistry::from_policies(policies)
            .map_err(|e| ConfigError::TokenValidation(e.to_string()))?;

        Ok(Self {
            bind_addr,
            duckdb_bin,
            cache_db_path,
            max_body_bytes,
            query_timeout_ms,
            max_query_rows,
            r2: R2Config {
                endpoint: endpoint.trim_end_matches('/').to_string(),
                bucket,
                region,
                access_key_id,
                secret_access_key,
            },
            tokens,
        })
    }
}

fn required_env(key: &'static str) -> Result<String, ConfigError> {
    let val = std::env::var(key).map_err(|_| ConfigError::MissingEnv(key))?;
    if val.trim().is_empty() {
        return Err(ConfigError::MissingEnv(key));
    }
    Ok(val)
}

fn parse_env_usize(key: &'static str, default: usize) -> Result<usize, ConfigError> {
    match std::env::var(key) {
        Ok(v) => v
            .parse::<usize>()
            .map_err(|_| ConfigError::InvalidValue(key, "must be a positive integer".to_string())),
        Err(_) => Ok(default),
    }
}

fn parse_env_u64(key: &'static str, default: u64) -> Result<u64, ConfigError> {
    match std::env::var(key) {
        Ok(v) => v
            .parse::<u64>()
            .map_err(|_| ConfigError::InvalidValue(key, "must be a positive integer".to_string())),
        Err(_) => Ok(default),
    }
}
