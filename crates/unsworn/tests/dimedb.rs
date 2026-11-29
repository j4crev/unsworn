//! End-to-end integration tests for `[dimedb]` inside `unsworn`:
//! - Automatic MCP 2026-07-28 tool discovery (`tools/list`)
//! - At-most-once mutating MCP tools (`dimedb_create_account`, `dimedb_debit`)
//!   with retry deduplication on identical `request_id`
//! - Built-in `dimedb_lookup` and `dimedb_get_<table>` read-only MCP tools
//! - Automatic `ctx.call` function registration (`dimedb.*`)

use std::fs;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Method, Request};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};
use tempfile::TempDir;

const DIME_SCHEMA: &str = r#"
[app]
name = "Wallet"
version = 1

[[tables]]
name = "accounts"
tag = 3
key = "u64"
fields = [
  { name = "balance", type = "u64" },
  { name = "credited", type = "u64" },
  { name = "debited", type = "u64" },
]

[[commands]]
name = "CreateAccount"
tag = 2
fields = [
  { name = "account", type = "u64" },
  { name = "balance", type = "u64" },
]

[[commands]]
name = "Debit"
tag = 6
fields = [
  { name = "account", type = "u64" },
  { name = "amount", type = "u64" },
]

[[replies]]
name = "Ok"
tag = 1

[[replies]]
name = "Balance"
tag = 3
fields = [{ name = "balance", type = "u64" }]

[[replies]]
name = "Insufficient"
tag = 9
fields = [{ name = "balance", type = "u64" }]
"#;

fn free_port() -> u16 {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};

    static USED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    let used = USED.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = used.lock().unwrap();
    let mut held = Vec::new();
    loop {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        if guard.insert(port) {
            return port;
        }
        held.push(listener);
    }
}

#[cfg(feature = "dimedb")]
fn guest_wasm_bytes() -> &'static [u8] {
    // Pre-built from `dimedb/wasm/guest-rules` (v0.1.0) so `cargo test` needs
    // neither a sibling `dimedb` checkout nor the `wasm32-unknown-unknown` target.
    include_bytes!("fixtures/dimedb_wallet_rules.wasm")
}

struct ServerGuard(Child);
impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn post_mcp(url: &str, method: &str, tool: Option<&str>, mut body: Value) -> (u16, Value) {
    if let Some(params) = body.get_mut("params").and_then(Value::as_object_mut) {
        params.insert(
            "_meta".into(),
            json!({
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": { "name": "test-agent", "version": "1.0" },
                "io.modelcontextprotocol/clientCapabilities": {}
            }),
        );
    }
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", method);
    if let Some(t) = tool {
        builder = builder.header("mcp-name", t);
    }
    let req = builder
        .body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
        .unwrap();
    let resp = client.request(req).await.expect("mcp request");
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let val: Value = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "invalid JSON ({status}): {e}: {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, val)
}

async fn wait_health(port: u16) {
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let url = format!("http://127.0.0.1:{port}/_unsworn/health");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let req = Request::builder()
            .method(Method::GET)
            .uri(&url)
            .body(Full::new(Bytes::new()))
            .unwrap();
        if let Ok(resp) = client.request(req).await
            && resp.status().is_success()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("unsworn server did not become healthy on port {port}");
}

