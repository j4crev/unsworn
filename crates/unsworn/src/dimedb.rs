//! Native `unsworn` host backend for `[dimedb]`:
//! - `mode = "embedded"` (requires Cargo feature `dimedb`, enabled by default):
//!   in-process `dimedb_wasm::dynamic::DynamicEngine` with WAL, at-most-once
//!   `request_id`s, `lookup`, and hot-swappable Wasm rules.
//! - `mode = "cluster"` (requires Cargo feature `dimedb`):
//!   embedded Raft-consensus `dimedb_wasm::dynamic::DynamicClusterNode` with
//!   unattended RPO=0 automatic failover, transparent follower-to-leader
//!   forwarding, and cluster-wide atomic Wasm rule hot-swap.
//! - `mode = "remote"` (always available, even with `--no-default-features`):
//!   HTTP client forwarding commands, reads, and `lookup` to one or more remote
//!   dimeDB nodes with automatic failover across `urls`.

#[cfg(feature = "dimedb")]
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(feature = "dimedb")]
use std::time::{Duration, Instant};

use bytes::Bytes;
#[cfg(feature = "dimedb")]
use dimedb::Options;
#[cfg(feature = "dimedb")]
use dimedb_consensus::ReadConsistency;
#[cfg(feature = "dimedb")]
use dimedb_wasm::WasmConfig;
#[cfg(feature = "dimedb")]
use dimedb_wasm::dynamic::{
    DynamicClusterConfig, DynamicClusterError, DynamicClusterNode, DynamicEngine, DynamicSchema,
    parse_request_id,
};
use http::header::{HeaderName, HeaderValue};
use http::{Method, Request};
use http_body_util::{BodyExt, Limited};
use serde_json::Value;
#[cfg(feature = "dimedb")]
use serde_json::json;
use unsworn_core::config::DimeDbMode;
#[cfg(feature = "dimedb")]
use unsworn_core::config::DimeDbReadConsistency;
use unsworn_core::dimedb::DimeDbConfig;

use crate::server::support::{HttpClient, full};

/// Internal header carrying the cluster `auth_token` on follower-to-leader forwards.
pub const CLUSTER_TOKEN_HEADER: &str = "x-unsworn-cluster-token";

/// Structured error from [`DimeBackend::dispatch`] so Unsworn maps transient
/// consensus/failover errors to HTTP `503` rather than client `400`.
#[derive(Debug, Clone)]
pub enum DimeError {
    /// Client/validation error (HTTP 400).
    Client(String),
    /// Transient leader election, no quorum, or unreachable remote node (HTTP 503).
    Unavailable(String),
}

impl DimeError {
    pub fn message(&self) -> &str {
        match self {
            DimeError::Client(s) | DimeError::Unavailable(s) => s,
        }
    }
}

impl std::fmt::Display for DimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// Live `[dimedb]` backend held by a server generation and worker pools.
pub struct DimeBackend {
    #[cfg(feature = "dimedb")]
    dir: String,
    #[cfg(feature = "dimedb")]
    schema_toml: String,
    #[cfg(feature = "dimedb")]
    lock_toml: String,
    expose_http: bool,
    http_token: Option<String>,
    inner: BackendInner,
}

/// Maximum size of a JSON response body accepted from a remote dimeDB server.
const MAX_REMOTE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum time a cluster node waits/retries during an active leader election
/// before surfacing HTTP 503.
#[cfg(feature = "dimedb")]
const ELECTION_WAIT_MAX: Duration = Duration::from_secs(2);

