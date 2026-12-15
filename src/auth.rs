use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;

use crate::models::validate_project_id;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Permission {
    #[serde(rename = "events:write")]
    EventsWrite,
    #[serde(rename = "notes:write")]
    NotesWrite,
    #[serde(rename = "search:read")]
    SearchRead,
    #[serde(rename = "query:read")]
    QueryRead,
    #[serde(rename = "sessions:read")]
    SessionsRead,
    #[serde(rename = "sync:admin")]
    SyncAdmin,
}

#[derive(Clone, Deserialize)]
pub struct TokenPolicy {
    pub id: String,
    pub token_sha256: String,
    pub permissions: Vec<Permission>,
    pub allowed_projects: Vec<String>,
}

impl fmt::Debug for TokenPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenPolicy")
            .field("id", &self.id)
            .field("token_sha256", &"[REDACTED]")
            .field("permissions", &self.permissions)
            .field("allowed_projects", &self.allowed_projects)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct Principal {
    pub id: String,
    permissions: HashSet<Permission>,
    allowed_projects: Vec<String>,
    all_projects: bool,
}

impl Principal {
    pub fn has_permission(&self, perm: Permission) -> bool {
        self.permissions.contains(&perm)
    }

    pub fn allows_all_projects(&self) -> bool {
        self.all_projects
    }

    pub fn allows_project(&self, project_id: &str) -> bool {
        if self.all_projects {
            return true;
        }
        self.allowed_projects.iter().any(|p| p == project_id)
    }

    pub fn allowed_projects(&self) -> &[String] {
        &self.allowed_projects
    }
}

#[derive(Clone)]
struct CompiledToken {
    digest: [u8; 32],
    principal: Principal,
}

#[derive(Clone)]
pub struct TokenRegistry {
    entries: Vec<CompiledToken>,
}

impl fmt::Debug for TokenRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenRegistry")
            .field("count", &self.entries.len())
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum AuthConfigError {
    #[error("token registry must contain at least one token policy")]
    EmptyRegistry,
    #[error("token policy has empty id")]
    EmptyId,
    #[error("duplicate token policy id: {0}")]
    DuplicateId(String),
    #[error("token policy '{0}' must specify a 64-character lowercase hex SHA-256 hash")]
    InvalidHash(String),
    #[error("token policy '{0}' must specify at least one permission")]
    EmptyPermissions(String),
    #[error("token policy '{0}' must specify at least one allowed project (or '*')")]
    EmptyProjects(String),
    #[error("token policy '{0}' contains invalid project_id '{1}'")]
    InvalidProject(String, String),
}

impl TokenRegistry {
    pub fn from_policies(policies: Vec<TokenPolicy>) -> Result<Self, AuthConfigError> {
        if policies.is_empty() {
            return Err(AuthConfigError::EmptyRegistry);
        }

        let mut seen_ids = HashSet::new();
        let mut entries = Vec::with_capacity(policies.len());

        for policy in policies {
            if policy.id.trim().is_empty() {
                return Err(AuthConfigError::EmptyId);
            }
            if !seen_ids.insert(policy.id.clone()) {
                return Err(AuthConfigError::DuplicateId(policy.id));
            }
            if policy.permissions.is_empty() {
                return Err(AuthConfigError::EmptyPermissions(policy.id));
            }
            if policy.allowed_projects.is_empty() {
                return Err(AuthConfigError::EmptyProjects(policy.id));
            }

            let raw_bytes = hex::decode(policy.token_sha256.trim())
                .map_err(|_| AuthConfigError::InvalidHash(policy.id.clone()))?;
            let digest: [u8; 32] = raw_bytes
                .try_into()
                .map_err(|_| AuthConfigError::InvalidHash(policy.id.clone()))?;

            let mut all_projects = false;
            let mut allowed_projects = Vec::new();
            for proj in policy.allowed_projects {
                if proj == "*" {
                    all_projects = true;
                } else {
                    validate_project_id(&proj)
                        .map_err(|_| AuthConfigError::InvalidProject(policy.id.clone(), proj.clone()))?;
                    allowed_projects.push(proj);
                }
            }

            let permissions: HashSet<Permission> = policy.permissions.into_iter().collect();
            entries.push(CompiledToken {
                digest,
                principal: Principal {
                    id: policy.id,
                    permissions,
                    allowed_projects,
                    all_projects,
                },
            });
        }

        Ok(Self { entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Authenticate a raw Bearer token using constant-time SHA-256 digest comparison.
    /// Scans all entries without short-circuiting to avoid timing side channels.
    pub fn authenticate(&self, raw_token: &str) -> Option<Principal> {
        if raw_token.is_empty() || raw_token.len() > 512 {
            return None;
        }
        let presented: [u8; 32] = Sha256::digest(raw_token.as_bytes()).into();
        let mut matched_idx: Option<usize> = None;

        for (idx, entry) in self.entries.iter().enumerate() {
            if bool::from(entry.digest.ct_eq(&presented)) {
                matched_idx = Some(idx);
            }
        }

        matched_idx.map(|i| self.entries[i].principal.clone())
    }
}

pub fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(digest)
}

pub fn extract_bearer_token(auth_header: Option<&str>) -> Option<&str> {
    let header = auth_header?.trim();
    let token = header.strip_prefix("Bearer ")?;
    let trimmed = token.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}
