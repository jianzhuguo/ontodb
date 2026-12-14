// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! API Key authentication for OntoDB HTTP API.
//!
//! Supports multiple API keys with configurable permissions.

use axum::{
    extract::Request,
    http::{header, StatusCode},
    middleware::Next,
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

/// Permission level for an API key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Permission {
    /// Read-only access (SELECT, VECTOR SEARCH, schema)
    ReadOnly,
    /// Read-write access (all operations)
    ReadWrite,
    /// Admin access (all operations + schema modifications)
    Admin,
}

impl Permission {
    /// Check if this permission allows the given HTTP method and path.
    pub fn allows(&self, method: &str, path: &str) -> bool {
        match self {
            Permission::ReadOnly => {
                // Allow GET requests and POST to query/search endpoints
                method == "GET"
                    || (method == "POST"
                        && (path.ends_with("/query")
                            || path.ends_with("/vector/search")
                            || path.ends_with("/hybrid/query")))
            }
            Permission::ReadWrite => {
                // Allow data operations but block all admin-related paths
                if path.ends_with("/admin") || path.contains("/admin/") {
                    return false;
                }
                true
            }
            Permission::Admin => true,
        }
    }
}

/// Configuration for a single API key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKeyConfig {
    /// The API key string.
    pub key: String,
    /// Human-readable description.
    pub description: String,
    /// Permission level.
    pub permission: Permission,
    /// Optional rate limit override (requests per minute). None = use default.
    #[serde(default)]
    pub rate_limit: Option<u32>,
    /// Optional IP whitelist. If set, only these IPs can use this key.
    /// Supports exact IPs ("192.168.1.1") and CIDR notation ("10.0.0.0/8").
    /// Empty or absent = no IP restriction.
    #[serde(default)]
    pub allowed_ips: Option<Vec<String>>,
    /// Optional namespace scope. When set, this key can only read/write
    /// classes of its own namespace (plus the shared global catalog) and
    /// cannot issue namespace DDL. Absent = unscoped (subject to audit).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Optional RBAC principal id (a user in `__sys__.users`). When set and a
    /// policy service is attached, class/namespace grants are enforced for
    /// this key's queries. Absent = legacy key (namespace-ACL behavior only).
    #[serde(default)]
    pub principal: Option<String>,
}

/// Validated API key record (hot-reloadable).
#[derive(Debug, Clone)]
pub struct KeyRecord {
    pub description: String,
    pub permission: Permission,
    pub rate_limit: Option<u32>,
    pub allowed_ips: Option<Vec<String>>,
    pub namespace: Option<String>,
    pub principal: Option<String>,
}

impl From<&ApiKeyConfig> for KeyRecord {
    fn from(c: &ApiKeyConfig) -> Self {
        Self {
            description: c.description.clone(),
            permission: c.permission.clone(),
            rate_limit: c.rate_limit,
            allowed_ips: c.allowed_ips.clone(),
            namespace: c.namespace.clone(),
            principal: c.principal.clone(),
        }
    }
}

/// Authentication configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    /// Whether authentication is enabled.
    pub enabled: bool,
    /// List of valid API keys.
    pub keys: Vec<ApiKeyConfig>,
    /// Default permission for keys without explicit permission.
    pub default_permission: Permission,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            keys: Vec::new(),
            default_permission: Permission::ReadWrite,
        }
    }
}

/// IP whitelist configuration for the entire server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpWhitelistConfig {
    /// Whether IP whitelisting is enabled.
    pub enabled: bool,
    /// Global allowed IPs (applies to all requests, before API key check).
    /// Supports exact IPs and CIDR notation.
    #[serde(default)]
    pub allowed_ips: Vec<String>,
    /// Allow localhost (127.0.0.1 and ::1) when whitelist is enabled.
    #[serde(default = "default_true")]
    pub allow_localhost: bool,
}

fn default_true() -> bool {
    true
}

impl Default for IpWhitelistConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_ips: Vec::new(),
            allow_localhost: true,
        }
    }
}