enum BackendInner {
    #[cfg(feature = "dimedb")]
    Embedded(Arc<DynamicEngine>),
    #[cfg(feature = "dimedb")]
    Cluster {
        node: Arc<DynamicClusterNode>,
        peer_urls: HashMap<u64, String>,
        forward_to_leader: bool,
        auth_token: Option<String>,
        client: HttpClient,
    },
    Remote {
        urls: Vec<String>,
        leader_idx: AtomicUsize,
        headers: Vec<(HeaderName, HeaderValue)>,
        client: HttpClient,
    },
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(feature = "dimedb")]
fn load_or_build_wasm_rules(
    root: &Path,
    rules_rel: Option<&str>,
    schema: &DynamicSchema,
) -> Result<Option<Vec<u8>>, String> {
    let Some(rel) = rules_rel else {
        return Ok(None);
    };
    let full_path = root.join(rel);
    if rel.ends_with(".wasm") {
        let bytes = std::fs::read(&full_path)
            .map_err(|e| format!("can't read dimedb rules \"{rel}\": {e}"))?;
        return Ok(Some(bytes));
    }
    if rel.ends_with(".rs") {
        return compile_single_rs_rules(root, &full_path, schema).map(Some);
    }
    if full_path.is_dir() && full_path.join("Cargo.toml").exists() {
        return compile_crate_rules(root, &full_path).map(Some);
    }
    Err(format!(
        "unsupported dimedb rules path \"{rel}\" (expected `.wasm`, `.rs`, or a Rust crate directory)"
    ))
}

#[cfg(feature = "dimedb")]
fn compile_single_rs_rules(
    root: &Path,
    rs_path: &Path,
    schema: &DynamicSchema,
) -> Result<Vec<u8>, String> {
    let abs_rs = rs_path
        .canonicalize()
        .map_err(|e| format!("can't resolve dimedb rules \"{}\": {e}", rs_path.display()))?;
    let crate_dir = root.join(".unsworn").join("dimedb-rules");
    let src_dir = crate_dir.join("src");
    std::fs::create_dir_all(&src_dir)
        .map_err(|e| format!("can't create {}: {e}", src_dir.display()))?;

    let cargo_toml = r#"[package]
name = "unsworn_dimedb_rules"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]

[profile.release]
opt-level = "z"
lto = true
panic = "abort"
"#;
    let cargo_path = crate_dir.join("Cargo.toml");
    if std::fs::read_to_string(&cargo_path).ok().as_deref() != Some(cargo_toml) {
        std::fs::write(&cargo_path, cargo_toml)
            .map_err(|e| format!("can't write {}: {e}", cargo_path.display()))?;
    }

    let gen_src = dimedb_wasm::codegen::generate_wasm_rust(schema);
    let gen_path = src_dir.join("generated.rs");
    if std::fs::read_to_string(&gen_path).ok().as_deref() != Some(gen_src.as_str()) {
        std::fs::write(&gen_path, &gen_src)
            .map_err(|e| format!("can't write {}: {e}", gen_path.display()))?;
    }

    let escaped = abs_rs
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let lib_rs = format!(
        "pub mod generated;\nuse generated::*;\ninclude!(\"{escaped}\");\nexport_rules!(check);\n"
    );
    let lib_path = src_dir.join("lib.rs");
    if std::fs::read_to_string(&lib_path).ok().as_deref() != Some(lib_rs.as_str()) {
        std::fs::write(&lib_path, &lib_rs)
            .map_err(|e| format!("can't write {}: {e}", lib_path.display()))?;
    }

    let target_dir = crate_dir.join("target");
    let output = std::process::Command::new("cargo")
        .args([
            "build",
            "--release",
            "--target",
            "wasm32-unknown-unknown",
            "--manifest-path",
        ])
        .arg(&cargo_path)
        .env("CARGO_TARGET_DIR", &target_dir)
        .output()
        .map_err(|e| format!("failed to run `cargo` to compile dimedb rules: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "failed to compile dimedb Rust rules `{}` to wasm32-unknown-unknown:\n{stderr}",
            rs_path.display()
        ));
    }
    let wasm_path = target_dir
        .join("wasm32-unknown-unknown")
        .join("release")
        .join("unsworn_dimedb_rules.wasm");
    std::fs::read(&wasm_path)
        .map_err(|e| format!("can't read compiled rules \"{}\": {e}", wasm_path.display()))
}

