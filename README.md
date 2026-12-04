# Unsworn

Unsworn is an API router with allegiance to no programming language. It sits in front of your backend, checks every request against rules declared in `unsworn.toml`, and hands valid requests to your code—whether that's individual handler functions written in different languages, an existing web app, or both at once.

## The basics

- **API rules live in config, not scattered middleware:** Declare authentication (JWT/JWKS, API keys, signed webhooks), authorization rules (such as requiring `{org}` in the URL to match the caller's token claim), JSON Schema input validation, rate limits, CORS, and caching in `unsworn.toml`. Requests that fail a rule never reach your code.
- **Reviewable security changes:** Run `unsworn plan` to write every route's effective rules into `unsworn.plan` for git review, and `unsworn diff` to spot pull requests that loosen auth or policies.
- **Use the right language for each route:** Put `src/chat.py` right next to `src/users.ts`, Go, or Rust handlers behind one router, one contract, and one deploy. Handlers can also call each other across languages by name (`ctx.call(...)`) with no microservice plumbing in between.
- **Adopt incrementally in front of an existing app:** Proxy traffic to an existing Express, FastAPI, Hono, or Rails server on day one (either managed by Unsworn or running on its own), then move individual endpoints into standalone handler functions whenever you want.
- **Built-in MCP support for AI agents:** Expose existing REST routes or standalone functions directly to AI agents as authenticated, rate-limited Model Context Protocol (MCP) tools, or place Unsworn in front of an existing MCP server.
- **Deploy anywhere:** Run on any Linux server or container platform (Docker, Fly.io, Railway, Render, Cloud Run, AWS Lambda), or target Cloudflare Workers, Vercel, and Netlify. An optional embedded [dimeDB](docs/dimedb.md) store is also available when routes need fast, durable state.

## Quick start

Unsworn runs on Linux (`x86_64` and `arm64`) and on macOS for development.

### 1. Install

```sh
curl -fsSL https://raw.githubusercontent.com/j4crev/unsworn/main/install.sh | sh
```

*(Or with Rust 1.88+: `cargo install unsworn` — see [Installing](docs/install.md) for container and verification options.)*

### 2. Initialize and run

```sh
unsworn init    # creates a starter unsworn.toml
unsworn dev     # starts the server and reloads on config or code changes
```

### 3. Configure routes in `unsworn.toml`

Every route explicitly states who may call it and how it is served—as a built-in response, a handler function, or a proxy to an HTTP server:

```toml
[server]
listen = "0.0.0.0:8080"

[auth.jwt]
type = "jwt"
url  = "https://auth.example.com/.well-known/jwks.json"

[[route]]
path    = "/health"
auth    = "none"
respond = { status = 200, json = { ok = true } }

[[route]]
path    = "/users/{id}"
method  = "GET"
auth    = "jwt"
params  = { id = { type = "integer", min = 1 } }
handler = "src/users.ts#getUser"

[[route]]
path  = "/{*rest}"
auth  = "jwt"
proxy = "http://127.0.0.1:3000"   # forward everything else to an existing app
```

Validate your setup and generate your reviewable security plan:

```sh
unsworn check   # validates config, schemas, and handler files
unsworn plan    # writes every route's effective rules to unsworn.plan
```

### Handler SDKs

Install the SDK for any language you write standalone handlers in (or run any other language as a standard [HTTP runtime](docs/http-runtime.md) with no SDK):

- **JavaScript / TypeScript (Node, Bun):** `@unswornjs/sdk` (npm)
- **Python:** `unsworn` (PyPI)
- **Go:** `github.com/j4crev/unsworn/sdk/go`
- **Rust:** `unsworn-sdk` (crates.io)

## Documentation

| Topic | Guides |
|---|---|
| **Start here** | [Installing](docs/install.md), [CLI commands](docs/cli.md), [Config reference](docs/config.md) |
| **Writing code** | [Serving a route](docs/serving-routes.md), [HTTP runtimes](docs/http-runtime.md), [Generated types](docs/types.md), [Functions](docs/functions.md), [Outbound services](docs/outbound.md), [MCP](docs/mcp.md), [dimeDB](docs/dimedb.md) |
| **Reviewing & operating** | [Plan and diff](docs/plan.md), [`top`](docs/top.md), [`shadow`](docs/shadow.md), [Tracing](docs/tracing.md) |
| **Deploying** | [Container image](docs/image.md), [AWS Lambda](docs/lambda.md), [Cloudflare Workers](docs/cloudflare.md), [Vercel and Netlify](docs/serverless.md) |
| **Under the hood** | [Architecture](docs/architecture.md), [Worker protocol](docs/protocol.md), [Conformance](docs/conformance.md), [Benchmarks](docs/benchmarks.md), [Roadmap](docs/roadmap.md) |

## License

Licensed under the [MIT License](LICENSE).
