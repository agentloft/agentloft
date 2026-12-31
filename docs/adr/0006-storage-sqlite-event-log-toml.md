# ADR-0006: SQLite with CRUD tables plus an event-sourced thread log; TOML config

- **Status:** Proposed
- **Date:** 2026-11-08

## Context
We need durable storage for projects, threads, turns, items, approvals, checkpoints, processes and UI state. Several patterns exist:
- **Full event sourcing** on SQLite: commands go through a decider and produce events, and the events, projections and outbox are written in one transaction. Such designs may prune the log and treat projections as the source of truth.
- **Ghostex** uses CRUD tables on SQLite with many columns holding JSON as text.
- **Every GPUI app we surveyed** uses `rusqlite`.

The daemon is the only process that writes ([ADR-0001](0001-daemon-from-m0.md)). The UI needs reconnect replay, and we want deterministic tests.

## Decision
**Engine**
- SQLite via `rusqlite` with the `bundled` feature, in a single `agentloft.db` under `~/.agentloft/`.
- Pragmas: WAL, `synchronous=NORMAL`, `foreign_keys=ON`, `busy_timeout=5000`.

**Data model: a hybrid**
- **CRUD** for projects, settings, UI state, processes, terminals and drafts.
- **Event-sourced thread timelines:**
  - `events` is an append-only table of which the latest 5,000 are kept (changed 2026-12; see "Keeping the log short").
  - Projections (`turns`, `items`, `runtime_requests`) are updated in the same transaction, and are the source of truth.
  - Command receipts provide idempotency.
  - A thread update that leaves the agent's command list as it was is logged without the list (`"commands": "as_before"` beside the thread) and gets it back when the log is read (`Store::events_after`). Logged whole each time, the list (about 26 KB per thread) was 72 MB of a 113 MB database after four days: 2,784 updates, 18 of which changed it.
- **Reading a thread** never means reading all of it unless all of it is wanted: threads reach 50 MB, nearly all of it in tool calls, and every read holds the store's lock. A page reads its own items (`latest_top_level_items`), and what only concerns messages (search, the outline, the last reply, who was mentioned) reads `messages` through a partial index on them. On a made-up 480 MB database a search went from 320–560 ms to 5 ms, and sending to a thread of 4,000 items from 30–70 ms to 1 ms.
- **Deltas** are not stored row by row. They are broadcast live, and the item snapshot is written about every 250 ms and when the item completes.

**Keeping the log short** (added 2026-12)
- The log was meant for replay after a reconnect, audit, and rebuilding projections. Nothing came to use it: a client that reconnects gets a snapshot, and forks and handoffs read the projections. Only its last `seq` is read. After seven weeks of real use it was 710 MB of a 1.2 GB database.
- So the daemon keeps the latest 5,000 events (about 15 MB: enough to see what led up to a problem) and deletes older ones at start and hourly, 250 at a time (`Core::trim_event_log`), so that no message waits on the store for long. `seq` never goes back: the last event always stays, and the table is `AUTOINCREMENT`.
- Deleting rows doesn't shorten a SQLite file. New databases have `auto_vacuum=INCREMENTAL`, and the same job gives back free pages 256 at a time, keeping 16 MB for what is written next. An older file must be rewritten once for that (`VACUUM`): `Store::compact` trims and rewrites it when the daemon starts, if that frees at least a quarter of the file (and 64 MB). It holds everything up, so it is never done while the daemon serves, nor on a file over 4 GB, which the app might not wait for.
- On a made-up 1.4 GB database the first start took 1.5 s longer, and a batch at most 6 ms (`live_a_big_log`).

**Migrations**
- Embedded and forward-only (`rusqlite_migration`).
- Each migration is preceded by a `VACUUM INTO backups/…` copy; the last 5 are kept.

**Config**
- User config lives in `~/.agentloft/config.toml`; key bindings in `keymap.toml`.
- Each project can add `<repo>/.agentloft/config.toml`.
- Edits made from the UI use `toml_edit`, so comments are preserved.
- Data home layout and `AGENTLOFT_HOME` override: see PLAN §4.1.

## Consequences
**Benefits**
- One embedded database file, no server, and fast.
- The log shows what led up to a problem, for its latest events.
- TOML is hand-editable and familiar to Rust and Codex users.

**Costs**
- Two write paths: CRUD and the event log.
- Projections can't be rebuilt from the log, which holds only the latest events.

**Risk**
- A crash can lose up to about 250 ms of streamed text. This is acceptable, because the native session still holds the full content.

## Alternatives considered
- **Full event sourcing for everything**. Adds ceremony for settings and projects with no benefit.
- **Pure CRUD.** Loses replay and idempotency.
- **`sqlx`.** Async, but compile-time query checking needs extra setup, and the daemon serializes writes on one writer thread anyway.
- **`redb` / `sled`.** No SQL and no FTS5 search.
- **JSON or YAML config.** TOML is the Rust-ecosystem norm, and Codex uses it.

## References
- Ghostex `server/src/storage/`