#[cfg(feature = "dimedb")]
fn compile_crate_rules(root: &Path, crate_dir: &Path) -> Result<Vec<u8>, String> {
    let manifest = crate_dir.join("Cargo.toml");
    let target_dir = root.join(".unsworn").join("dimedb-rules-target");
    let output = std::process::Command::new("cargo")
        .args([
            "build",
            "--release",
            "--target",
            "wasm32-unknown-unknown",
            "--manifest-path",
        ])
        .arg(&manifest)
        .env("CARGO_TARGET_DIR", &target_dir)
        .output()
        .map_err(|e| format!("failed to run `cargo` to compile dimedb rules crate: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "failed to compile dimedb rules crate `{}`:\n{stderr}",
            crate_dir.display()
        ));
    }
    let release_dir = target_dir.join("wasm32-unknown-unknown").join("release");
    let mut wasm_files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&release_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("wasm") {
                wasm_files.push(p);
            }
        }
    }
    wasm_files.sort();
    let wasm_path = wasm_files.into_iter().next().ok_or_else(|| {
        format!(
            "no `.wasm` output found in {} (ensure `[lib] crate-type = [\"cdylib\"]`)",
            release_dir.display()
        )
    })?;
    std::fs::read(&wasm_path)
        .map_err(|e| format!("can't read compiled rules \"{}\": {e}", wasm_path.display()))
}