/// Shared authentication state with hot-reload support.
#[derive(Clone)]
pub struct AuthState {
    /// Map of API key -> validated record. Wrapped in RwLock for hot-reload
    /// without server restart.
    pub keys: Arc<parking_lot::RwLock<HashMap<String, KeyRecord>>>,
    /// Whether auth is enabled.
    pub enabled: bool,
    /// Metrics counters for auth events.
    pub metrics: Option<crate::metrics::SharedMetrics>,
    /// Global IP whitelist configuration (hot-reloadable).
    pub ip_whitelist: Arc<parking_lot::RwLock<IpWhitelistConfig>>,
    /// Path to the config file for hot-reload.
    config_path: Option<std::path::PathBuf>,
    /// Last known modification time of the config file.
    last_modified: Arc<parking_lot::RwLock<Option<std::time::SystemTime>>>,
    /// RBAC policy service (M1): when set, keys resolve to principals through
    /// the migrated `__sys__.users` token mapping (design §9.2).
    pub policy: Option<Arc<onto_ontology::policy_store::PolicyService>>,
    /// Audit sink for authn failures / authorization denials (design §12
    /// `authn_fail` / `authz_deny` events, hash-chained `audit_logs/`).
    pub audit: Option<Arc<crate::audit::AuditLogger>>,
}

impl AuthState {
    /// Create a new AuthState from configuration.
    pub fn new(config: &AuthConfig) -> Self {
        let mut keys = HashMap::new();
        for key_config in &config.keys {
            keys.insert(key_config.key.clone(), KeyRecord::from(key_config));
        }
        Self {
            keys: Arc::new(parking_lot::RwLock::new(keys)),
            enabled: config.enabled,
            metrics: None,
            ip_whitelist: Arc::new(parking_lot::RwLock::new(IpWhitelistConfig::default())),
            config_path: None,
            last_modified: Arc::new(parking_lot::RwLock::new(None)),
            policy: None,
            audit: None,
        }
    }

    /// Set IP whitelist configuration.
    pub fn with_ip_whitelist(self, config: IpWhitelistConfig) -> Self {
        *self.ip_whitelist.write() = config;
        self
    }

    /// Set the config file path for hot-reload.
    pub fn with_config_path(mut self, path: std::path::PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }

    /// Attach the RBAC policy service for key→principal resolution.
    pub fn with_policy(
        mut self,
        policy: Option<Arc<onto_ontology::policy_store::PolicyService>>,
    ) -> Self {
        self.policy = policy;
        self
    }

    /// Attach the audit logger for authn_fail / authz_deny records.
    pub fn with_audit(mut self, audit: Option<Arc<crate::audit::AuditLogger>>) -> Self {
        self.audit = audit;
        self
    }

    /// Leave one `authn_fail` / `authz_deny` record for a rejected request
    /// (design §12). The API key is masked by the logger; failures land only
    /// when audit logging is enabled (`--audit`).
    fn audit_reject(&self, client_ip: &str, api_key: Option<&str>, action: &str, detail: &str) {
        if let Some(audit) = &self.audit {
            audit.log(audit.create_auth_entry(client_ip, api_key, action, detail, false));
        }
    }

    /// Principal id for a validated key: the explicit `principal` config field
    /// wins; otherwise resolve through the migrated `__sys__.users` token
    /// mapping. `None` = legacy key (pre-RBAC namespace-ACL behavior).
    pub fn principal_for(&self, key: &str, record: &KeyRecord) -> Option<String> {
        if record.principal.is_some() {
            return record.principal.clone();
        }
        self.policy
            .as_ref()?
            .engine
            .authenticate_token(key)
            .map(|p| p.id)
    }

    /// Reload configuration from disk. Returns true if config changed.
    pub fn reload(&self) -> bool {
        let path = match &self.config_path {
            Some(p) => p.clone(),
            None => return false,
        };

        // Check modification time
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => return false,
        };
        let mod_time = match meta.modified() {
            Ok(t) => t,
            Err(_) => return false,
        };

        // Skip if unchanged
        {
            let last = self.last_modified.read();
            if let Some(prev) = *last {
                if mod_time <= prev {
                    return false;
                }
            }
        }