#[cfg(feature = "dimedb")]
#[tokio::test]
async fn dimedb_mcp_tools_at_most_once_and_lookup() {
    let tmp = TempDir::new().unwrap();
    let port = free_port();
    fs::write(tmp.path().join("dimedb.toml"), DIME_SCHEMA).unwrap();
    fs::write(tmp.path().join("rules.wasm"), guest_wasm_bytes()).unwrap();
    fs::write(
        tmp.path().join("unsworn.toml"),
        format!(
            r#"
[server]
listen = "127.0.0.1:{port}"

[dimedb]
mode = "embedded"
schema = "dimedb.toml"
rules = "rules.wasm"
dir = "data/wallet"

[mcp]
path = "/mcp"
name = "wallet-mcp"
auth = "none"
"#
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_unsworn");
    let child = Command::new(bin)
        .current_dir(tmp.path())
        .args(["serve", "--no-build"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn unsworn serve");
    let _guard = ServerGuard(child);
    wait_health(port).await;

    let mcp_url = format!("http://127.0.0.1:{port}/mcp");

    // 1. tools/list exposes commands, lookup, and table reads automatically.
    let (status, list_resp) = post_mcp(
        &mcp_url,
        "tools/list",
        None,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(status, 200, "list_resp={list_resp}");
    let tool_names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        tool_names.contains(&"dimedb_create_account"),
        "{tool_names:?}"
    );
    assert!(tool_names.contains(&"dimedb_debit"), "{tool_names:?}");
    assert!(tool_names.contains(&"dimedb_lookup"), "{tool_names:?}");
    assert!(
        tool_names.contains(&"dimedb_get_accounts"),
        "{tool_names:?}"
    );

    // Helper to extract parsed tool JSON from MCP `tools/call` result.
    let parse_tool_json = |resp: &Value| -> Value {
        if let Some(sc) = resp["result"].get("structuredContent") {
            return sc.clone();
        }
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    };

    // 2. CreateAccount via MCP tool.
    let (_, create_resp) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_create_account"),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "dimedb_create_account",
                "arguments": {
                    "request_id": "01937000-0000-7000-8000-000000000001",
                    "account": 7,
                    "balance": 150
                }
            }
        }),
    )
    .await;
    assert_eq!(
        parse_tool_json(&create_resp),
        json!({ "outcome": "done", "reply": { "kind": "Ok" } })
    );

    // 3. Debit 30 via MCP tool (150 -> 120).
    let debit_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "dimedb_debit",
            "arguments": {
                "request_id": "01937000-0000-7000-8000-000000000002",
                "account": 7,
                "amount": 30
            }
        }
    });
    let (_, debit_resp) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_debit"),
        debit_req.clone(),
    )
    .await;
    assert_eq!(
        parse_tool_json(&debit_resp),
        json!({ "outcome": "done", "reply": { "kind": "Balance", "balance": 120 } })
    );

    // 4. Retry the EXACT SAME debit request_id -> must NOT double-debit!
    let (_, retry_resp) = post_mcp(&mcp_url, "tools/call", Some("dimedb_debit"), debit_req).await;
    assert_eq!(
        parse_tool_json(&retry_resp),
        json!({ "outcome": "done", "reply": { "kind": "Balance", "balance": 120 } })
    );

    // 5. Look up the applied request_id via `dimedb_lookup`.
    let (_, lookup_resp) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_lookup"),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "dimedb_lookup",
                "arguments": { "request_id": "01937000-0000-7000-8000-000000000002" }
            }
        }),
    )
    .await;
    assert_eq!(
        parse_tool_json(&lookup_resp),
        json!({ "state": "applied", "reply": { "kind": "Balance", "balance": 120 } })
    );

    // 6. Look up an unseen request_id -> not_applied, retryable: true.
    let (_, unseen_resp) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_lookup"),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "dimedb_lookup",
                "arguments": { "request_id": "01937000-0000-7000-8000-000000000099" }
            }
        }),
    )
    .await;
    assert_eq!(
        parse_tool_json(&unseen_resp),
        json!({ "state": "not_applied", "retryable": true })
    );

    // 7. Read account 7 via `dimedb_get_accounts` -> balance is 120 (not 90!).
    let (_, get_resp) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_get_accounts"),
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "dimedb_get_accounts",
                "arguments": { "key": 7 }
            }
        }),
    )
    .await;
    assert_eq!(
        parse_tool_json(&get_resp),
        json!({
            "found": true,
            "row": { "balance": 120, "credited": 150, "debited": 30 }
        })
    );
}