impl DimeBackend {
    /// Opens a new `[dimedb]` backend, or hot-swaps rules in place if `previous`
    /// is an embedded or cluster engine for the same directory and schema.
    pub fn open_or_reuse(
        cfg: &DimeDbConfig,
        root: &Path,
        client: HttpClient,
        previous: Option<&Arc<DimeBackend>>,
    ) -> Result<Arc<Self>, String> {
        if cfg.lock_dirty {
            let lock_dest = root.join(&cfg.lock_path);
            if let Err(e) = std::fs::write(&lock_dest, &cfg.lock_toml) {
                tracing::warn!(
                    path = %lock_dest.display(),
                    error = %e,
                    "failed to write dimedb.lock"
                );
            }
        }
        match cfg.mode {
            DimeDbMode::Embedded => {
                #[cfg(feature = "dimedb")]
                {
                    let (schema, _, _) =
                        DynamicSchema::from_toml_with_lock(&cfg.schema_toml, Some(&cfg.lock_toml))?;
                    let wasm_bytes =
                        load_or_build_wasm_rules(root, cfg.rules_path.as_deref(), &schema)?;

                    if let Some(prev) = previous
                        && prev.dir == cfg.dir
                        && prev.schema_toml == cfg.schema_toml
                        && prev.lock_toml == cfg.lock_toml
                        && prev.expose_http == cfg.expose_http
                        && prev.http_token == cfg.http_token
                        && let BackendInner::Embedded(eng) = &prev.inner
                    {
                        if let Some(bytes) = &wasm_bytes {
                            let stats = eng.hot_swap(bytes)?;
                            tracing::info!(
                                compile_us = stats.compile_us,
                                instantiate_us = stats.instantiate_us,
                                "hot-swapped dimedb Wasm rules"
                            );
                        }
                        return Ok(prev.clone());
                    }

                    let opts = build_options(cfg);
                    let wasm_cfg = WasmConfig {
                        consume_fuel: true,
                        fuel_per_check: cfg.fuel_per_check,
                        ..WasmConfig::default()
                    };
                    let eng = DynamicEngine::open_with_rules(
                        &root.join(&cfg.dir),
                        schema,
                        wasm_bytes.as_deref(),
                        opts,
                        wasm_cfg,
                    )?;
                    Ok(Arc::new(DimeBackend {
                        dir: cfg.dir.clone(),
                        schema_toml: cfg.schema_toml.clone(),
                        lock_toml: cfg.lock_toml.clone(),
                        expose_http: cfg.expose_http,
                        http_token: cfg.http_token.clone(),
                        inner: BackendInner::Embedded(Arc::new(eng)),
                    }))
                }
                #[cfg(not(feature = "dimedb"))]
                {
                    let _ = (root, client, previous);
                    Err("embedded [dimedb] requires the `dimedb` Cargo feature; \
                         rebuild with `--features dimedb` or set `mode = \"remote\"`"
                        .into())
                }
            }
            DimeDbMode::Cluster => {
                #[cfg(feature = "dimedb")]
                {
                    let cl = cfg
                        .cluster
                        .as_ref()
                        .ok_or("cluster [dimedb] requires `[dimedb.cluster]`")?;
                    let (schema, _, _) =
                        DynamicSchema::from_toml_with_lock(&cfg.schema_toml, Some(&cfg.lock_toml))?;
                    let wasm_bytes =
                        load_or_build_wasm_rules(root, cfg.rules_path.as_deref(), &schema)?;

                    if let Some(prev) = previous
                        && prev.dir == cfg.dir
                        && prev.schema_toml == cfg.schema_toml
                        && prev.lock_toml == cfg.lock_toml
                        && prev.expose_http == cfg.expose_http
                        && prev.http_token == cfg.http_token
                        && let BackendInner::Cluster { node, .. } = &prev.inner
                    {
                        if let Some(bytes) = wasm_bytes
                            && node.is_leader()
                        {
                            let node = node.clone();
                            tokio::spawn(async move {
                                if let Err(e) = node.hot_swap_async(bytes).await {
                                    tracing::warn!(error = %e, "cluster-wide dimedb rule hot-swap failed");
                                } else {
                                    tracing::info!(
                                        "replicated dimedb Wasm rule hot-swap across cluster"
                                    );
                                }
                            });
                        }
                        return Ok(prev.clone());
                    }

                    let opts = build_options(cfg);
                    let wasm_cfg = WasmConfig {
                        consume_fuel: true,
                        fuel_per_check: cfg.fuel_per_check,
                        ..WasmConfig::default()
                    };
                    let mut peers = HashMap::new();
                    let mut peer_urls = HashMap::new();
                    for p in &cl.peers {
                        peers.insert(p.id, p.addr.clone());
                        if let Some(u) = &p.url {
                            peer_urls.insert(p.id, u.clone());
                        }
                    }
                    let read_consistency = match cl.read_consistency {
                        DimeDbReadConsistency::Linearizable => ReadConsistency::Linearizable,
                        DimeDbReadConsistency::Local => ReadConsistency::Local,
                    };
                    let cluster_cfg = DynamicClusterConfig {
                        node_id: cl.node_id,
                        listen_addr: cl.listen.clone(),
                        peers,
                        auth_token: cl.auth_token.clone(),
                        tick_interval: Duration::from_millis(20),
                        election_timeout_ticks: 15,
                        heartbeat_interval_ticks: 3,
                        read_consistency,
                    };
                    let node = DynamicClusterNode::open_with_rules(
                        &root.join(&cfg.dir),
                        schema,
                        wasm_bytes.as_deref(),
                        opts,
                        wasm_cfg,
                        cluster_cfg,
                    )?;
                    Ok(Arc::new(DimeBackend {
                        dir: cfg.dir.clone(),
                        schema_toml: cfg.schema_toml.clone(),
                        lock_toml: cfg.lock_toml.clone(),
                        expose_http: cfg.expose_http,
                        http_token: cfg.http_token.clone(),
                        inner: BackendInner::Cluster {
                            node: Arc::new(node),
                            peer_urls,
                            forward_to_leader: cl.forward_to_leader,
                            auth_token: cl.auth_token.clone(),
                            client,
                        },
                    }))
                }
                #[cfg(not(feature = "dimedb"))]
                {
                    let _ = (root, client, previous);
                    Err("cluster [dimedb] requires the `dimedb` Cargo feature; \
                         rebuild with `--features dimedb` or set `mode = \"remote\"`"
                        .into())
                }
            }
            DimeDbMode::Remote => {
                let _ = (root, previous);
                let urls = if !cfg.urls.is_empty() {
                    cfg.urls.clone()
                } else if let Some(u) = &cfg.url {
                    vec![u.clone()]
                } else {
                    return Err("remote [dimedb] requires `url` or `urls`".into());
                };
                let mut headers = Vec::with_capacity(cfg.headers.len());
                for (k, v) in &cfg.headers {
                    let name = HeaderName::from_bytes(k.as_bytes())
                        .map_err(|e| format!("invalid [dimedb].headers name `{k}`: {e}"))?;
                    let val = HeaderValue::from_str(v)
                        .map_err(|e| format!("invalid [dimedb].headers value for `{k}`: {e}"))?;
                    headers.push((name, val));
                }
                Ok(Arc::new(DimeBackend {
                    #[cfg(feature = "dimedb")]
                    dir: cfg.dir.clone(),
                    #[cfg(feature = "dimedb")]
                    schema_toml: cfg.schema_toml.clone(),
                    #[cfg(feature = "dimedb")]
                    lock_toml: cfg.lock_toml.clone(),
                    expose_http: false,
                    http_token: None,
                    inner: BackendInner::Remote {
                        urls,
                        leader_idx: AtomicUsize::new(0),
                        headers,
                        client,
                    },
                }))
            }
        }
    }