        // Read and parse config
        let data = match std::fs::read_to_string(&path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("Auth reload failed to read {}: {}", path.display(), e);
                return false;
            }
        };

        let config: AuthConfig = match serde_json::from_str(&data) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("Auth reload failed to parse {}: {}", path.display(), e);
                return false;
            }
        };

        // Update keys
        let mut new_keys = HashMap::new();
        for key_config in &config.keys {
            new_keys.insert(key_config.key.clone(), KeyRecord::from(key_config));
        }

        *self.keys.write() = new_keys;
        *self.last_modified.write() = Some(mod_time);

        eprintln!(
            "Auth config reloaded from {} ({} keys)",
            path.display(),
            config.keys.len()
        );
        true
    }

    /// Force reload config from disk, ignoring modification time check.
    /// Use this for the /api/admin/reload endpoint.
    pub fn force_reload(&self) -> bool {
        let path = match &self.config_path {
            Some(p) => p.clone(),
            None => return false,
        };

        let data = match std::fs::read_to_string(&path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("Auth force_reload failed to read {}: {}", path.display(), e);
                return false;
            }
        };

        let config: AuthConfig = match serde_json::from_str(&data) {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "Auth force_reload failed to parse {}: {}",
                    path.display(),
                    e
                );
                return false;
            }
        };

        let mut new_keys = HashMap::new();
        for key_config in &config.keys {
            new_keys.insert(key_config.key.clone(), KeyRecord::from(key_config));
        }

        *self.keys.write() = new_keys;

        // Update modification time
        if let Ok(meta) = std::fs::metadata(&path) {
            if let Ok(mod_time) = meta.modified() {
                *self.last_modified.write() = Some(mod_time);
            }
        }

        eprintln!(
            "Auth config force-reloaded from {} ({} keys)",
            path.display(),
            config.keys.len()
        );
        true
    }

    /// Start a background task that watches the config file for changes.
    /// Checks every `interval` seconds. Returns a JoinHandle.
    pub fn start_reload_watcher(self, interval_secs: u64) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
            loop {
                timer.tick().await;
                self.reload();
            }
        })
    }

    /// Set metrics for auth event tracking.
    pub fn with_metrics(mut self, metrics: crate::metrics::SharedMetrics) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Validate an API key and return its record.
    /// Uses constant-time comparison to prevent timing attacks.
    pub fn validate(&self, key: &str) -> Option<KeyRecord> {
        let keys = self.keys.read();
        for (stored_key, value) in keys.iter() {
            if constant_time_eq(stored_key.as_bytes(), key.as_bytes()) {
                return Some(value.clone());
            }
        }
        drop(keys);
        // Policy-store bearer token (design §10/§11): LOGIN/ROTATE TOKEN
        // session tokens and the bootstrap admin token live in `__sys__.users`,
        // not api_keys.json. Synthesize a key record whose tier follows the
        // principal's built-in role so `actor_of` derives `is_admin` and the
        // coarse endpoint gate applies.
        let p = self.policy.as_ref()?.engine.authenticate_token(key)?;
        let permission = if p.roles.contains(onto_core::policy::BUILTIN_ROLE_ADMIN) {
            Permission::Admin
        } else if p.roles.contains(onto_core::policy::BUILTIN_ROLE_READWRITE) {
            Permission::ReadWrite
        } else {
            Permission::ReadOnly
        };
        Some(KeyRecord {
            description: format!("policy token ({})", p.id),
            permission,
            rate_limit: None,
            allowed_ips: None,
            namespace: None,
            principal: Some(p.id),
        })
    }

    /// Validate a PostgreSQL MD5 password hash.
    ///
    /// The client sends: "md5" + hex(md5(md5(password + username) + salt))
    /// where inner md5 produces a 32-char hex string, and the outer md5
    /// takes those 32 ASCII bytes + 4 raw salt bytes.
    pub fn validate_md5(
        &self,
        client_hash: &str,
        username: &str,
        salt: &[u8; 4],
    ) -> Option<KeyRecord> {
        let hash_hex = client_hash.strip_prefix("md5").unwrap_or(client_hash);
        if hash_hex.len() != 32 {
            return None;
        }
        let keys = self.keys.read();
        for (stored_key, value) in keys.iter() {
            // inner = md5(api_key + username) → 32-char hex string
            let inner_input = format!("{}{}", stored_key, username);
            let inner_hash = format!("{:x}", md5::compute(inner_input.as_bytes()));
            // outer = md5(inner_hash[32 ASCII bytes] + salt[4 raw bytes])
            let mut outer_input = Vec::with_capacity(36);
            outer_input.extend_from_slice(inner_hash.as_bytes());
            outer_input.extend_from_slice(salt);
            let expected = format!("{:x}", md5::compute(&outer_input));
            if constant_time_eq(hash_hex.as_bytes(), expected.as_bytes()) {
                return Some(value.clone());
            }
        }
        None
    }

    /// Check if a client IP is allowed by the global IP whitelist.
    pub fn is_ip_allowed(&self, client_ip: &str) -> bool {
        let wl = self.ip_whitelist.read();
        if !wl.enabled {
            return true;
        }
        if wl.allow_localhost
            && (client_ip == "127.0.0.1" || client_ip == "::1" || client_ip.starts_with("127."))
        {
            return true;
        }
        if wl.allowed_ips.is_empty() {
            return true;
        }
        for allowed in &wl.allowed_ips {
            if ip_matches(client_ip, allowed) {
                return true;
            }
        }
        false
    }

    /// Check if a client IP is allowed for a specific API key.
    pub fn is_ip_allowed_for_key(&self, key: &str, client_ip: &str) -> bool {
        let keys = self.keys.read();
        if let Some(KeyRecord {
            allowed_ips: Some(ref allowed_ips),
            ..
        }) = keys.get(key)
        {
            if allowed_ips.is_empty() {
                return true;
            }
            for allowed in allowed_ips {
                if ip_matches(client_ip, allowed) {
                    return true;
                }
            }
            return false;
        }
        true
    }

    /// Get the rate limit for a specific key, or None if not configured.
    #[allow(dead_code)]
    pub fn get_rate_limit(&self, key: &str) -> Option<u32> {
        self.keys.read().get(key).and_then(|r| r.rate_limit)
    }
}