#[tokio::test]
async fn dimedb_remote_mode_forwards_mcp_tools_over_http() {
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener as TokioListener;

    // Tiny mock remote dimeDB HTTP server.
    let listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
    let remote_port = listener.local_addr().unwrap().port();
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    let path = req.uri().path().to_string();
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    let input: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
                    let out = match path.as_str() {
                        "/dimedb/cmd/Debit" => json!({
                            "outcome": "done",
                            "reply": { "kind": "Balance", "balance": 70 },
                            "echo_req_id": input["request_id"],
                        }),
                        "/dimedb/lookup" => json!({
                            "state": "applied",
                            "reply": { "kind": "Balance", "balance": 70 },
                        }),
                        "/dimedb/get/accounts" => json!({
                            "found": true,
                            "row": { "balance": 70, "credited": 100, "debited": 30 },
                        }),
                        _ => json!({ "error": format!("unexpected path {path}") }),
                    };
                    Ok::<_, std::convert::Infallible>(
                        http::Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(Full::new(Bytes::from(serde_json::to_vec(&out).unwrap())))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let port = free_port();
    fs::write(tmp.path().join("dimedb.toml"), DIME_SCHEMA).unwrap();
    fs::write(
        tmp.path().join("unsworn.toml"),
        format!(
            r#"
[server]
listen = "127.0.0.1:{port}"

[dimedb]
mode = "remote"
schema = "dimedb.toml"
url = "http://127.0.0.1:{remote_port}"

[mcp]
path = "/mcp"
name = "wallet-remote-mcp"
auth = "none"
"#
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_unsworn");
    let child = Command::new(bin)
        .current_dir(tmp.path())
        .args(["serve", "--no-build"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn unsworn serve");
    let _guard = ServerGuard(child);
    wait_health(port).await;

    let mcp_url = format!("http://127.0.0.1:{port}/mcp");
    let parse_tool_json = |resp: &Value| -> Value {
        if let Some(sc) = resp["result"].get("structuredContent") {
            return sc.clone();
        }
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    };

    let (_, resp) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_debit"),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "dimedb_debit",
                "arguments": {
                    "request_id": "01937000-0000-7000-8000-000000000077",
                    "account": 7,
                    "amount": 30
                }
            }
        }),
    )
    .await;
    let parsed = parse_tool_json(&resp);
    assert_eq!(parsed["outcome"], "done");
    assert_eq!(parsed["reply"]["balance"], 70);
    assert_eq!(
        parsed["echo_req_id"],
        "01937000-0000-7000-8000-000000000077"
    );

    let (_, lookup_resp) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_lookup"),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "dimedb_lookup",
                "arguments": { "request_id": "01937000-0000-7000-8000-000000000077" }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_json(&lookup_resp)["state"], "applied");

    server_task.abort();
}

