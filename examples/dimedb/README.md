# Transactional Wallet (`[dimedb]`)

Zero-toolchain transactional ledger backed by embedded `dimedb`—no external database server, no `rustc`, and no `.wasm` build required.

## Run locally

```sh
unsworn dev
```

This starts the HTTP API, registers typed `ctx.call("dimedb.*")` functions (with generated types in `src/unsworn.gen.ts`), exposes MCP tools at `/mcp`, and serves `/dimedb/*` for any remote Unsworn nodes (`mode = "remote"`).

## Three tiers of rules

1. **Built-in presets** (`preset = "ledger"` or `"holds"` in `dimedb.toml`) — zero code.
2. **Declarative `[commands.rule]` blocks** in `dimedb.toml` — custom guards, arithmetic, secondary-index counts, and writes with zero Rust/Wasm toolchain.
3. **Single-file Rust or Wasm fallback** (`rules = "rules/custom.rs"` or `"rules/custom.wasm"` in `unsworn.toml`) — for commands that need loops or arbitrary logic, `unsworn` auto-generates bindings, compiles `.rs` to `wasm32-unknown-unknown`, and hot-swaps on save.