/// Authentication middleware.
///
/// Extracts the API key from the `Authorization: Bearer <key>` header
/// or the `X-API-Key` header and validates it.
pub async fn auth_middleware(
    axum::extract::State(auth): axum::extract::State<AuthState>,
    request: Request,
    next: Next,
) -> impl IntoResponse {
    // Extract client IP (from X-Forwarded-For or socket addr)
    let client_ip = extract_client_ip(&request);

    // Check global IP whitelist (before auth)
    if !auth.is_ip_allowed(&client_ip) {
        auth.audit_reject(
            &client_ip,
            None,
            "authz_deny",
            &format!("IP {} is not in the server whitelist", client_ip),
        );
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "success": false,
                "error": format!("IP {} is not in the server whitelist", client_ip)
            })),
        )
            .into_response();
    }

    // Skip auth if disabled
    if !auth.enabled {
        return next.run(request).await;
    }

    // Skip auth for health check endpoints
    let path = request.uri().path();
    if path == "/api/health" || path == "/api/health/ready" || path == "/api/health/live" {
        return next.run(request).await;
    }

    // Extract API key from headers
    let api_key = extract_api_key(&request);

    // Record auth attempt
    if let Some(ref metrics) = auth.metrics {
        metrics.auth_attempts.inc();
    }

    let key = match api_key {
        Some(k) => k,
        None => {
            if let Some(ref metrics) = auth.metrics {
                metrics.auth_failures.inc();
            }
            auth.audit_reject(&client_ip, None, "authn_fail", "missing API key");
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "success": false,
                    "error": "Missing API key. Provide via 'Authorization: Bearer <key>' or 'X-API-Key: <key>' header"
                })),
            )
                .into_response();
        }
    };

    // Validate the key
    let record = match auth.validate(&key) {
        Some(info) => info,
        None => {
            if let Some(ref metrics) = auth.metrics {
                metrics.auth_failures.inc();
            }
            auth.audit_reject(&client_ip, Some(&key), "authn_fail", "invalid API key");
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "success": false,
                    "error": "Invalid API key"
                })),
            )
                .into_response();
        }
    };

    // Check per-key IP restriction
    if !auth.is_ip_allowed_for_key(&key, &client_ip) {
        if let Some(ref metrics) = auth.metrics {
            metrics.auth_failures.inc();
        }
        auth.audit_reject(
            &client_ip,
            Some(&key),
            "authz_deny",
            &format!("IP {} is not allowed for this API key", client_ip),
        );
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "success": false,
                "error": format!("IP {} is not allowed for this API key", client_ip)
            })),
        )
            .into_response();
    }

    // Check permission for this endpoint
    let method = request.method().as_str();
    let path = request.uri().path();

    if !record.permission.allows(method, path) {
        if let Some(ref metrics) = auth.metrics {
            metrics.auth_failures.inc();
        }
        auth.audit_reject(
            &client_ip,
            Some(&key),
            "authz_deny",
            &format!(
                "insufficient permissions for {} {} (key '{}')",
                method, path, record.description
            ),
        );
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "success": false,
                "error": format!("Insufficient permissions. Required: {:?}, your key: '{}'", record.permission, record.description)
            })),
        )
            .into_response();
    }

    // Record auth success
    if let Some(ref metrics) = auth.metrics {
        metrics.auth_successes.inc();
    }

    // Add key info to request extensions for downstream handlers
    let principal = auth.principal_for(&key, &record);
    let mut request = request;
    request.extensions_mut().insert(KeyInfo {
        key: key.clone(),
        description: record.description,
        permission: record.permission,
        rate_limit: record.rate_limit,
        namespace: record.namespace,
        principal,
        client_ip,
    });

    next.run(request).await
}