#[cfg(feature = "dimedb")]
#[tokio::test]
async fn dimedb_auto_lock_list_and_secondary_index_find() {
    let tmp = TempDir::new().unwrap();
    let port = free_port();

    // Schema with `indexes = ["balance"]` and explicit tags matching the fixture wasm.
    let schema_with_index = r#"
[app]
name = "Wallet"
version = 1

[[tables]]
name = "accounts"
tag = 3
key = "u64"
fields = [
  { name = "balance", type = "u64" },
  { name = "credited", type = "u64" },
  { name = "debited", type = "u64" },
]
indexes = ["balance"]

[[commands]]
name = "CreateAccount"
tag = 2
fields = [
  { name = "account", type = "u64" },
  { name = "balance", type = "u64" },
]

[[replies]]
name = "Ok"
tag = 1
"#;
    fs::write(tmp.path().join("dimedb.toml"), schema_with_index).unwrap();
    fs::write(tmp.path().join("rules.wasm"), guest_wasm_bytes()).unwrap();
    fs::write(
        tmp.path().join("unsworn.toml"),
        format!(
            r#"
[server]
listen = "127.0.0.1:{port}"

[mcp]
path = "/mcp"
name = "wallet-mcp"

[dimedb]
schema = "dimedb.toml"
rules = "rules.wasm"
"#
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_unsworn");
    let child = Command::new(bin)
        .current_dir(tmp.path())
        .args(["serve", "--no-build"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn unsworn serve");
    let _guard = ServerGuard(child);
    wait_health(port).await;

    // 1. Verify dimedb.lock was auto-created on disk.
    let lock_path = tmp.path().join("dimedb.lock");
    assert!(lock_path.exists(), "unsworn should auto-create dimedb.lock");
    let lock_text = fs::read_to_string(&lock_path).unwrap();
    assert!(lock_text.contains("accounts = 3"));

    let mcp_url = format!("http://127.0.0.1:{port}/mcp");
    let parse_tool_json = |resp: &Value| -> Value {
        if let Some(sc) = resp["result"].get("structuredContent") {
            return sc.clone();
        }
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    };

    // 2. Verify list & secondary-index find tools are exposed in tools/list.
    let (_, list_resp) = post_mcp(
        &mcp_url,
        "tools/list",
        None,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    let tool_names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"dimedb_list_accounts"));
    assert!(tool_names.contains(&"dimedb_find_accounts_by_balance"));

    // 3. Seed 3 accounts.
    for (i, (acct, bal)) in [(1u64, 500u64), (2, 250), (3, 500)].into_iter().enumerate() {
        let (_, r) = post_mcp(
            &mcp_url,
            "tools/call",
            Some("dimedb_create_account"),
            json!({
                "jsonrpc": "2.0",
                "id": i + 2,
                "method": "tools/call",
                "params": {
                    "name": "dimedb_create_account",
                    "arguments": {
                        "request_id": acct,
                        "account": acct,
                        "balance": bal
                    }
                }
            }),
        )
        .await;
        assert_eq!(parse_tool_json(&r)["outcome"], "done");
    }

    // 4. Paginate with dimedb_list_accounts.
    let (_, p1) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_list_accounts"),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "dimedb_list_accounts", "arguments": { "limit": 2 } }
        }),
    )
    .await;
    let p1_json = parse_tool_json(&p1);
    assert_eq!(p1_json["rows"].as_array().unwrap().len(), 2);
    assert_eq!(p1_json["next_cursor"], 2);

    let (_, p2) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_list_accounts"),
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "dimedb_list_accounts",
                "arguments": { "cursor": p1_json["next_cursor"], "limit": 2 }
            }
        }),
    )
    .await;
    let p2_json = parse_tool_json(&p2);
    assert_eq!(p2_json["rows"].as_array().unwrap().len(), 1);
    assert_eq!(p2_json["rows"][0]["key"], 3);
    assert!(p2_json["next_cursor"].is_null());

    // 5. Query secondary index with dimedb_find_accounts_by_balance.
    let (_, find_resp) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_find_accounts_by_balance"),
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "dimedb_find_accounts_by_balance",
                "arguments": { "value": 500 }
            }
        }),
    )
    .await;
    let find_json = parse_tool_json(&find_resp);
    let matches = find_json["rows"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0]["key"], 1);
    assert_eq!(matches[1]["key"], 3);
}

