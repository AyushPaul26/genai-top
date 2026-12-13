# `genai-top`

Zero-Docker local OTLP collector, SQLite WAL store, `ratatui` TUI, and headless CI budget gate for OpenTelemetry GenAI traces.

## Features

- **Single static-friendly Rust binary** — no Docker, no Python, no `protoc`, no system SQLite or zlib dependencies (`#![forbid(unsafe_code)]`).
- **Dual OTLP receiver** — OTLP/HTTP (`:4318/v1/traces`, protobuf + resilient JSON + gzip, 32 MiB zip-bomb protection, 200 OK no-op on `/v1/metrics` & `/v1/logs`) and OTLP/gRPC (`:4317`, gzip enabled).
- **Broad GenAI normalization** — 2026 OTel GenAI semconv, legacy indexed `gen_ai.prompt.*`, OTel GenAI span events, OpenInference, Vercel AI SDK, and MCP calls.
- **Offline tiered cost & cache-savings engine** — embeds the `genai-prices` v2 catalog (`bundled`), handles inclusive vs. Anthropic exclusive input-token accounting, and computes exact >200k tiered marginal input/cache breakdowns.
- **Non-destructive bidirectional orphan-subagent stitching** — automatically reconnects orphaned subprocess traces (such as headless `claude -p` subagents) across forward or reverse arrival order and multi-hop nesting while keeping raw `trace_id`/`parent_span_id` immutable.
- **4-view interactive TUI (`ratatui`)** — Traces (`[1]`), collapsible Waterfall (`[2]`), 4-tab Conversation/Tool/Cost/Raw Inspector (`[3]`), and Models & Tools p50/p95 Summary (`[4]`), plus live raw vs. stitched toggling (`S`).
- **Headless CI budget gate (`genai-top assert`)** — deterministic exit codes (`0` pass, `1` budget violation, `2` operational/usage error) with human, JSON, and Markdown outputs.

## Quickstart

```bash
# Install from source (Rust 1.89+)
cargo install --path .

# Try the interactive TUI with realistic synthetic agent + MCP + orphaned-subagent traces
genai-top demo

# Start the live OTLP collector (:4317 gRPC, :4318 HTTP) + TUI
genai-top

# Run headless collector only
genai-top serve --db ./traces.db

# Point any OTel GenAI app or Claude Code at localhost:4318
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
```

## CI Budget Assertions

```bash
# Seed demo traces headlessly and evaluate budgets
genai-top demo --headless --db ./ci-traces.db

genai-top assert --db ./ci-traces.db --all \
  --max-usd 0.50 \
  --min-cache-hit 40% \
  --max-tokens 100000 \
  --max-tool-calls 20 \
  --max-duration-ms 10000 \
  --max-errors 1 \
  --fail-on-unpriced \
  --format markdown
```

Exit codes:
- `0` — all configured assertions passed
- `1` — one or more budget rules failed
- `2` — invalid arguments, missing database, empty/missing/ambiguous trace, or I/O error

## Import & Export

```bash
# Export replayable OTLP JSONL (grouped by resource & scope)
genai-top export --db ./traces.db --format otlp-jsonl --output traces.jsonl

# Export flattened normalized spans (with computed USD costs & stitch provenance) for jq/DuckDB
genai-top export --db ./traces.db --format normalized-jsonl

# Import OTLP JSON, NDJSON, protobuf, or gzip-compressed files (or '-' for stdin)
genai-top ingest traces.jsonl --db ./replay.db
```

## TUI Keybindings

| Key | Action |
|---|---|
| `1` / `2` / `3` / `4` | Switch view (Traces / Waterfall / Inspector / Summary) |
| `j`/`k`, `↓`/`↑`, `g`/`G`, `Ctrl-d`/`Ctrl-u` | Navigate & scroll |
| `Enter` / `Esc` | Drill down (Traces → Waterfall → Inspector) / go back |
| `/` | Traces: live substring filter (`Enter` apply, `Esc` clear) |
| `s` | Traces: cycle sort (`Recent` / `Cost` / `Tokens` / `Duration` / `Errors`) |
| `h`/`l` or `←`/`→` | Waterfall: collapse / expand tree node |
| `e` | Waterfall: jump to next error span |
| `Tab` / `a`..`d` | Inspector: switch sub-tab (Conversation / Tool I/O / Cost / Raw) |
| `t` | Inspector: toggle thinking/reasoning blocks |
| `S` | Global: toggle stitched canonical vs. raw un-stitched view |
| `Space` | Global: pause / resume live auto-refresh |
| `?` | Global: toggle help overlay |
| `q` / `Ctrl-C` | Quit cleanly |

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