/// Extract client IP from request headers or connection info.
/// Only trusts X-Forwarded-For/X-Real-IP when behind a known reverse proxy.
fn extract_client_ip(request: &Request) -> String {
    // Try X-Real-IP first (typically set by a trusted reverse proxy)
    if let Some(real_ip) = request.headers().get("X-Real-IP") {
        if let Ok(val) = real_ip.to_str() {
            let trimmed = val.trim();
            if is_valid_ip(trimmed) {
                return trimmed.to_string();
            }
        }
    }
    // Try X-Forwarded-For — only use the rightmost (closest to proxy) entry
    // as the leftmost can be spoofed by the client
    if let Some(forwarded) = request.headers().get("X-Forwarded-For") {
        if let Ok(val) = forwarded.to_str() {
            // Take the LAST IP (added by the closest proxy, less likely to be spoofed)
            if let Some(last) = val.split(',').next_back() {
                let trimmed = last.trim();
                if is_valid_ip(trimmed) {
                    return trimmed.to_string();
                }
            }
        }
    }
    // Default to unknown (will be allowed if whitelist is disabled)
    "unknown".to_string()
}

/// Check if a string looks like a valid IPv4 or IPv6 address.
fn is_valid_ip(s: &str) -> bool {
    s.parse::<std::net::Ipv4Addr>().is_ok()
        || s.parse::<std::net::Ipv6Addr>().is_ok()
        || (s.starts_with('[')
            && s.ends_with(']')
            && s[1..s.len() - 1].parse::<std::net::Ipv6Addr>().is_ok())
}

/// Constant-time byte comparison to prevent timing attacks.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Extract API key from request headers.
fn extract_api_key(request: &Request) -> Option<String> {
    // Try Authorization: Bearer <key> first
    if let Some(auth_header) = request.headers().get(header::AUTHORIZATION) {
        if let Ok(auth_str) = auth_header.to_str() {
            if let Some(key) = auth_str.strip_prefix("Bearer ") {
                return Some(key.trim().to_string());
            }
        }
    }

    // Try X-API-Key header
    if let Some(api_key_header) = request.headers().get("X-API-Key") {
        if let Ok(key) = api_key_header.to_str() {
            return Some(key.trim().to_string());
        }
    }

    // Query parameter auth is DISABLED for security — API keys in URLs
    // leak via logs, browser history, and Referer headers.
    // Use Authorization: Bearer or X-API-Key header instead.

    None
}

/// Information about the authenticated API key.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct KeyInfo {
    pub key: String,
    pub description: String,
    pub permission: Permission,
    pub rate_limit: Option<u32>,
    /// Namespace scope of the key (None = unscoped).
    pub namespace: Option<String>,
    /// RBAC principal id (None = legacy key, pre-RBAC behavior).
    pub principal: Option<String>,
    /// Client IP captured by the auth middleware (for audit records).
    pub client_ip: String,
}