#[cfg(feature = "dimedb")]
#[tokio::test]
async fn cluster_mode_transparent_forwarding_and_rpo_zero_failover() {
    let parse_tool_json = |resp: &Value| -> Value {
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("expected MCP tool text content, got: {resp}"));
        serde_json::from_str(text).expect("tool JSON")
    };
    let http_ports = [free_port(), free_port(), free_port()];
    let raft_ports = [free_port(), free_port(), free_port()];
    let dirs = [
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    ];

    let mut guards: Vec<Option<ServerGuard>> = Vec::new();
    for i in 0..3 {
        let node_id = (i + 1) as u64;
        fs::write(dirs[i].path().join("dimedb.toml"), DIME_SCHEMA).unwrap();
        fs::write(dirs[i].path().join("wallet.wasm"), guest_wasm_bytes()).unwrap();
        let mut peers_toml = String::new();
        for j in 0..3 {
            if i == j {
                continue;
            }
            peers_toml.push_str(&format!(
                "{{ id = {}, addr = \"127.0.0.1:{}\", url = \"http://127.0.0.1:{}\" }}, ",
                j + 1,
                raft_ports[j],
                http_ports[j]
            ));
        }
        let cfg = format!(
            r#"
[server]
listen = "127.0.0.1:{http}"

[mcp]
path = "/mcp"
name = "wallet-cluster-mcp"
auth = "none"

[dimedb]
mode = "cluster"
schema = "dimedb.toml"
rules = "wallet.wasm"
dir = "data/dimedb"

[dimedb.cluster]
node_id = {node_id}
listen = "127.0.0.1:{raft}"
auth_token = "test-cluster-secret"
peers = [{peers_toml}]
"#,
            http = http_ports[i],
            raft = raft_ports[i],
        );
        fs::write(dirs[i].path().join("unsworn.toml"), cfg).unwrap();

        let child = Command::new(env!("CARGO_BIN_EXE_unsworn"))
            .current_dir(dirs[i].path())
            .args(["serve", "--no-build"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn unsworn cluster node");
        guards.push(Some(ServerGuard(child)));
    }

    // Wait for all 3 HTTP servers to accept connections.
    for port in http_ports {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "node on port {port} did not start"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    let mcp_urls: Vec<String> = http_ports
        .iter()
        .map(|p| format!("http://127.0.0.1:{p}/mcp"))
        .collect();

    // 1. Create account via node 1 (automatically forwards to leader if node 1 is a follower).
    //    Retry briefly in case initial Raft leader election takes > ELECTION_WAIT_MAX on a busy runner.
    let create_deadline = Instant::now() + Duration::from_secs(10);
    let r1 = loop {
        let (status, resp) = post_mcp(
            &mcp_urls[0],
            "tools/call",
            Some("dimedb_create_account"),
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "dimedb_create_account",
                    "arguments": { "request_id": 1001, "account": 7, "balance": 200 }
                }
            }),
        )
        .await;
        if status == 200 && resp["result"]["isError"] != json!(true) {
            break resp;
        }
        assert!(
            Instant::now() < create_deadline,
            "create failed after waiting for cluster election (status={status}): {resp}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(parse_tool_json(&r1)["outcome"], "done");

    // 2. Debit via node 2 (proves follower->leader forwarding works seamlessly).
    let (status, r2) = post_mcp(
        &mcp_urls[1],
        "tools/call",
        Some("dimedb_debit"),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "dimedb_debit",
                "arguments": { "request_id": 1002, "account": 7, "amount": 50 }
            }
        }),
    )
    .await;
    assert_eq!(status, 200, "debit failed: {r2}");
    let r2_json = parse_tool_json(&r2);
    assert_eq!(r2_json["outcome"], "done");
    assert_eq!(r2_json["reply"]["balance"], 150);

    // 3. Kill node 1 abruptly (may be leader or follower) -> surviving 2-node quorum stays live!
    guards[0].take();

    // 4. Retry request_id=1002 on node 2 -> must return cached balance 150 (RPO=0, no double-debit!).
    //    Retry briefly in case node 1 was the leader and the surviving 2-node quorum is still electing a new leader.
    let failover_deadline = Instant::now() + Duration::from_secs(10);
    let r3 = loop {
        let (status, resp) = post_mcp(
            &mcp_urls[1],
            "tools/call",
            Some("dimedb_debit"),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "dimedb_debit",
                    "arguments": { "request_id": 1002, "account": 7, "amount": 50 }
                }
            }),
        )
        .await;
        if status == 200 && resp["result"]["isError"] != json!(true) {
            break resp;
        }
        assert!(
            Instant::now() < failover_deadline,
            "retry after failover failed while waiting for new leader (status={status}): {resp}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let r3_json = parse_tool_json(&r3);
    assert_eq!(r3_json["outcome"], "done");
    assert_eq!(r3_json["reply"]["balance"], 150);

    // 5. Commit a new debit on node 3 and read it back linearizably!
    let (status, r4) = post_mcp(
        &mcp_urls[2],
        "tools/call",
        Some("dimedb_debit"),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "dimedb_debit",
                "arguments": { "request_id": 1003, "account": 7, "amount": 25 }
            }
        }),
    )
    .await;
    assert_eq!(status, 200, "new debit after failover failed: {r4}");
    assert_eq!(parse_tool_json(&r4)["reply"]["balance"], 125);

    let (status, g) = post_mcp(
        &mcp_urls[2],
        "tools/call",
        Some("dimedb_get_accounts"),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "dimedb_get_accounts",
                "arguments": { "key": 7 }
            }
        }),
    )
    .await;
    assert_eq!(status, 200, "get after failover failed: {g}");
    let g_json = parse_tool_json(&g);
    assert_eq!(g_json["found"], true);
    assert_eq!(g_json["row"]["balance"], 125);
}

