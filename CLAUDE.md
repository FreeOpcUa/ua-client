# ua-client

Terminal OPC UA browser/inspector in Rust. The binary is `ua-tui`, built on `cursive` (crossterm backend) and `async-opcua` from crates.io.

## Build & run

```bash
cargo build
cargo clippy --all-targets -- -D warnings
cargo run
```

To exercise it end-to-end, run `cd ../async-opcua && cargo run -p async-opcua-simple-server` in another terminal, then connect to `opc.tcp://localhost:4855`.

## Architecture — Model–View–Update

The app is MVU on top of cursive + tokio. **Do not break this layering** when adding features.

```
View (tui/*, cursive)  ──reads snapshot──▶  Model (model.rs, plain data)
       │                                          ▲
       │ dispatch_action(UiAction)                │ &mut, apply UiUpdate
       ▼                                          │
   Engine (engine.rs)  ──spawns──▶  UaClient (client.rs, async)
                       result via mpsc        │
                                              ▼
                                    async-opcua Session
```

Three invariants:

1. **Model is plain data.** `AppModel` in `src/model.rs` holds no `cursive::*`, no `async-opcua` `Session`, no `tokio::*`.
2. **Views only read and dispatch.** `src/tui/*` takes a `ModelSnapshot` of the model to rebuild widgets, and turns key presses into `UiAction`s passed to `dispatch_action`. Views never mutate the model, call the client or spawn tasks.
3. **Engine is the only mutator.** `Engine::apply_update` applies each `UiUpdate` to the model. `Engine::dispatch` handles each `UiAction`: either it mutates the model directly (local action) or spawns a tokio task on `self.rt` that sends a `UiUpdate` back when done.

`Engine` is generic over a `FrontendCtx` (repaint, clipboard, file picker). The TUI implements it as `CursiveCtx`, which wakes cursive through its `CbSink`.

`UaClient` (`src/client.rs`) is the **only** surface that touches `async-opcua`. **No async-opcua types must leak past it** — it returns plain types from `src/types.rs`. Exception: `NodeId`, `NodeClass` and `Variant` (for parsed write/call inputs) are used directly because they are cheap and used as keys or opaque payloads.

## Modules

| File                          | Role                                                                     |
| ----------------------------- | ------------------------------------------------------------------------ |
| `src/bin/ua-tui.rs`           | Entry: parses `TuiArgs`, builds tokio Runtime, tracing, `Engine`, runs TUI |
| `src/lib.rs`                  | Module list                                                              |
| `src/engine.rs`               | `Engine`, `FrontendCtx`, `apply_update`, `dispatch`, `spawn_*` helpers    |
| `src/model.rs`                | `AppModel`, `TreeModel`, `ConnectionState`, dialog state enums           |
| `src/messages.rs`             | `UiAction` (View→Engine), `UiUpdate` (async→Engine)                      |
| `src/client.rs`               | `UaClient` async OPC UA bridge, value parsing/formatting                 |
| `src/types.rs`                | Plain data crossing the channel boundary                                 |
| `src/logger.rs`               | tracing `Layer` that emits `UiUpdate::Log`                               |
| `src/tui/mod.rs`              | Layout, global keys, `TuiState`, `CursiveCtx`, update pump, refresh_*    |
| `src/tui/args.rs`             | clap `TuiArgs` (`--url`, `--path`)                                       |
| `src/tui/persist.rs`          | `SavedState` JSON at `$XDG_CONFIG_HOME/ua-client/tui-state.json`         |
| `src/tui/endpoint_dialog.rs`  | Endpoint discovery / security / auth dialog                              |
| `src/tui/method_dialog.rs`    | Method call dialog                                                       |
| `src/tui/attr_edit_dialog.rs` | Attribute write dialog                                                   |
| `src/tui/focus_frame.rs`      | Panel frame that highlights when focused                                 |
| `src/tui/focus_gate.rs`       | Wrapper that makes a view unfocusable when disabled                      |

## Update flow in the TUI