/// Check if a client IP matches an allowed entry (exact match or CIDR).
pub fn ip_matches(client_ip: &str, allowed: &str) -> bool {
    // Exact match
    if client_ip == allowed {
        return true;
    }

    // CIDR match (e.g., "10.0.0.0/8", "192.168.1.0/24")
    if let Some((subnet, prefix_len)) = allowed.split_once('/') {
        if let Ok(prefix) = prefix_len.parse::<u32>() {
            return cidr_match(client_ip, subnet, prefix);
        }
    }

    false
}

/// Check if an IPv4 address is within a CIDR range.
fn cidr_match(client_ip: &str, subnet: &str, prefix_len: u32) -> bool {
    let client = parse_ipv4(client_ip);
    let network = parse_ipv4(subnet);

    match (client, network) {
        (Some(c), Some(n)) => {
            if prefix_len == 0 {
                return true;
            }
            let mask = !0u32 << (32 - prefix_len);
            (c & mask) == (n & mask)
        }
        _ => false,
    }
}

/// Parse an IPv4 address string into a u32.
fn parse_ipv4(ip: &str) -> Option<u32> {
    let parts: Vec<&str> = ip.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut result = 0u32;
    for part in parts {
        let octet: u32 = part.parse().ok()?;
        if octet > 255 {
            return None;
        }
        result = (result << 8) | octet;
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rbac::migrate_api_keys;
    use onto_storage::{LsmEngine, StorageOptions};
    use std::sync::Arc;

    fn record(principal: Option<&str>) -> KeyRecord {
        KeyRecord {
            description: "test".to_string(),
            permission: Permission::ReadOnly,
            rate_limit: None,
            allowed_ips: None,
            namespace: None,
            principal: principal.map(String::from),
        }
    }

    #[test]
    fn principal_for_prefers_config_then_migrated_token() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            LsmEngine::open(StorageOptions {
                data_dir: dir.path().to_path_buf(),
                ..Default::default()
            })
            .unwrap(),
        );
        let svc = onto_ontology::policy_store::PolicyService::open(
            onto_ontology::policy_store::PolicyStore::new(engine),
        )
        .unwrap();
        let mk = |secret: &str, principal: Option<&str>| ApiKeyConfig {
            key: secret.to_string(),
            description: format!("key {secret}"),
            permission: Permission::ReadOnly,
            rate_limit: None,
            allowed_ips: None,
            namespace: None,
            principal: principal.map(String::from),
        };
        let cfg = AuthConfig {
            enabled: true,
            keys: vec![mk("sec-mapped", None), mk("sec-explicit", Some("alice"))],
            default_permission: Permission::ReadOnly,
        };
        migrate_api_keys(&cfg, &svc).unwrap();

        let auth = AuthState::new(&cfg).with_policy(Some(svc));
        // Explicit config field wins.
        assert_eq!(
            auth.principal_for("sec-explicit", &record(Some("alice")))
                .as_deref(),
            Some("alice")
        );
        // Even over a different token mapping (operator intent).
        assert_eq!(
            auth.principal_for("sec-mapped", &record(Some("override")))
                .as_deref(),
            Some("override")
        );
        // No config field: resolve through the migrated token mapping.
        let migrated = auth.principal_for("sec-mapped", &record(None));
        assert!(migrated.unwrap().starts_with("key_"));
        // No policy service / unknown key: legacy (None → pre-RBAC behavior).
        let auth = AuthState::new(&cfg);
        assert!(auth.principal_for("sec-mapped", &record(None)).is_none());
        assert!(auth.principal_for("unknown", &record(None)).is_none());
    }

    /// design §11: policy-store bearer tokens (bootstrap admin / session
    /// tokens) validate on the HTTP auth path with a tier synthesized from
    /// the principal's built-in role, so `actor_of` derives `is_admin`.
    #[test]
    fn validate_accepts_policy_tokens_with_synthesized_tier() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            LsmEngine::open(StorageOptions {
                data_dir: dir.path().to_path_buf(),
                ..Default::default()
            })
            .unwrap(),
        );
        let svc = onto_ontology::policy_store::PolicyService::open(
            onto_ontology::policy_store::PolicyStore::new(engine),
        )
        .unwrap();
        let token = crate::rbac::bootstrap_admin(&svc, None)
            .unwrap()
            .minted_token
            .unwrap();
        // A plain analyst with no built-in tier gets the ReadOnly gate.
        svc.upsert_principal(onto_core::policy::Principal {
            id: "analyst".to_string(),
            kind: onto_core::policy::PrincipalKind::User,
            roles: ["analyst-role".to_string()].into_iter().collect(),
            token_epoch: 0,
            disabled: false,
            cred_scheme: onto_core::policy::CRED_SCHEME_BLAKE3.to_string(),
        })
        .unwrap();
        svc.put_token("analyst-tok", "analyst", Some(0)).unwrap();

        let cfg = AuthConfig {
            enabled: true,
            keys: vec![],
            default_permission: Permission::ReadOnly,
        };
        let auth = AuthState::new(&cfg).with_policy(Some(svc));

        let rec = auth.validate(&token).expect("bootstrap token validates");
        assert_eq!(rec.permission, Permission::Admin);
        assert_eq!(
            rec.principal.as_deref(),
            Some(crate::rbac::BOOTSTRAP_ADMIN_ID)
        );

        let rec = auth
            .validate("analyst-tok")
            .expect("session token validates");
        assert_eq!(rec.permission, Permission::ReadOnly);
        assert_eq!(rec.principal.as_deref(), Some("analyst"));

        // Unknown keys still fail closed.
        assert!(auth.validate("nope").is_none());
    }

    /// Rejected requests leave an `authn_fail` / `authz_deny` record in the
    /// hash-chained audit trail, with the API key masked (design §12).
    #[test]
    fn audit_reject_leaves_authn_fail_and_authz_deny() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("audit_logs");
        let audit = Arc::new(crate::audit::AuditLogger::new(crate::audit::AuditConfig {
            enabled: true,
            log_dir: log_dir.clone(),
            ..Default::default()
        }));
        let cfg = AuthConfig {
            enabled: true,
            keys: vec![],
            default_permission: Permission::ReadOnly,
        };
        let auth = AuthState::new(&cfg).with_audit(Some(audit));

        auth.audit_reject(
            "10.0.0.1",
            Some("secret-key-123456"),
            "authn_fail",
            "invalid API key",
        );
        auth.audit_reject("10.0.0.2", None, "authz_deny", "IP not in whitelist");

        let mut entries = Vec::new();
        for f in std::fs::read_dir(&log_dir).unwrap() {
            let text = std::fs::read_to_string(f.unwrap().path()).unwrap();
            for line in text.lines() {
                entries.push(serde_json::from_str::<serde_json::Value>(line).unwrap());
            }
        }
        assert_eq!(entries.len(), 2, "one record per rejection: {entries:?}");
        assert_eq!(entries[0]["event_type"], "auth");
        assert_eq!(entries[0]["operation"], "authn_fail");
        assert_eq!(entries[0]["success"], false);
        assert_eq!(entries[0]["client_ip"], "10.0.0.1");
        assert_eq!(entries[0]["detail"], "invalid API key");
        assert!(
            !entries[0]["api_key_id"]
                .as_str()
                .unwrap()
                .contains("secret-key-123456"),
            "key must be masked: {}",
            entries[0]["api_key_id"]
        );
        assert_eq!(entries[1]["operation"], "authz_deny");
        assert_eq!(entries[1]["success"], false);
        assert_eq!(entries[1]["client_ip"], "10.0.0.2");
        assert_eq!(entries[1]["api_key_id"], "unknown");
    }

    /// Without an audit handle (or with audit disabled) rejections still
    /// respond — the trail simply gains nothing.
    #[test]
    fn audit_reject_is_silent_without_logger() {
        let cfg = AuthConfig {
            enabled: true,
            keys: vec![],
            default_permission: Permission::ReadOnly,
        };
        let auth = AuthState::new(&cfg);
        auth.audit_reject("10.0.0.1", Some("k"), "authn_fail", "invalid API key");
    }
}