    /// True if this backend is running in embedded Raft `mode = "cluster"`.
    pub fn is_cluster(&self) -> bool {
        #[cfg(feature = "dimedb")]
        {
            matches!(self.inner, BackendInner::Cluster { .. })
        }
        #[cfg(not(feature = "dimedb"))]
        {
            false
        }
    }

    /// True if this backend exposes the opt-in `/dimedb/*` HTTP endpoints for
    /// remote Unsworn clients (`mode = "remote"`).
    pub fn exposes_http(&self) -> bool {
        self.expose_http
    }

    /// Verifies the `Authorization: Bearer <token>` header against `http_token`
    /// in constant time. Returns `true` when no `http_token` is configured.
    pub fn verify_http_token(&self, auth_header: Option<&str>) -> bool {
        match &self.http_token {
            Some(expected) => auth_header
                .and_then(|h| h.strip_prefix("Bearer "))
                .is_some_and(|p| ct_eq(p.as_bytes(), expected.as_bytes())),
            None => true,
        }
    }

    /// Verifies the internal cluster forwarding token in constant time.
    pub fn verify_cluster_token(&self, provided: Option<&str>) -> bool {
        #[cfg(feature = "dimedb")]
        if let BackendInner::Cluster { auth_token, .. } = &self.inner {
            return match auth_token {
                Some(expected) => {
                    provided.is_some_and(|p| ct_eq(p.as_bytes(), expected.as_bytes()))
                }
                None => true,
            };
        }
        let _ = provided;
        false
    }

    /// Dispatches a virtual `dimedb` handler op (`cmd:<Name>`, `lookup`,
    /// `get:<table>`, `list:<table>`, `find:<table>:<field>`) with JSON input
    /// and returns `(http_status, json)`.
    pub async fn dispatch(&self, op: &str, input: &Value) -> Result<(u16, Value), DimeError> {
        match &self.inner {
            #[cfg(feature = "dimedb")]
            BackendInner::Embedded(eng) => dispatch_embedded(eng, op, input).await,
            #[cfg(feature = "dimedb")]
            BackendInner::Cluster {
                node,
                peer_urls,
                forward_to_leader,
                auth_token,
                client,
            } => {
                dispatch_cluster(
                    node,
                    peer_urls,
                    *forward_to_leader,
                    auth_token.as_deref(),
                    client,
                    op,
                    input,
                )
                .await
            }
            BackendInner::Remote {
                urls,
                leader_idx,
                headers,
                client,
            } => dispatch_remote_failover(urls, leader_idx, headers, client, op, input).await,
        }
    }

    /// Executes an op strictly on the local cluster node without forwarding
    /// (used by the internal `/_unsworn/dimedb/...` peer-forwarding endpoint).
    pub async fn dispatch_local(&self, op: &str, input: &Value) -> Result<(u16, Value), DimeError> {
        #[cfg(feature = "dimedb")]
        if let BackendInner::Cluster { node, .. } = &self.inner {
            return dispatch_cluster_local(node, op, input).await;
        }
        self.dispatch(op, input).await
    }
}

#[cfg(feature = "dimedb")]
fn build_options(cfg: &DimeDbConfig) -> Options {
    let mut opts = Options::default();
    opts.limits.retry_window_ms = cfg.retry_window.map(|d| d.as_millis() as u64);
    opts.limits.lookup_window_ms = cfg.lookup_window.map(|d| d.as_millis() as u64);
    opts.limits.max_rows = cfg.max_rows;
    opts.limits.max_request_ids = cfg.max_request_ids;
    opts.disk_limit = cfg.disk_limit;
    opts
}