Async results arrive on `update_rx`. `start_update_pump` forwards each `UiUpdate` through cursive's `CbSink` to `apply_and_refresh`, which calls `Engine::apply_update`, then `refresh_all` (rebuilds every pane from a `ModelSnapshot`), `sync_dialog` (opens/closes/updates dialogs from model state), and `maybe_finish_quit`.

## Adding async work

When a user interaction triggers an OPC UA call:

1. Add a variant to `UiAction` (view-side).
2. Add a variant to `UiUpdate` (result-side).
3. Implement the async method on `UaClient` — it must return plain types only.
4. In `Engine::dispatch`, add a `spawn_*` helper that clones `self.client`, `self.update_tx`, `ctx`; spawns on `self.rt`; sends a `UiUpdate` and calls `ctx.request_repaint()` from the task.
5. In `Engine::apply_update`, handle the new `UiUpdate` variant — typically guarded by checking `self.model.selected == Some(&node)` (or the matching dialog state) so late responses for stale selections are dropped.
6. In `src/tui/mod.rs`, bind a key in `install_global_keys` (or a dialog button) that calls `dispatch_action`, and render the new model state in the relevant `refresh_*`.

## async-opcua specifics

- Entry point is `opcua::client::{ClientBuilder, IdentityToken}`, `opcua::types::*`.
- Connection fetches endpoints with `get_server_endpoints_from_url`, forces the transport URL back to what the user typed, then `connect_to_endpoint_directly`. The `SessionEventLoop` is driven via `event_loop.enter()` so `ConnectionLost` / `Reconnected` / `ReconnectFailed` can be forwarded as `UiUpdate`s. Always `session.wait_for_connection().await` before using the session, and `session.disconnect().await` then await the event-loop handle on disconnect.
- Browse: `session.browse(&[BrowseDescription], max_refs, view)`. Hierarchical-only: `ReferenceTypeId::HierarchicalReferences`, `include_subtypes = true`, `BrowseDirection::Forward`. All references: `ReferenceTypeId::References`, `BrowseDirection::Both`. `HasEventSource`/`HasNotifier` are filtered out of the tree.
- Read attributes: `session.read(&[ReadValueId], TimestampsToReturn, max_age)`, constructed via `ReadValueId::new(node_id, AttributeId::X)`.
- `ReferenceDescription.node_id` is an `ExpandedNodeId` — pull `.node_id` for local use.
- Subscriptions: one client-side `SubState` per session (`create_subscription` once, then `create_monitored_items` per node). After a fresh reconnect the engine calls `reset_subscription_state` and re-subscribes everything.
- Custom structures are decoded through `DynamicTypeLoader` and rendered via JSON into `ValueTree`.

## Persistence

`src/tui/persist.rs` saves `SavedState` (endpoint URL, history, per-URL last selection path, per-URL connection prefs, never passwords) as JSON on quit and loads it at startup. Pane sizes are not persisted.

If you add new persisted state, add a `#[serde(default)]` field to `SavedState` and map it in `restore_persisted_state` / `save_state` in `src/tui/mod.rs`.

## Conventions

- `cargo clippy --all-targets -- -D warnings` must stay clean.
- Edition 2024.
- Plain types in `types.rs` use `derive(Debug, Clone)`. Only types that are saved to disk derive `serde::{Serialize, Deserialize}`.
- Tracing: targets are crate-scoped; default filter is `info,opcua=info,ua_client=debug`. Override via `RUST_LOG`.
- The address-space root is `NodeId::new(0, ObjectId::RootFolder as u32)` — set on `AppModel::default()`.
- Default to writing no comments. Only add one when the _why_ is non-obvious — a hidden constraint, a subtle invariant, a workaround for a specific bug, or behavior that would surprise a reader. Well-named identifiers should already convey _what_ the code does. Never reference the current task, the last commit, a recent fix, or which caller motivated the line ("// CLI override beats saved selection", "// added for the X flow", "// fixes #123") — that context belongs in the commit message, not the source.
- An unmaintained egui desktop front-end lives on the `egui` branch. Do not reintroduce GUI code or features on `main`.
