# llm-tokei

[![CI](https://github.com/agentic-rs/llm-tokei/actions/workflows/ci.yml/badge.svg)](https://github.com/agentic-rs/llm-tokei/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/llm-tokei.svg)](https://crates.io/crates/llm-tokei)
[![docs.rs](https://img.shields.io/docsrs/llm-tokei)](https://docs.rs/llm-tokei)
[![License](https://img.shields.io/badge/license-MIT-green.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-2021-orange.svg)](Cargo.toml)
[![Usage](https://img.shields.io/badge/docs-usage.md-informational)](docs/usage.md)

See where your local coding-agent tokens went.

Website: [agentic.tokn-ai.dev/llm-tokei](https://agentic.tokn-ai.dev/llm-tokei/)

`llm-tokei` scans the session files already on your machine and turns them into
fast, grouped usage reports: input, output, reasoning, cache tokens, sessions,
turns, and estimated cost.

```sh
llm-tokei --cost-per provider --cost official --month -h
```

![llm-tokei terminal table output](docs/assets/showcase.svg)

## Why Use It

- **One report across agents**: Codex CLI, OpenCode, Claude Code, GitHub Copilot Chat, GitHub Copilot CLI, Pi Agent, DeepSeek Harness, Antigravity, and Hermes.
- **Useful default table**: grouped by source and model, with cost columns included.
- **Time windows that match how people ask**: `--24h`, `--7d`, `--1m`, `--today`, `--week`, `--month`.
- **Activity at a glance**: hourly and daily plots for short windows, plus GitHub-style heatmaps for longer ones.
- **Cost visibility**: bundled timestamp-aware price history works offline; `llm-tokei update` refreshes it.
- **Table and automation output**: readable terminal tables or stable JSON for scripts.
- **Replayable transcripts**: dump Codex and Copilot sessions into JSONL message streams.
- **Safe local reads**: parses local files and opens OpenCode and Hermes SQLite databases read-only.

## Activity Graphs

Use `llm-tokei graph` for a GitHub-style calendar heatmap of the trailing year.
Shorter ranges automatically switch to plots: hourly below 30 hours and daily
for ranges up to 30 dates.

```sh
llm-tokei graph --format svg > activity.svg
```

### Calendar heatmap

![GitHub-style token activity calendar heatmap](docs/assets/activity-heatmap.svg)

### Hourly and daily plots

| Hourly (`--24h`) | Daily (`--month`) |
| --- | --- |
| ![Hourly token activity plot](docs/assets/activity-hourly.svg) | ![Daily token activity plot](docs/assets/activity-daily.svg) |

## Install

```sh
npm i -g @tokn-ai/llm-tokei
```

Or install with Cargo:

```sh
cargo install llm-tokei
```

Or build a local binary:

```sh
cargo build --release
./target/release/llm-tokei --help
```

## Quick Examples

```sh
# Default report: source x model
llm-tokei

# Human-readable numbers for this week
llm-tokei --week -h

# Last 24 hours by project
llm-tokei --24h --group-by project,source,model

# Top expensive sessions in the last 7 days
llm-tokei --7d --group-by session,source,model --sort cost --limit 10

# Daily trend for the current month
llm-tokei --month --group-by date,source --date-bucket day

# GitHub-style activity graph for the trailing year
llm-tokei graph

# Daily activity plot for a short range
llm-tokei graph --7d

# Hourly activity plot for a sub-30-hour range
llm-tokei graph --24h

# Native SVG activity graph
llm-tokei graph --format svg > activity.svg

# Set the SVG's default palette (it still adapts automatically)
llm-tokei graph --format svg --svg-theme light > activity.svg

# JSON for scripts
llm-tokei --7d --format json --group-by source,model,project

# Show input/output as bytes instead of tokens
llm-tokei --bytes

# Dump replayable messages
llm-tokei dump --codex ~/.codex/sessions/2026/05/12/rollout-example.jsonl
llm-tokei dump --copilot --out ./sessions-jsonl
```

## Supported Sources

| Source | Default location |
| --- | --- |
| Codex CLI | `sessions` and `archived_sessions` under `$CODEX_HOME` (default `~/.codex`) |
| OpenCode | `$OPENCODE_DATA_DIR/opencode.db`, `$XDG_DATA_HOME/opencode/opencode.db`, or `~/.local/share/opencode/opencode.db` |
| Claude Code | `$CLAUDE_HOME/projects` or `~/.claude/projects` |
| GitHub Copilot Chat | VS Code, Insiders, VSCodium, and Cursor `workspaceStorage` roots |
| GitHub Copilot CLI | `~/.copilot/session-state` |
| Pi Agent | `~/.pi/agent/sessions` |
| DeepSeek Harness (`dsh`) | `$DSH_HOME/sessions` or `~/.dsh/sessions` |
| Antigravity | `$ANTIGRAVITY_HOME/brain`, or `~/.gemini/antigravity/brain` and `~/.gemini/antigravity-cli/brain` |
| Hermes | `$HERMES_HOME` or `~/.hermes` (`state.db` and `profiles/*/state.db`) |

Use `--source` and source path flags to narrow or override discovery.

Pi Agent support includes exact assistant `usage` records and estimated
`pi-web-access` `summary-review` tool results when the plugin stores the
curated search payload and summary metadata.

DeepSeek Harness support reads its default Zstandard-compressed session logs
and diagnostic plaintext JSONL logs. Usage samples are deduplicated using
DSH's last-sample-per-step semantics.

Antigravity support reads compact Desktop and CLI `transcript.jsonl` logs while
skipping chunked and uncompacted duplicate copies, normalizing planner
reasoning-effort suffixes, and joining workspace paths and sub-agent lineage
from `conversation_summaries.db` when available.

Hermes support opens the default and named-profile `state.db` SQLite files
read-only with WAL-aware cache stamps, separating `reasoning_tokens` from
`output_tokens` without double-counting.

## Learn More

Read the full usage guide: [docs/usage.md](docs/usage.md).

The guide covers config defaults, periods, filters, grouping, table fitting,
JSON output, pricing overrides, token semantics, source caveats, caching, and
the `dump` subcommand.

To regenerate the showcase SVG from real CLI output:

```sh
cargo run --example gen-showcase -- --args "--cost-per provider --cost official --month -h" --out docs/assets/showcase.svg
```
