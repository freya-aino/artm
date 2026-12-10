# artm

The artm client: attach, CLI and the pooled-MCP stdio shim.

**Current state: empty.** `src/main.rs` is literally:

```rust
fn main() {}
```

The crate declares nine dependencies — `artm-core`, `artm-config`, `artm-grid`,
`artm-proto`, `artm-term`, `clap`, `serde_json`, `tracing`,
`tracing-subscriber` — and uses **none** of them.

0 tests, because there is nothing to test.

## What is missing

The whole CLI (`attach`, `ls`, `trust`, `config dump --origin`, `harness lint`,
`dash`, `mcp-shim`), the attach loop, and the MCP shim. [SPEC.md](SPEC.md)
states what each must do.

Two of those verbs are already assumed by code that exists: `artm trust` is
named in the warning text that artm-config produces for an untrusted project
config, and `artm config dump --origin` is what the provenance table in
`Merged::dump` exists to print. Both are tested, and neither is reachable by a
user today.

## Where to start

`artm ls` is the smallest useful slice: it needs the handshake, one request, one
reply and no terminal handling at all — so it proves the client half of the
protocol without touching raw mode. `artm config dump --origin` is smaller still
and needs no daemon, which makes it a good first command.
