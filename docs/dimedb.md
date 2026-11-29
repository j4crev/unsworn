# Transactional state (`[dimedb]`)

Unsworn can attach a schema-driven [dimeDB](https://github.com/j4crev/dimedb)
transactional store directly to your project. Business rules can be declared
directly in `dimedb.toml` (presets or `[commands.rule]`—zero Rust/Wasm needed)
or written as a single `.rs` file / `.wasm` module. Every mutation is
at-most-once via `request_id`, and Unsworn exposes your commands and tables as
typed `ctx.call` functions and (optionally) MCP tools—with no separate database
driver or SDK boilerplate in your handlers.

For the full list of configuration keys, see
[config.md#transactional-state-dimedb](config.md#transactional-state-dimedb).

## Modes

Choose the mode that matches how you deploy Unsworn:

| Mode | Topology | Failover / RPO | Works on |
|---|---|---|---|
| `embedded` (default) | Single-process in-memory store with local WAL & snapshots | Local `fsync` | VPS, bare metal, Docker, K8s (single writer) |
| `cluster` | 3–5 Unsworn nodes running embedded Raft consensus (`dimedb-consensus`) | **RPO = 0**, unattended automatic failover, transparent follower→leader forwarding | VPS, bare metal, Docker, K8s |
| `remote` | Forwards to one (`url`) or several (`urls`) remote dimeDB HTTP nodes | Automatic multi-URL failover when `urls` is set | Everywhere, including Lambda, Cloudflare Workers, Vercel, Netlify, and `--no-default-features` builds |

### Embedded (single node)

```toml
[dimedb]
mode          = "embedded"
schema        = "dimedb.toml"
# Optional: omit `rules` when `dimedb.toml` uses a built-in `preset` or
# declarative `[commands.rule]` blocks. Or point `rules` at a single `.rs`
# file (auto-compiled to Wasm), a Rust crate dir, or a pre-built `.wasm`.
rules         = "rules/wallet.rs"
dir           = "data/dimedb"
expose_http   = true                       # optional: serve `/dimedb/*` for remote Unsworn nodes
http_token    = "{env.DIMEDB_TOKEN}"       # Bearer token for `/dimedb/*`
retry_window  = "10m"
lookup_window = "1h"
```

### Rules: three tiers (zero-toolchain → single-file Rust → Wasm)

1. **Built-in presets (`preset = "ledger"` or `"holds"`):** Declare `[app] preset = "ledger"` in `dimedb.toml` and omit `rules` entirely—no `rustc` or `.wasm` needed.
2. **Declarative `[commands.rule]` blocks in `dimedb.toml`:** Express `load` (`get` / `count`), `require`, `put`, `delete`, and `reply` directly in TOML with checked arithmetic and `now_ms`. Can be combined with presets.
3. **Single-file `.rs` or `.wasm` fallback:** Set `rules = "rules/wallet.rs"` (Unsworn auto-generates bindings, compiles to `wasm32-unknown-unknown` under `.unsworn/`, and hot-swaps on save) or `rules = "rules/wallet.wasm"` for a pre-built module. Commands with `[commands.rule]` still run natively while remaining commands fall back to Wasm.

See [`examples/dimedb`](../examples/dimedb/README.md) for a complete runnable project.

### Embedded Raft cluster (`mode = "cluster"`)

Run 3–5 Unsworn nodes that replicate state via Raft with RPO=0 and automatic
leader election. Followers transparently forward writes (and linearizable
reads) to the current leader over authenticated internal endpoints:

```toml
[dimedb]
mode   = "cluster"
schema = "dimedb.toml"
rules  = "rules/wallet.wasm"
dir    = "data/dimedb"

[dimedb.cluster]
node_id           = 1
listen            = "10.0.0.1:9101"
auth_token        = "{env.DIMEDB_CLUSTER_TOKEN}" # required off loopback
read_consistency  = "linearizable"               # "linearizable" (default) | "local"
forward_to_leader = true                         # default: true
peers = [
  { id = 2, addr = "10.0.0.2:9101", url = "http://10.0.0.2:8080" },
  { id = 3, addr = "10.0.0.3:9101", url = "http://10.0.0.3:8080" },
]
```

- **`read_consistency`:** `"linearizable"` (default) guarantees reads see the
  latest committed write via a Raft `ReadIndex` quorum check (followers forward
  to the leader); `"local"` reads directly from the node's own in-memory state
  with zero network hop, which is faster but may lag behind the leader by a few milliseconds.
- **Two ports per peer:** `addr` is the peer's internal Raft TCP port (matching
  its `[dimedb.cluster] listen`) used for elections and replication; `url` is
  the peer's Unsworn HTTP server URL (matching its `[server] listen`) used when
  `forward_to_leader = true` to proxy writes and linearizable reads to the
  current leader.

### Remote (`mode = "remote"`)

Use `url` for a single remote node or `urls` for automatic multi-node failover
(for example, from Lambda/Cloudflare/Vercel talking to stateful Unsworn nodes
running `mode = "embedded"` or `"cluster"` with `expose_http = true` and
`http_token = "{env.DIMEDB_TOKEN}"`):

```toml
[dimedb]
mode    = "remote"
schema  = "dimedb.toml"
urls    = ["https://dime-1.internal:8080", "https://dime-2.internal:8080", "https://dime-3.internal:8080"]
headers = { Authorization = "Bearer {env.DIMEDB_TOKEN}" }
```

## Calling dimeDB from handlers

Unsworn automatically registers `ctx.call` functions from your `dimedb.toml`
(using `prefix`, default `"dimedb"`):

| Function | Purpose |
|---|---|
| `<prefix>.<snake_command>` | Execute a command (requires `request_id`: UUIDv7 string or non-negative integer) |
| `<prefix>.lookup` | Check the status/original reply of a `request_id` |
| `<prefix>.get.<table>` | Point read of a row by primary key |
| `<prefix>.list.<table>` | Paginated scan of rows in a table |
| `<prefix>.find.<table>.by_<field>` | Query rows by a declared secondary index |

```ts
// Inside any handler (TypeScript, Python, Go, or Rust):
const result = await ctx.call("dimedb.debit", {
  request_id: req.headers["idempotency-key"],
  account: Number(req.params.id),
  amount: req.body.amount,
});

const account = await ctx.call("dimedb.get.accounts", { key: Number(req.params.id) });
```

## Exposing as MCP tools

When `[mcp]` is hosted and `mcp = true` (the default), Unsworn also exposes
your dimeDB commands, table reads (`get`, `list`, `find`), and `lookup` as MCP
tools (`<prefix>_<snake_command>`, `<prefix>_get_<table>`, etc.), with JSON
Schemas derived from `dimedb.toml`.

Scope what AI agents can call using allowlists:

```toml
[dimedb]
mcp          = true
mcp_commands = ["Debit", "Transfer"]
mcp_tables   = ["accounts"]
mcp_lookup   = true
```

## Schema, `dimedb.lock`, and hot-swapping rules

- **Optional tags & `dimedb.lock`:** Table and enum variant tags in
  `dimedb.toml` are optional—dimeDB pins assigned tags in a sibling
  `dimedb.lock` file (commit it alongside `dimedb.toml`). Table tags must be
  unique integers.
- **Single-file Rust rules vs. `dimedb-cli`:** Pointing `rules = "rules/wallet.rs"`
  automatically generates guest bindings and compiles to `wasm32-unknown-unknown`
  under `.unsworn/dimedb-rules/`. If you prefer maintaining a standalone rules
  crate, you can also run `dimedb gen dimedb.toml --lang wasm-rust` via `dimedb-cli`.
- **Zero-restart rule hot-swap:** On config reload, if `dir` and `schema` are
  unchanged, Unsworn compiles and hot-swaps the updated `.wasm` rules in place
  without restarting or reloading state—and in `mode = "cluster"`, replicates
  the swap atomically through Raft across all nodes.

## Security, limits, and deployment targets

- **Bounded defaults:** Embedded and cluster modes default to `max_rows = 1_000_000`,
  `max_request_ids = 1_000_000`, `disk_limit_mb = 4096`, and `fuel_per_check = 200_000`
  (set any cap to `0` to disable).
- **Cluster & remote safety:** `mode = "cluster"` requires `auth_token` on
  non-loopback `listen` addresses (and should run over an encrypted private
  network or tunnel). `mode = "remote"` warns on non-loopback `http://` URLs,
  supports `{env.*}` secret headers, enforces timeouts, caps response bodies at
  4 MiB, and sanitizes transport errors.
- **Serverless targets:** `unsworn check --target <platform>` rejects
  `embedded` and `cluster` modes on AWS Lambda, Cloudflare Workers, Vercel, and
  Netlify—use `mode = "remote"` there instead.