#[cfg(feature = "dimedb")]
async fn dispatch_embedded(
    eng: &DynamicEngine,
    op: &str,
    input: &Value,
) -> Result<(u16, Value), DimeError> {
    if let Some(cmd_name) = op.strip_prefix("cmd:") {
        let req_id_val = input
            .get("request_id")
            .ok_or_else(|| DimeError::Client("missing required `request_id`".into()))?;
        let req_id = parse_request_id(req_id_val).map_err(DimeError::Client)?;
        let res = eng
            .call_json_async(cmd_name, req_id, input)
            .await
            .map_err(DimeError::Client)?;
        Ok((200, res))
    } else if op == "lookup" {
        let req_id_val = input
            .get("request_id")
            .ok_or_else(|| DimeError::Client("missing required `request_id`".into()))?;
        let req_id = parse_request_id(req_id_val).map_err(DimeError::Client)?;
        let res = eng
            .lookup_json_async(req_id)
            .await
            .map_err(DimeError::Client)?;
        Ok((200, res))
    } else if let Some(table_name) = op.strip_prefix("get:") {
        let key = input
            .get("key")
            .ok_or_else(|| DimeError::Client("missing required `key`".into()))?;
        let row = eng.get_json(table_name, key).map_err(DimeError::Client)?;
        Ok((
            200,
            match row {
                Some(r) => json!({ "found": true, "row": r }),
                None => json!({ "found": false, "row": null }),
            },
        ))
    } else if let Some(table_name) = op.strip_prefix("list:") {
        let cursor = input.get("cursor");
        let limit = input.get("limit").and_then(Value::as_u64).unwrap_or(0) as usize;
        let page = eng
            .list_json(table_name, cursor, limit)
            .map_err(DimeError::Client)?;
        Ok((200, page))
    } else if let Some(rest) = op.strip_prefix("find:") {
        let (table_name, field_name) = rest
            .split_once(':')
            .ok_or_else(|| DimeError::Client(format!("invalid dimedb find op `{op}`")))?;
        let value = input
            .get("value")
            .ok_or_else(|| DimeError::Client("missing required `value`".into()))?;
        let limit = input.get("limit").and_then(Value::as_u64).unwrap_or(0) as usize;
        let res = eng
            .find_json(table_name, field_name, value, limit)
            .map_err(DimeError::Client)?;
        Ok((200, res))
    } else {
        Err(DimeError::Client(format!("unknown dimedb op `{op}`")))
    }
}

#[cfg(feature = "dimedb")]
fn map_cluster_err(e: DynamicClusterError) -> DimeError {
    match e {
        DynamicClusterError::NotLeader(id) => DimeError::Unavailable(match id {
            Some(l) => format!("not leader (current leader is node {l})"),
            None => "no leader currently elected".into(),
        }),
        DynamicClusterError::Stopped => DimeError::Unavailable("consensus node has stopped".into()),
        DynamicClusterError::Invalid(s) => DimeError::Client(s),
    }
}

#[cfg(feature = "dimedb")]
async fn dispatch_cluster_local(
    node: &DynamicClusterNode,
    op: &str,
    input: &Value,
) -> Result<(u16, Value), DimeError> {
    if let Some(cmd_name) = op.strip_prefix("cmd:") {
        let req_id_val = input
            .get("request_id")
            .ok_or_else(|| DimeError::Client("missing required `request_id`".into()))?;
        let req_id = parse_request_id(req_id_val).map_err(DimeError::Client)?;
        let res = node
            .call_json_async(cmd_name, req_id, input)
            .await
            .map_err(map_cluster_err)?;
        Ok((200, res))
    } else if op == "lookup" {
        let req_id_val = input
            .get("request_id")
            .ok_or_else(|| DimeError::Client("missing required `request_id`".into()))?;
        let req_id = parse_request_id(req_id_val).map_err(DimeError::Client)?;
        let res = node
            .lookup_json_async(req_id)
            .await
            .map_err(map_cluster_err)?;
        Ok((200, res))
    } else if let Some(table_name) = op.strip_prefix("get:") {
        let key = input
            .get("key")
            .ok_or_else(|| DimeError::Client("missing required `key`".into()))?;
        let row = node
            .get_json_async(table_name, key)
            .await
            .map_err(map_cluster_err)?;
        Ok((
            200,
            match row {
                Some(r) => json!({ "found": true, "row": r }),
                None => json!({ "found": false, "row": null }),
            },
        ))
    } else if let Some(table_name) = op.strip_prefix("list:") {
        let cursor = input.get("cursor");
        let limit = input.get("limit").and_then(Value::as_u64).unwrap_or(0) as usize;
        let page = node
            .list_json_async(table_name, cursor, limit)
            .await
            .map_err(map_cluster_err)?;
        Ok((200, page))
    } else if let Some(rest) = op.strip_prefix("find:") {
        let (table_name, field_name) = rest
            .split_once(':')
            .ok_or_else(|| DimeError::Client(format!("invalid dimedb find op `{op}`")))?;
        let value = input
            .get("value")
            .ok_or_else(|| DimeError::Client("missing required `value`".into()))?;
        let limit = input.get("limit").and_then(Value::as_u64).unwrap_or(0) as usize;
        let res = node
            .find_json_async(table_name, field_name, value, limit)
            .await
            .map_err(map_cluster_err)?;
        Ok((200, res))
    } else {
        Err(DimeError::Client(format!("unknown dimedb op `{op}`")))
    }
}