#[tokio::test]
async fn dimedb_remote_mode_multi_url_failover() {
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener as TokioTcpListener;

    // Mock node 1: returns 503 (simulating a follower / unavailable node).
    let listener1 = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
    let port1 = listener1.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener1.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let svc = service_fn(|_req| async {
                    Ok::<_, std::convert::Infallible>(
                        http::Response::builder()
                            .status(503)
                            .header("content-type", "application/json")
                            .body(Full::new(Bytes::from_static(br#"{"error":"not leader"}"#)))
                            .unwrap(),
                    )
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    // Mock node 2: healthy leader returning 200.
    let listener2 = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
    let port2 = listener2.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener2.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let svc = service_fn(|_req| async {
                    Ok::<_, std::convert::Infallible>(
                        http::Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(Full::new(Bytes::from_static(
                                br#"{"outcome":"done","reply":{"kind":"Balance","balance":42}}"#,
                            )))
                            .unwrap(),
                    )
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let http_port = free_port();
    fs::write(tmp.path().join("dimedb.toml"), DIME_SCHEMA).unwrap();
    fs::write(
        tmp.path().join("unsworn.toml"),
        format!(
            r#"
[server]
listen = "127.0.0.1:{http_port}"

[mcp]
path = "/mcp"
name = "wallet-remote-failover-mcp"
auth = "none"

[dimedb]
mode = "remote"
schema = "dimedb.toml"
urls = ["http://127.0.0.1:{port1}", "http://127.0.0.1:{port2}"]
"#
        ),
    )
    .unwrap();

    let child = Command::new(env!("CARGO_BIN_EXE_unsworn"))
        .current_dir(tmp.path())
        .args(["serve", "--no-build"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn unsworn remote failover server");
    let _guard = ServerGuard(child);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if std::net::TcpStream::connect(("127.0.0.1", http_port)).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "unsworn did not start");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let mcp_url = format!("http://127.0.0.1:{http_port}/mcp");
    let (status, resp) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_debit"),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "dimedb_debit",
                "arguments": { "request_id": 77, "account": 1, "amount": 8 }
            }
        }),
    )
    .await;
    assert_eq!(status, 200, "remote multi-url failover failed: {resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let val: Value = serde_json::from_str(text).unwrap();
    assert_eq!(val["outcome"], "done");
    assert_eq!(val["reply"]["balance"], 42);
}

#[cfg(feature = "dimedb")]
#[tokio::test]
async fn dimedb_declarative_preset_output_schema_and_expose_http() {
    let parse_tool_json = |resp: &Value| -> Value {
        if let Some(sc) = resp["result"].get("structuredContent") {
            return sc.clone();
        }
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    };

    // 1. Stateful Unsworn node using ONLY `preset = "ledger"` (no .wasm, no .rs!)
    //    and `expose_http = true` with a bearer token.
    let state_dir = TempDir::new().unwrap();
    let state_port = free_port();
    let preset_schema = r#"
[app]
name = "Wallet"
version = 1
preset = "ledger"
"#;
    fs::write(state_dir.path().join("dimedb.toml"), preset_schema).unwrap();
    fs::write(
        state_dir.path().join("unsworn.toml"),
        format!(
            r#"
[server]
listen = "127.0.0.1:{state_port}"

[dimedb]
mode = "embedded"
schema = "dimedb.toml"
dir = "data/wallet"
expose_http = true
http_token = "super-secret-token"

[mcp]
path = "/mcp"
name = "wallet-preset-mcp"
auth = "none"
"#
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_unsworn");
    let state_child = Command::new(bin)
        .current_dir(state_dir.path())
        .args(["serve", "--no-build"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn stateful preset unsworn");
    let _state_guard = ServerGuard(state_child);
    wait_health(state_port).await;

    // 2. Verify MCP `tools/list` exposes `outputSchema` derived from preset replies & tables.
    let state_mcp = format!("http://127.0.0.1:{state_port}/mcp");
    let (status, list_resp) = post_mcp(
        &state_mcp,
        "tools/list",
        None,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(status, 200);
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    let debit_tool = tools
        .iter()
        .find(|t| t["name"] == "dimedb_debit")
        .expect("dimedb_debit tool");
    assert!(
        debit_tool["outputSchema"]["properties"]["outcome"].is_object(),
        "expected typed outputSchema on dimedb_debit: {debit_tool}"
    );
    let get_tool = tools
        .iter()
        .find(|t| t["name"] == "dimedb_get_accounts")
        .expect("dimedb_get_accounts tool");
    assert!(
        get_tool["outputSchema"]["properties"]["found"].is_object(),
        "expected typed outputSchema on dimedb_get_accounts: {get_tool}"
    );

    // 3. Spin up a second stateless `mode = "remote"` Unsworn node talking to the
    //    real stateful node over `/dimedb/*` with bearer auth.
    let remote_dir = TempDir::new().unwrap();
    let remote_port = free_port();
    fs::write(remote_dir.path().join("dimedb.toml"), preset_schema).unwrap();
    fs::write(
        remote_dir.path().join("unsworn.toml"),
        format!(
            r#"
[server]
listen = "127.0.0.1:{remote_port}"

[dimedb]
mode = "remote"
schema = "dimedb.toml"
url = "http://127.0.0.1:{state_port}"
headers = {{ Authorization = "Bearer super-secret-token" }}

[mcp]
path = "/mcp"
name = "wallet-remote-mcp"
auth = "none"
"#
        ),
    )
    .unwrap();

    let remote_child = Command::new(bin)
        .current_dir(remote_dir.path())
        .args(["serve", "--no-build"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn remote unsworn");
    let _remote_guard = ServerGuard(remote_child);
    wait_health(remote_port).await;

    let remote_mcp = format!("http://127.0.0.1:{remote_port}/mcp");

    // Create account + debit through the remote node -> hits real stateful node.
    let (_, r1) = post_mcp(
        &remote_mcp,
        "tools/call",
        Some("dimedb_create_account"),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "dimedb_create_account",
                "arguments": { "request_id": 1, "account": 10, "balance": 200 }
            }
        }),
    )
    .await;
    assert_eq!(
        parse_tool_json(&r1),
        json!({ "outcome": "done", "reply": { "kind": "Ok" } })
    );

    let (_, r2) = post_mcp(
        &remote_mcp,
        "tools/call",
        Some("dimedb_debit"),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "dimedb_debit",
                "arguments": { "request_id": 2, "account": 10, "amount": 45 }
            }
        }),
    )
    .await;
    assert_eq!(
        parse_tool_json(&r2),
        json!({ "outcome": "done", "reply": { "kind": "Balance", "balance": 155 } })
    );

    let (_, r3) = post_mcp(
        &remote_mcp,
        "tools/call",
        Some("dimedb_get_accounts"),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "dimedb_get_accounts",
                "arguments": { "key": 10 }
            }
        }),
    )
    .await;
    assert_eq!(
        parse_tool_json(&r3),
        json!({ "found": true, "row": { "balance": 155, "credited": 200, "debited": 45 } })
    );

    // 4. Verify unauthorized direct POST to `/dimedb/get/accounts` returns 401.
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let unauth_req = Request::builder()
        .method(Method::POST)
        .uri(format!("http://127.0.0.1:{state_port}/dimedb/get/accounts"))
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(r#"{"key":10}"#)))
        .unwrap();
    let unauth_resp = client.request(unauth_req).await.unwrap();
    assert_eq!(unauth_resp.status().as_u16(), 401);
}

#[cfg(feature = "dimedb")]
#[tokio::test]
async fn dimedb_single_file_rust_rules_auto_compile_and_run() {
    let has_wasm_target = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .is_ok_and(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|l| l.trim() == "wasm32-unknown-unknown")
        });
    if !has_wasm_target {
        eprintln!(
            "skipping dimedb_single_file_rust_rules_auto_compile_and_run: wasm32-unknown-unknown target not installed"
        );
        return;
    }

    let parse_tool_json = |resp: &Value| -> Value {
        if let Some(sc) = resp["result"].get("structuredContent") {
            return sc.clone();
        }
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    };

    let tmp = TempDir::new().unwrap();
    let port = free_port();

    // Schema with one declarative command (CreateAccount) and one custom command (BonusDebit)
    // handled by a single plain `.rs` file (no Cargo.toml, no #![no_std]).
    fs::write(
        tmp.path().join("dimedb.toml"),
        r#"
[app]
name = "TieredWallet"
version = 1

[[tables]]
name = "accounts"
key = "u64"
fields = [{ name = "balance", type = "u64" }]

[[commands]]
name = "CreateAccount"
fields = [
  { name = "account", type = "u64" },
  { name = "balance", type = "u64" },
]
[commands.rule]
put = [{ table = "accounts", key = "cmd.account", set = { balance = "cmd.balance" } }]
reply = { kind = "Ok" }

[[commands]]
name = "BonusDebit"
fields = [
  { name = "account", type = "u64" },
  { name = "amount", type = "u64" },
]

[[replies]]
name = "Ok"

[[replies]]
name = "Balance"
fields = [{ name = "balance", type = "u64" }]

[[replies]]
name = "Insufficient"
"#,
    )
    .unwrap();

    fs::write(
        tmp.path().join("rules.rs"),
        r#"
fn check(db: &mut Db, cmd: Command, _now_ms: u64) -> Verdict<Reply> {
    match cmd {
        Command::BonusDebit { account, amount } => {
            let Some(old) = db.accounts.get(&account) else {
                return Verdict::Reject(Reply::Insufficient);
            };
            // Custom rule: 1-unit cashback on every debit!
            let net = amount.saturating_sub(1);
            match old.balance.checked_sub(net) {
                Some(balance) => {
                    db.accounts.put(&account, &Account { balance });
                    Verdict::Accept(Reply::Balance { balance })
                }
                None => Verdict::Reject(Reply::Insufficient),
            }
        }
        _ => Verdict::Reject(Reply::Insufficient),
    }
}
"#,
    )
    .unwrap();

    fs::write(
        tmp.path().join("unsworn.toml"),
        format!(
            r#"
[server]
listen = "127.0.0.1:{port}"

[dimedb]
mode = "embedded"
schema = "dimedb.toml"
rules = "rules.rs"
dir = "data/tiered"

[mcp]
path = "/mcp"
name = "tiered-mcp"
auth = "none"
"#
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_unsworn");
    let child = Command::new(bin)
        .current_dir(tmp.path())
        .args(["serve", "--no-build"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn unsworn with rules.rs");
    let _guard = ServerGuard(child);
    wait_health(port).await;

    let mcp_url = format!("http://127.0.0.1:{port}/mcp");

    // 1. Declarative command runs natively in Rust.
    let (_, r1) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_create_account"),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "dimedb_create_account",
                "arguments": { "request_id": 1, "account": 5, "balance": 100 }
            }
        }),
    )
    .await;
    assert_eq!(
        parse_tool_json(&r1),
        json!({ "outcome": "done", "reply": { "kind": "Ok" } })
    );

    // 2. Custom command falls back to the auto-compiled `rules.rs` Wasm module!
    let (_, r2) = post_mcp(
        &mcp_url,
        "tools/call",
        Some("dimedb_bonus_debit"),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "dimedb_bonus_debit",
                "arguments": { "request_id": 2, "account": 5, "amount": 20 }
            }
        }),
    )
    .await;
    assert_eq!(
        parse_tool_json(&r2),
        json!({ "outcome": "done", "reply": { "kind": "Balance", "balance": 81 } })
    );
}