#[cfg(feature = "dimedb")]
async fn dispatch_cluster(
    node: &DynamicClusterNode,
    peer_urls: &HashMap<u64, String>,
    forward_to_leader: bool,
    auth_token: Option<&str>,
    client: &HttpClient,
    op: &str,
    input: &Value,
) -> Result<(u16, Value), DimeError> {
    // Local reads in `Local` mode can run locally without leader; commands,
    // linearizable reads, and linearizable lookups go to the leader.
    let needs_leader = op.starts_with("cmd:")
        || (node.read_consistency() == ReadConsistency::Linearizable
            && (op == "lookup"
                || op.starts_with("get:")
                || op.starts_with("list:")
                || op.starts_with("find:")));

    if !needs_leader {
        return dispatch_cluster_local(node, op, input).await;
    }

    let deadline = Instant::now() + ELECTION_WAIT_MAX;
    loop {
        if node.is_leader() {
            match dispatch_cluster_local(node, op, input).await {
                Ok(res) => return Ok(res),
                Err(DimeError::Client(e)) => return Err(DimeError::Client(e)),
                Err(DimeError::Unavailable(_)) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }

        if let Some(leader_id) = node.leader_id()
            && forward_to_leader
            && let Some(leader_url) = peer_urls.get(&leader_id)
        {
            let mut headers = Vec::new();
            if let Some(tok) = auth_token
                && let Ok(val) = HeaderValue::from_str(tok)
            {
                headers.push((HeaderName::from_static(CLUSTER_TOKEN_HEADER), val));
            }
            match post_dimedb_http(leader_url, "_unsworn/dimedb", &headers, client, op, input).await
            {
                Ok((status, val)) if status != 503 => return Ok((status, val)),
                _ if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    continue;
                }
                Ok((status, val)) => return Ok((status, val)),
                Err(e) => return Err(e),
            }
        }

        if Instant::now() >= deadline {
            return Err(DimeError::Unavailable(match node.leader_id() {
                Some(id) => format!("not leader (current leader is node {id})"),
                None => "no leader currently elected".into(),
            }));
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn op_to_path(prefix: &str, base_url: &str, op: &str) -> Result<String, DimeError> {
    if let Some(cmd) = op.strip_prefix("cmd:") {
        Ok(format!("{base_url}/{prefix}/cmd/{cmd}"))
    } else if op == "lookup" {
        Ok(format!("{base_url}/{prefix}/lookup"))
    } else if let Some(table) = op.strip_prefix("get:") {
        Ok(format!("{base_url}/{prefix}/get/{table}"))
    } else if let Some(table) = op.strip_prefix("list:") {
        Ok(format!("{base_url}/{prefix}/list/{table}"))
    } else if let Some(rest) = op.strip_prefix("find:") {
        let (table, field) = rest
            .split_once(':')
            .ok_or_else(|| DimeError::Client(format!("invalid dimedb find op `{op}`")))?;
        Ok(format!("{base_url}/{prefix}/find/{table}/{field}"))
    } else {
        Err(DimeError::Client(format!("unknown dimedb op `{op}`")))
    }
}

/// Parses an internal `/_unsworn/dimedb/...` path back into a virtual op string.
pub fn parse_internal_path(path: &str) -> Option<String> {
    parse_prefixed_path("/_unsworn/dimedb/", path)
}

/// Parses an opt-in remote-client `/dimedb/...` path back into a virtual op string.
pub fn parse_http_path(path: &str) -> Option<String> {
    parse_prefixed_path("/dimedb/", path)
}

fn parse_prefixed_path(prefix: &str, path: &str) -> Option<String> {
    let rest = path.strip_prefix(prefix)?;
    if let Some(cmd) = rest.strip_prefix("cmd/")
        && !cmd.is_empty()
        && !cmd.contains('/')
    {
        return Some(format!("cmd:{cmd}"));
    }
    if rest == "lookup" {
        return Some("lookup".into());
    }
    if let Some(table) = rest.strip_prefix("get/")
        && !table.is_empty()
        && !table.contains('/')
    {
        return Some(format!("get:{table}"));
    }
    if let Some(table) = rest.strip_prefix("list/")
        && !table.is_empty()
        && !table.contains('/')
    {
        return Some(format!("list:{table}"));
    }
    if let Some(sub) = rest.strip_prefix("find/")
        && let Some((table, field)) = sub.split_once('/')
        && !table.is_empty()
        && !field.is_empty()
        && !field.contains('/')
    {
        return Some(format!("find:{table}:{field}"));
    }
    None
}

async fn post_dimedb_http(
    base_url: &str,
    prefix: &str,
    headers: &[(HeaderName, HeaderValue)],
    client: &HttpClient,
    op: &str,
    input: &Value,
) -> Result<(u16, Value), DimeError> {
    let path = op_to_path(prefix, base_url, op)?;
    let body = serde_json::to_vec(input).map_err(|e| DimeError::Client(e.to_string()))?;
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(&path)
        .header("content-type", "application/json");
    for (name, val) in headers {
        builder = builder.header(name, val);
    }
    let req = builder
        .body(full(Bytes::from(body)))
        .map_err(|_| DimeError::Client("invalid remote dimedb request".to_string()))?;
    let resp = client.request(req).await.map_err(|e| {
        tracing::warn!(op, error = %e, "remote dimedb request failed");
        DimeError::Unavailable("remote dimedb request failed".to_string())
    })?;
    let status = resp.status().as_u16();
    let bytes = Limited::new(resp.into_body(), MAX_REMOTE_RESPONSE_BYTES)
        .collect()
        .await
        .map_err(|e| {
            tracing::warn!(op, status, error = %e, "reading remote dimedb response failed");
            DimeError::Unavailable(
                "remote dimedb response unreadable or exceeded size limit".to_string(),
            )
        })?
        .to_bytes();
    let json: Value = serde_json::from_slice(&bytes).map_err(|e| {
        tracing::warn!(op, status, error = %e, "invalid JSON from remote dimedb");
        DimeError::Unavailable("invalid JSON response from remote dimedb".to_string())
    })?;
    Ok((status, json))
}

async fn dispatch_remote_failover(
    urls: &[String],
    leader_idx: &AtomicUsize,
    headers: &[(HeaderName, HeaderValue)],
    client: &HttpClient,
    op: &str,
    input: &Value,
) -> Result<(u16, Value), DimeError> {
    let start = leader_idx.load(Ordering::Relaxed) % urls.len();
    let mut last_err = DimeError::Unavailable("no remote dimedb urls configured".into());
    for offset in 0..urls.len() {
        let idx = (start + offset) % urls.len();
        match post_dimedb_http(&urls[idx], "dimedb", headers, client, op, input).await {
            Ok((status, val)) if status != 503 && status != 307 => {
                leader_idx.store(idx, Ordering::Relaxed);
                return Ok((status, val));
            }
            Ok((status, val)) => {
                if offset + 1 == urls.len() {
                    return Ok((status, val));
                }
                last_err = DimeError::Unavailable(format!("remote dimedb returned HTTP {status}"));
            }
            Err(DimeError::Client(e)) => return Err(DimeError::Client(e)),
            Err(e) => {
                last_err = e;
            }
        }
    }
    Err(last_err)
}
