# ManageTask Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a `manage_task_*` tool family that lets the model run a bash command in the background, poll its status/output, stop it, and — the key new capability — get the exit code proactively delivered as a real user turn even if the session has gone idle.

**Architecture:** `manage_task_start` is a thin facade that rewrites its own arguments into the existing `exec_command` tool's argument shape and delegates to `ExecCommandHandler` for the actual spawn (so all sandbox/approval/permission logic is reused unchanged, not reimplemented). A new `wake_on_exit` flag threads through `unified_exec`'s existing exit-watcher so that when a flagged process exits, the watcher calls `Session::try_start_turn_if_idle` (falling back to `Session::inject_no_new_turn`) to deliver a real `role: "user"` message — never `InterAgentCommunication`, per the design spec's corrected finding. `manage_task_list`/`manage_task_output`/`manage_task_stop` are read-only/control facades over `UnifiedExecProcessManager`.

**Tech Stack:** Rust, tokio, existing `codex-rs/core` tool-handler framework (`ToolExecutor`/`CoreToolRuntime`), `codex-rs/core/src/unified_exec/`.

**Spec:** `docs/superpowers/specs/2026-07-10-manage-task-schedule-design.md`

## Global Constraints

- All new handler/module code lives inside the `core` crate (`codex-rs/core/src/...`), **not** a separate top-level crate. Reason: `CoreToolRuntime`, `ToolRegistry::from_tools`, `Session::try_start_turn_if_idle`, `Session::inject_no_new_turn`, and `SessionServices` fields are all `pub(crate)` — a separate crate cannot implement or call any of them without widening core's public API surface, which this plan avoids. This mirrors where `unified_exec` itself already lives.
- Never deliver results via `Op::InterAgentCommunication` or anything that produces `ResponseItem::AgentMessage`. Always build a `ResponseItem::Message { role: "user".to_string(), ... }` and deliver it via `Session::try_start_turn_if_idle` (idle case) falling back to `Session::inject_no_new_turn` (busy case). This was a P1 finding from `codex review` on the design spec — see spec section 2.1.
- New tool is gated behind `Feature::ManageTask`, `Stage::UnderDevelopment`, `default_enabled: false`.
- Do not modify the model-visible JSON schema of the existing `exec_command` tool (`create_exec_command_tool_with_environment_id`). The new `wake_on_exit` field on `ExecCommandArgs` must not appear in that schema — it is only ever set internally by `manage_task_start`'s handler, never by the model.
- Every task that touches `core/src/unified_exec/` or `core/src/tools/handlers/unified_exec/` must leave `cargo test -p codex-core unified_exec` and `cargo test -p codex-core exec_command` green (existing tests must not regress).
- Run `cargo build -p codex-core` (or `cargo check -p codex-core`) after every task that touches non-test code, before running tests, to catch compile errors early — the codebase is large and full-workspace builds are slow.

---

### Task 1: Add `Feature::ManageTask` flag

**Files:**
- Modify: `codex-rs/features/src/lib.rs`

**Interfaces:**
- Produces: `Feature::ManageTask` variant, checkable via `features.enabled(Feature::ManageTask)` anywhere in `core`.

- [ ] **Step 1: Add the enum variant**

In `codex-rs/features/src/lib.rs`, find the `Feature` enum (starts ~line 82) and the `CurrentTimeReminder` variant (line 224 per current research; find it with `grep -n "CurrentTimeReminder" codex-rs/features/src/lib.rs` if the line has drifted). Add a new variant immediately after it:

```rust
    /// Enable the manage_task tool family (background bash tasks with proactive completion delivery).
    ManageTask,
```

- [ ] **Step 2: Add the `FEATURES` registry entry**

Find the `CurrentTimeReminder` entry in the `FEATURES` registry (~line 1251):

```rust
FeatureSpec {
    id: Feature::CurrentTimeReminder,
    key: "current_time_reminder",
    stage: Stage::UnderDevelopment,
    default_enabled: false,
},
```

Add immediately after it:

```rust
FeatureSpec {
    id: Feature::ManageTask,
    key: "manage_task",
    stage: Stage::UnderDevelopment,
    default_enabled: false,
},
```

- [ ] **Step 3: Verify it compiles**

Run: `cargo check -p codex-features`
Expected: no errors. `Feature` and `FEATURES` both derive/require exhaustive coverage in a few places (e.g. any `match` over `Feature` without a wildcard arm) — if `cargo check -p codex-core` (run in the next step) fails with a non-exhaustive-match error, add `Feature::ManageTask` to that match arm too.

- [ ] **Step 4: Verify core still compiles**

Run: `cargo check -p codex-core`
Expected: no errors.

- [ ] **Step 5: Commit**

```bash
git add codex-rs/features/src/lib.rs
git commit -m "feat(features): add ManageTask feature flag"
```

---

### Task 2: Extract `ExecCommandHandler::handle_call` to return a typed `ExecCommandToolOutput`

**Why this task exists:** `manage_task_start` needs to delegate into the exact same sandbox/permission/environment-resolution pipeline `exec_command` already uses (~200 lines of security-sensitive logic in `core/src/tools/handlers/unified_exec/exec_command.rs`), rather than reimplementing any of it. Today `handle_call` returns `Result<Box<dyn ToolOutput>, FunctionCallError>` (type-erased). This task is a pure refactor — no behavior change — that makes `handle_call` return the concrete `ExecCommandToolOutput` instead, with boxing moved to the thin `handle()` trait method. This lets `manage_task_start` call `handle_call` directly and read `.process_id` off the result without downcasting a trait object (which `ToolOutput` may not even support).

**Files:**
- Modify: `codex-rs/core/src/tools/handlers/unified_exec/exec_command.rs`

**Interfaces:**
- Produces: `pub(crate) async fn ExecCommandHandler::handle_call(&self, invocation: ToolInvocation) -> Result<ExecCommandToolOutput, FunctionCallError>` (was private, returned `Box<dyn ToolOutput>`).

- [ ] **Step 1: Confirm the current test baseline passes**

Run: `cargo test -p codex-core exec_command 2>&1 | tail -30`
Expected: existing tests pass (record the pass count so Step 4 can confirm no regression).

- [ ] **Step 2: Change `handle_call`'s signature and unwrap its return paths**

In `codex-rs/core/src/tools/handlers/unified_exec/exec_command.rs`, change:

```rust
impl ExecCommandHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
```

to:

```rust
impl ExecCommandHandler {
    pub(crate) async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<ExecCommandToolOutput, FunctionCallError> {
```

Then find every `return`/tail expression inside the function body that currently wraps its result in `boxed_tool_output(...)` and remove that wrapper (keep the inner value):

1. The apply-patch interception early return:
```rust
            return Ok(boxed_tool_output(ExecCommandToolOutput {
                event_call_id: String::new(),
                ...
                hook_command: None,
            }));
```
becomes:
```rust
            return Ok(ExecCommandToolOutput {
                event_call_id: String::new(),
                ...
                hook_command: None,
            });
```

2. The final match on `manager.exec_command(...)`:
```rust
            Ok(response) => Ok(boxed_tool_output(response)),
            Err(UnifiedExecError::SandboxDenied { output, .. }) => {
                ...
                Ok(boxed_tool_output(ExecCommandToolOutput {
                    ...
                }))
            }
```
becomes:
```rust
            Ok(response) => Ok(response),
            Err(UnifiedExecError::SandboxDenied { output, .. }) => {
                ...
                Ok(ExecCommandToolOutput {
                    ...
                })
            }
```
(the `Err(err) => Err(...)` arm is untouched — it already returns `FunctionCallError`, no boxing involved).

- [ ] **Step 3: Update `handle()` to box the typed result**

Change:

```rust
    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
```

to:

```rust
    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            self.handle_call(invocation)
                .await
                .map(boxed_tool_output)
        })
    }
```

- [ ] **Step 4: Compile and re-run the baseline tests**

Run: `cargo check -p codex-core`
Expected: no errors. If `boxed_tool_output` is now unused where it was previously imported at the top of the file for other purposes, `cargo check` will flag it — leave the import if `handle()` above still uses it (it does).

Run: `cargo test -p codex-core exec_command 2>&1 | tail -30`
Expected: same pass count as Step 1 — this is a pure refactor, behavior must be identical.

- [ ] **Step 5: Commit**

```bash
git add codex-rs/core/src/tools/handlers/unified_exec/exec_command.rs
git commit -m "refactor(exec_command): return typed ExecCommandToolOutput from handle_call"
```

---

### Task 3: Thread `wake_on_exit` through unified_exec and deliver a real user turn on exit

**Files:**
- Modify: `codex-rs/core/src/tools/handlers/unified_exec.rs` (add field to `ExecCommandArgs`)
- Modify: `codex-rs/core/src/tools/handlers/unified_exec/exec_command.rs` (thread the field through)
- Modify: `codex-rs/core/src/unified_exec/mod.rs` (add fields to `ExecCommandRequest` and `ProcessEntry`)
- Modify: `codex-rs/core/src/unified_exec/process_manager.rs` (thread through `store_process`)
- Modify: `codex-rs/core/src/unified_exec/async_watcher.rs` (wake logic + visibility)
- Test: `codex-rs/core/tests/suite/manage_task.rs` (new file)
- Modify: `codex-rs/core/tests/suite/mod.rs` (register the new test module)

**Interfaces:**
- Consumes: `Session::try_start_turn_if_idle(self: &Arc<Self>, items: Vec<ResponseItem>) -> Result<(), TryStartTurnIfIdleError>` (`core/src/session/inject.rs:45`), `Session::inject_no_new_turn(&self, items: Vec<ResponseItem>, current_turn_context: Option<&TurnContext>)` (`core/src/session/inject.rs:143`).
- Produces: `ExecCommandRequest.wake_on_exit: bool`, `ProcessEntry.wake_on_exit: bool`, `ProcessEntry.transcript: Arc<tokio::sync::Mutex<HeadTailBuffer>>` (consumed by Task 4).

- [ ] **Step 1: Write the failing integration test first**

Create `codex-rs/core/tests/suite/manage_task.rs`:

```rust
use anyhow::Result;
use codex_core::CodexThread;
use codex_core::protocol::EventMsg;
use codex_core::protocol::Op;
use codex_features::Feature;
use codex_protocol::UserInput;
use pretty_assertions::assert_eq;
use serde_json::json;

use crate::common::responses::ev_assistant_message;
use crate::common::responses::ev_completed;
use crate::common::responses::ev_function_call;
use crate::common::responses::ev_response_created;
use crate::common::responses::mount_sse_sequence;
use crate::common::responses::sse;
use crate::common::responses::start_mock_server;
use crate::common::test_codex::TestCodex;
use crate::common::test_codex::test_codex;
use crate::common::wait_for_event;
use crate::common::wait_for_event_match;
use crate::skip_if_no_network;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_on_exit_starts_a_new_turn_with_exit_code() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mut builder = test_codex().with_config(|config| {
        config
            .features
            .enable(Feature::UnifiedExec)
            .expect("test config should allow feature update");
    });
    let TestCodex { codex, .. } = builder.build(&server).await?;

    let call_id = "wake-on-exit-test";
    let args = json!({
        "cmd": "true",
        "tty": false,
        "wake_on_exit": true,
    });

    mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "exec_command", &serde_json::to_string(&args)?),
                ev_completed("resp-1"),
            ]),
            // Second turn: auto-started by wake_on_exit once the process exits.
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "acknowledged"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    codex
        .submit(Op::UserInput {
            items: vec![codex_protocol::protocol::UserInput::Text {
                text: "run a quick background command".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            responsesapi_client_metadata: None,
            additional_context: Default::default(),
            thread_settings: Default::default(),
        })
        .await?;

    let _end_event = wait_for_event_match(&codex, |msg| match msg {
        EventMsg::ExecCommandEnd(ev) if ev.call_id == call_id => Some(ev.clone()),
        _ => None,
    })
    .await;

    // The exit watcher should now have woken the (idle) thread with a new turn.
    let assistant_event = wait_for_event(&codex, |msg| {
        matches!(msg, EventMsg::AgentMessage(ev) if ev.message.contains("acknowledged"))
    })
    .await;
    assert!(matches!(assistant_event, EventMsg::AgentMessage(_)));

    Ok(())
}
```

- [ ] **Step 2: Register the test module**

In `codex-rs/core/tests/suite/mod.rs`, add (alphabetically, near the other `m*` modules — find the right spot with `grep -n "^mod m" codex-rs/core/tests/suite/mod.rs`):

```rust
mod manage_task;
```

- [ ] **Step 3: Run the test to confirm it fails**

Run: `cargo test -p codex-core --test suite wake_on_exit_starts_a_new_turn_with_exit_code -- --nocapture 2>&1 | tail -60`
Expected: FAIL — either a deserialization error (`wake_on_exit` is an unknown field the server never sends back, but more likely: the field is silently ignored since `ExecCommandArgs` doesn't have `deny_unknown_fields`) or, most likely, a timeout in `wait_for_event` waiting for the second `AgentMessage`, because nothing currently reads `wake_on_exit` or wakes the thread. Confirm the failure mode is "second turn never starts," not a compile error — a compile error means Step 2's module registration or Step 1's imports are wrong; fix those first.

- [ ] **Step 4: Add `wake_on_exit` to `ExecCommandArgs`**

In `codex-rs/core/src/tools/handlers/unified_exec.rs`, in the `ExecCommandArgs` struct (lines 28-48), add a new field. It must default to `false` and must **not** be added to the tool's public JSON schema (`create_exec_command_tool_with_environment_id`, which this task does not touch):

```rust
pub(crate) struct ExecCommandArgs {
    pub(crate) cmd: String,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    login: Option<bool>,
    #[serde(default = "default_tty")]
    tty: bool,
    #[serde(default = "default_exec_yield_time_ms")]
    yield_time_ms: u64,
    #[serde(default)]
    max_output_tokens: Option<usize>,
    #[serde(default)]
    sandbox_permissions: SandboxPermissions,
    #[serde(default)]
    additional_permissions: Option<AdditionalPermissionProfile>,
    #[serde(default)]
    justification: Option<String>,
    #[serde(default)]
    prefix_rule: Option<Vec<String>>,
    /// Internal-only: true when this exec was started by `manage_task_start` and
    /// should proactively deliver its exit code as a new user turn. Never part of
    /// the model-visible `exec_command` tool schema — only ManageTask's handler
    /// sets this by constructing the JSON payload directly.
    #[serde(default)]
    pub(crate) wake_on_exit: bool,
}
```

- [ ] **Step 5: Thread `wake_on_exit` from args into `ExecCommandRequest`**

In `codex-rs/core/src/unified_exec/mod.rs`, add a field to `ExecCommandRequest` (end of the struct, after `prefix_rule`):

```rust
    pub prefix_rule: Option<Vec<String>>,
    pub wake_on_exit: bool,
}
```

In `codex-rs/core/src/tools/handlers/unified_exec/exec_command.rs`, extend the destructure of `args`:

```rust
        let ExecCommandArgs {
            tty,
            yield_time_ms,
            max_output_tokens,
            sandbox_permissions,
            additional_permissions,
            justification,
            prefix_rule,
            wake_on_exit,
            ..
        } = args;
```

and add `wake_on_exit,` to the `ExecCommandRequest { ... }` struct literal passed to `manager.exec_command(...)` (right after `prefix_rule,`):

```rust
                ExecCommandRequest {
                    command,
                    shell_type,
                    hook_command: hook_command.clone(),
                    process_id,
                    yield_time_ms,
                    max_output_tokens,
                    cwd,
                    sandbox_cwd: native_environment_cwd,
                    turn_environment: turn_environment.clone(),
                    shell_mode,
                    network: context.turn.network.clone(),
                    tty,
                    sandbox_permissions: effective_additional_permissions.sandbox_permissions,
                    additional_permissions: normalized_additional_permissions,
                    additional_permissions_preapproved: effective_additional_permissions
                        .permissions_preapproved,
                    justification,
                    prefix_rule,
                    wake_on_exit,
                },
```

- [ ] **Step 6: Add `wake_on_exit` and `transcript` to `ProcessEntry`, and thread both through `store_process`**

In `codex-rs/core/src/unified_exec/mod.rs`, add two fields to `ProcessEntry` (lines 155-166):

```rust
struct ProcessEntry {
    process: Arc<UnifiedExecProcess>,
    call_id: String,
    process_id: i32,
    cwd: PathUri,
    initial_exec_command_active: Arc<std::sync::atomic::AtomicBool>,
    hook_command: String,
    tty: bool,
    network_approval: Option<DeferredNetworkApproval>,
    session: Weak<Session>,
    last_used: tokio::time::Instant,
    transcript: Arc<tokio::sync::Mutex<HeadTailBuffer>>,
    wake_on_exit: bool,
}
```

In `codex-rs/core/src/unified_exec/process_manager.rs`, add a `wake_on_exit: bool` parameter to `store_process` (after `initial_exec_command_active`):

```rust
    #[allow(clippy::too_many_arguments)]
    async fn store_process(
        &self,
        process: Arc<UnifiedExecProcess>,
        context: &UnifiedExecContext,
        command: &[String],
        hook_command: String,
        cwd: PathUri,
        started_at: Instant,
        process_id: i32,
        tty: bool,
        network_approval: Option<DeferredNetworkApproval>,
        transcript: Arc<tokio::sync::Mutex<HeadTailBuffer>>,
        initial_exec_command_active: Arc<AtomicBool>,
        wake_on_exit: bool,
    ) {
```

Read the existing `let entry = ProcessEntry { /* ... */ };` construction immediately inside this function (`process_manager.rs`, in the ~10 lines before the `process_store.lock()` block) and add two fields to that struct literal, following the same field-init-shorthand style already used there for the other parameters:

```rust
            transcript: transcript.clone(),
            wake_on_exit,
```

(Use `transcript.clone()` for the struct field, not the moved `transcript`, because the existing code below already passes the original `transcript` into `spawn_exit_watcher(...)` — check whether the existing code already clones it there or moves it; if it moves it, reorder so the `ProcessEntry` literal clones first and the move into `spawn_exit_watcher` happens after.)

Then find the call to `store_process(...)` in `exec_command`'s body (in `process_manager.rs`) and add the new argument at the end, threading it from the `ExecCommandRequest`'s `wake_on_exit` field:

```rust
        self.store_process(
            process,
            context,
            &request.command,
            hook_command,
            cwd,
            started_at,
            process_id,
            tty,
            network_approval,
            transcript,
            initial_exec_command_active,
            request.wake_on_exit,
        )
        .await;
```

(Confirm the exact existing argument list/order for this call site by reading it first — it must match `store_process`'s parameter order exactly; adjust names to match whatever local variables the surrounding code already uses.)

Finally, add `wake_on_exit` to the call to `spawn_exit_watcher(...)` at the end of `store_process`:

```rust
    spawn_exit_watcher(
        Arc::clone(&process),
        Arc::clone(&context.session),
        Arc::clone(&context.turn),
        context.call_id.clone(),
        command.to_vec(),
        cwd,
        process_id,
        transcript,
        started_at,
        wake_on_exit,
    );
```

- [ ] **Step 7: Widen `resolve_aggregated_output`'s visibility and add the wake branch to `spawn_exit_watcher`**

In `codex-rs/core/src/unified_exec/async_watcher.rs`, widen `resolve_aggregated_output` so `process_manager.rs` can call it in Task 4:

```rust
pub(super) async fn resolve_aggregated_output(
    transcript: &Arc<Mutex<HeadTailBuffer>>,
    fallback: String,
) -> String {
```

Add a `wake_on_exit: bool` parameter to `spawn_exit_watcher` and act on it after emitting the exec-end event, in both the failure and success branches:

```rust
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_exit_watcher(
    process: Arc<UnifiedExecProcess>,
    session_ref: Arc<Session>,
    turn_ref: Arc<TurnContext>,
    call_id: String,
    command: Vec<String>,
    cwd: PathUri,
    process_id: i32,
    transcript: Arc<Mutex<HeadTailBuffer>>,
    started_at: Instant,
    wake_on_exit: bool,
) {
    let exit_token = process.cancellation_token();
    let output_drained = process.output_drained_notify();

    tokio::spawn(async move {
        exit_token.cancelled().await;
        output_drained.notified().await;

        let duration = Instant::now().saturating_duration_since(started_at);
        let command_display = codex_shell_command::parse_command::shlex_join(&command);
        if let Some(message) = process.failure_message() {
            emit_failed_exec_end_for_unified_exec(
                Arc::clone(&session_ref),
                Arc::clone(&turn_ref),
                call_id,
                command,
                cwd,
                Some(process_id.to_string()),
                Arc::clone(&transcript),
                String::new(),
                message,
                duration,
            )
            .await;
            if wake_on_exit {
                let output = resolve_aggregated_output(&transcript, String::new()).await;
                notify_manage_task_completion(
                    &session_ref,
                    process_id,
                    &command_display,
                    None,
                    &output,
                )
                .await;
            }
        } else {
            let exit_code = process.exit_code().unwrap_or(-1);
            emit_exec_end_for_unified_exec(
                Arc::clone(&session_ref),
                Arc::clone(&turn_ref),
                call_id,
                command,
                cwd,
                Some(process_id.to_string()),
                Arc::clone(&transcript),
                String::new(),
                exit_code,
                duration,
            )
            .await;
            if wake_on_exit {
                let output = resolve_aggregated_output(&transcript, String::new()).await;
                notify_manage_task_completion(
                    &session_ref,
                    process_id,
                    &command_display,
                    Some(exit_code),
                    &output,
                )
                .await;
            }
        }
    });
}

/// Delivers a background task's completion as a real user-role message, starting
/// a new turn if the thread is idle, or queuing it for the next turn otherwise.
///
/// Deliberately does NOT use `Op::InterAgentCommunication` — that would surface
/// as a `ResponseItem::AgentMessage` envelope instead of a genuine user message
/// (see docs/superpowers/specs/2026-07-10-manage-task-schedule-design.md, section 2.1).
async fn notify_manage_task_completion(
    session: &Arc<Session>,
    process_id: i32,
    command_display: &str,
    exit_code: Option<i32>,
    output: &str,
) {
    const MAX_OUTPUT_CHARS: usize = 4000;
    let truncated_output = if output.chars().count() > MAX_OUTPUT_CHARS {
        let mut truncated: String = output.chars().take(MAX_OUTPUT_CHARS).collect();
        truncated.push_str("\n[output truncated]");
        truncated
    } else {
        output.to_string()
    };
    let status = match exit_code {
        Some(code) => format!("exit code {code}"),
        None => "a failure".to_string(),
    };
    let text = format!(
        "Background task {process_id} (`{command_display}`) finished with {status}.\n\n{truncated_output}"
    );
    let item = codex_protocol::models::ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: vec![codex_protocol::models::ContentItem::InputText { text }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    };
    if let Err(err) = session.try_start_turn_if_idle(vec![item]).await {
        session
            .inject_no_new_turn(err.into_input(), /*current_turn_context*/ None)
            .await;
    }
}
```

Update the call sites of `spawn_exit_watcher(...)` in `process_manager.rs` (from Step 6) to pass `wake_on_exit` as the final argument — already done in Step 6's `store_process` edit.

- [ ] **Step 8: Compile**

Run: `cargo check -p codex-core`
Expected: no errors. Fix any import issues (`codex_protocol::models::ResponseItem`/`ContentItem` paths — confirm the exact import path already used elsewhere in `async_watcher.rs` or `core/src/codex_thread.rs`'s `inject_user_message_without_turn`, which constructs the same shape, and match its `use` statements).

- [ ] **Step 9: Run the test and confirm it passes**

Run: `cargo test -p codex-core --test suite wake_on_exit_starts_a_new_turn_with_exit_code -- --nocapture 2>&1 | tail -60`
Expected: PASS.

- [ ] **Step 10: Run the full unified_exec and exec_command suites to confirm no regression**

Run: `cargo test -p codex-core unified_exec 2>&1 | tail -40 && cargo test -p codex-core exec_command 2>&1 | tail -40`
Expected: all pass, same counts as Task 2 Step 1/4 baseline (plus the new test).

- [ ] **Step 11: Commit**

```bash
git add codex-rs/core/src/tools/handlers/unified_exec.rs \
        codex-rs/core/src/tools/handlers/unified_exec/exec_command.rs \
        codex-rs/core/src/unified_exec/mod.rs \
        codex-rs/core/src/unified_exec/process_manager.rs \
        codex-rs/core/src/unified_exec/async_watcher.rs \
        codex-rs/core/tests/suite/manage_task.rs \
        codex-rs/core/tests/suite/mod.rs
git commit -m "feat(unified_exec): add wake_on_exit to proactively deliver background task completion"
```

---

### Task 4: Add `list_all_processes()` and `process_status()` to `UnifiedExecProcessManager`

**Files:**
- Modify: `codex-rs/core/src/unified_exec/process_manager.rs`
- Modify: `codex-rs/core/src/unified_exec/mod_tests.rs` (or wherever `UnifiedExecProcessManager`'s own unit tests live — confirm with `grep -n "mod mod_tests\|#\[path = \"mod_tests" codex-rs/core/src/unified_exec/mod.rs`)

**Interfaces:**
- Produces: `pub(crate) async fn UnifiedExecProcessManager::list_all_processes(&self) -> Vec<ManageTaskEntry>`, `pub(crate) async fn UnifiedExecProcessManager::process_status(&self, process_id: i32) -> Option<ManageTaskStatus>`, and the two new types `ManageTaskEntry { process_id: i32, command: String, running: bool }` / `ManageTaskStatus { running: bool, exit_code: Option<i32>, aggregated_output: String }`, both `#[derive(Debug, Clone)]`, defined in `core/src/unified_exec/mod.rs` next to `ExecCommandRequest`.
- Consumes: `entry.process.has_exited() -> bool`, `entry.process.exit_code() -> Option<i32>` (both `pub(super)` on `UnifiedExecProcess`, reachable from `process_manager.rs` since it's in the same `unified_exec` subtree), `resolve_aggregated_output` (widened to `pub(super)` in Task 3 Step 7).

- [ ] **Step 1: Write the failing unit test**

Find the existing unit test module for `UnifiedExecProcessManager` (likely `codex-rs/core/src/unified_exec/mod_tests.rs`, referenced from `mod.rs` via `#[cfg(test)] #[path = "mod_tests.rs"] mod tests;` or similar — confirm exact location with `grep -rn "process_id_to_prune_from_meta\|list_processes" codex-rs/core/src/unified_exec/*.rs | grep -i test`). Add a new test in that file:

```rust
#[tokio::test]
async fn list_all_processes_includes_exited_entries() {
    let manager = UnifiedExecProcessManager::default();
    // Use whatever existing test helper this file already uses to spawn a
    // trivial process (search this file for an existing `exec_command`-driving
    // test and copy its setup) running `true` (exits immediately, code 0).
    // ... spawn process, wait for exit via existing test helpers ...

    let all = manager.list_all_processes().await;
    assert!(
        all.iter().any(|entry| !entry.running),
        "expected at least one exited entry, got: {all:?}"
    );

    let status = manager
        .process_status(all[0].process_id)
        .await
        .expect("status should exist for a known process_id");
    assert_eq!(status.exit_code, Some(0));
}
```

(This test's exact spawn/wait mechanics must be copied from an existing test in the same file — do not invent a spawn API; the test's purpose is to exercise `list_all_processes`/`process_status` against a real `ProcessEntry`, so match whatever setup pattern the file's other tests already use.)

- [ ] **Step 2: Run it to confirm it fails**

Run: `cargo test -p codex-core list_all_processes_includes_exited_entries -- --nocapture 2>&1 | tail -30`
Expected: FAIL with "no method named `list_all_processes`" (compile error) — expected at this stage.

- [ ] **Step 3: Add the two result types**

In `codex-rs/core/src/unified_exec/mod.rs`, near `ExecCommandRequest`:

```rust
#[derive(Debug, Clone)]
pub(crate) struct ManageTaskEntry {
    pub(crate) process_id: i32,
    pub(crate) command: String,
    pub(crate) running: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ManageTaskStatus {
    pub(crate) running: bool,
    pub(crate) exit_code: Option<i32>,
    pub(crate) aggregated_output: String,
}
```

- [ ] **Step 4: Add the two manager methods**

In `codex-rs/core/src/unified_exec/process_manager.rs`, near `list_processes` (line ~1392):

```rust
    pub(crate) async fn list_all_processes(&self) -> Vec<ManageTaskEntry> {
        let store = self.process_store.lock().await;
        let mut entries = store.processes.values().collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.process_id);
        entries
            .into_iter()
            .map(|entry| ManageTaskEntry {
                process_id: entry.process_id,
                command: entry.hook_command.clone(),
                running: !entry.process.has_exited(),
            })
            .collect()
    }

    pub(crate) async fn process_status(&self, process_id: i32) -> Option<ManageTaskStatus> {
        let (process, transcript) = {
            let store = self.process_store.lock().await;
            let entry = store.processes.get(&process_id)?;
            (Arc::clone(&entry.process), Arc::clone(&entry.transcript))
        };
        let aggregated_output =
            crate::unified_exec::async_watcher::resolve_aggregated_output(
                &transcript,
                String::new(),
            )
            .await;
        Some(ManageTaskStatus {
            running: !process.has_exited(),
            exit_code: process.exit_code(),
            aggregated_output,
        })
    }
```

(Adjust the `resolve_aggregated_output` import path to match however `async_watcher` is actually declared as a submodule in `mod.rs` — it may already be `use`d at the top of `process_manager.rs` under a shorter path; check before adding a fully-qualified call.)

- [ ] **Step 5: Compile and run the test**

Run: `cargo check -p codex-core`
Expected: no errors.

Run: `cargo test -p codex-core list_all_processes_includes_exited_entries -- --nocapture 2>&1 | tail -30`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add codex-rs/core/src/unified_exec/mod.rs codex-rs/core/src/unified_exec/process_manager.rs codex-rs/core/src/unified_exec/mod_tests.rs
git commit -m "feat(unified_exec): add list_all_processes and process_status accessors"
```

---

### Task 5: `manage_task_start` tool

**Files:**
- Create: `codex-rs/core/src/tools/handlers/manage_task_spec.rs`
- Create: `codex-rs/core/src/tools/handlers/manage_task.rs`
- Modify: `codex-rs/core/src/tools/handlers/mod.rs` (export the new module)
- Modify: `codex-rs/core/src/tools/spec_plan.rs` (register the tool behind `Feature::ManageTask`)
- Test: extend `codex-rs/core/tests/suite/manage_task.rs`

**Interfaces:**
- Consumes: `ExecCommandHandler::default().handle_call(invocation) -> Result<ExecCommandToolOutput, FunctionCallError>` (from Task 2), `ExecCommandToolOutput.process_id: Option<i32>`.
- Produces: `manage_task_start(command, cwd?, timeout_ms?) -> { task_id: string }` tool, model-visible when `Feature::ManageTask` is enabled.

- [ ] **Step 1: Write the failing integration test**

Append to `codex-rs/core/tests/suite/manage_task.rs`:

```rust
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manage_task_start_returns_task_id_without_blocking_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mut builder = test_codex().with_config(|config| {
        config
            .features
            .enable(Feature::UnifiedExec)
            .expect("test config should allow feature update");
        config
            .features
            .enable(Feature::ManageTask)
            .expect("test config should allow feature update");
    });
    let TestCodex { codex, .. } = builder.build(&server).await?;

    let call_id = "manage-task-start-test";
    let args = json!({ "command": "sleep 60" });

    mount_sse_sequence(
        &server,
        vec![sse(vec![
            ev_response_created("resp-1"),
            ev_function_call(call_id, "manage_task_start", &serde_json::to_string(&args)?),
            ev_completed("resp-1"),
        ])],
    )
    .await;

    codex
        .submit(Op::UserInput {
            items: vec![codex_protocol::protocol::UserInput::Text {
                text: "start a long-running background task".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            responsesapi_client_metadata: None,
            additional_context: Default::default(),
            thread_settings: Default::default(),
        })
        .await?;

    let turn_complete = wait_for_event(&codex, |msg| matches!(msg, EventMsg::TurnComplete(_))).await;
    assert!(matches!(turn_complete, EventMsg::TurnComplete(_)));

    codex.submit(Op::CleanBackgroundTerminals).await?;
    Ok(())
}
```

- [ ] **Step 2: Run it to confirm it fails**

Run: `cargo test -p codex-core --test suite manage_task_start_returns_task_id_without_blocking_turn -- --nocapture 2>&1 | tail -40`
Expected: FAIL — the model call to `manage_task_start` has no matching tool, so the turn errors out (unknown tool call).

- [ ] **Step 3: Write the tool spec**

Create `codex-rs/core/src/tools/handlers/manage_task_spec.rs`:

```rust
use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;

pub(crate) fn create_manage_task_start_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "command".to_string(),
            JsonSchema::string(Some(
                "The bash command to run in the background.".to_string(),
            )),
        ),
        (
            "cwd".to_string(),
            JsonSchema::string(Some(
                "Working directory for the command. Defaults to the current environment's cwd."
                    .to_string(),
            )),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "manage_task_start".to_string(),
        description: "Run a bash command in the background. Returns a task_id immediately \
            without waiting for the command to finish. Use manage_task_output to check on it, \
            manage_task_list to see all running tasks, and manage_task_stop to kill it. When \
            the task finishes, its exit code and output are automatically delivered as a new \
            message — you do not need to poll if you don't want to."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["command".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}
```

- [ ] **Step 4: Write the handler**

Create `codex-rs/core/src/tools/handlers/manage_task.rs`:

```rust
use crate::function_tool::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::manage_task_spec::create_manage_task_start_tool;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::unified_exec::ExecCommandHandler;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManageTaskStartArgs {
    command: String,
    #[serde(default)]
    cwd: Option<String>,
}

pub struct ManageTaskStartHandler;

impl ToolExecutor<ToolInvocation> for ManageTaskStartHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("manage_task_start")
    }

    fn spec(&self) -> ToolSpec {
        create_manage_task_start_tool()
    }

    fn handle(&self, mut invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolPayload::Function { arguments } = &invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "manage_task_start handler received unsupported payload".to_string(),
                ));
            };
            let args: ManageTaskStartArgs = parse_arguments(arguments)?;

            let mut rewritten = json!({
                "cmd": args.command,
                "tty": false,
                "wake_on_exit": true,
            });
            if let Some(cwd) = args.cwd {
                rewritten["workdir"] = json!(cwd);
            }
            invocation.payload = ToolPayload::Function {
                arguments: serde_json::to_string(&rewritten).map_err(|err| {
                    FunctionCallError::Fatal(format!(
                        "failed to build exec_command payload: {err}"
                    ))
                })?,
            };

            let output = ExecCommandHandler::default().handle_call(invocation).await?;
            let task_id = output.process_id.ok_or_else(|| {
                FunctionCallError::RespondToModel(
                    "background task exited immediately; no task_id available. Check the output \
                    already returned instead of polling."
                        .to_string(),
                )
            })?;

            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                json!({ "task_id": task_id.to_string() }).to_string(),
                Some(true),
            )))
        })
    }
}

impl CoreToolRuntime for ManageTaskStartHandler {}
```

- [ ] **Step 5: Export the new module and make `ExecCommandHandler`/`handle_call` reachable**

In `codex-rs/core/src/tools/handlers/mod.rs`, add:

```rust
pub(crate) mod manage_task;
pub(crate) mod manage_task_spec;
```

Confirm `ExecCommandHandler` is already `pub`/`pub(crate)` and reachable as `crate::tools::handlers::unified_exec::ExecCommandHandler` (it should be, since `spec_plan.rs` already constructs it elsewhere — grep `grep -n "ExecCommandHandler" codex-rs/core/src/tools/spec_plan.rs` to confirm the exact import path used there and match it in `manage_task.rs`'s `use` statement from Step 4).

- [ ] **Step 6: Register the tool behind the feature flag**

In `codex-rs/core/src/tools/spec_plan.rs`, near the `SleepHandler` registration pattern (~line 732-742), add (adjust the surrounding `if features.enabled(...)` block or add a new one):

```rust
    if features.enabled(Feature::ManageTask) {
        planned_tools.add(crate::tools::handlers::manage_task::ManageTaskStartHandler);
    }
```

Add the import at the top of the file, near the existing `use crate::tools::handlers::SleepHandler;`:

```rust
use crate::tools::handlers::manage_task::ManageTaskStartHandler;
```

- [ ] **Step 7: Compile and run the test**

Run: `cargo check -p codex-core`
Expected: no errors.

Run: `cargo test -p codex-core --test suite manage_task_start_returns_task_id_without_blocking_turn -- --nocapture 2>&1 | tail -60`
Expected: PASS.

- [ ] **Step 8: Commit**

```bash
git add codex-rs/core/src/tools/handlers/manage_task.rs \
        codex-rs/core/src/tools/handlers/manage_task_spec.rs \
        codex-rs/core/src/tools/handlers/mod.rs \
        codex-rs/core/src/tools/spec_plan.rs \
        codex-rs/core/tests/suite/manage_task.rs
git commit -m "feat(tools): add manage_task_start tool"
```

---

### Task 6: `manage_task_list`, `manage_task_output`, `manage_task_stop`

**Files:**
- Modify: `codex-rs/core/src/tools/handlers/manage_task_spec.rs` (three more tool specs)
- Modify: `codex-rs/core/src/tools/handlers/manage_task.rs` (three more handlers)
- Modify: `codex-rs/core/src/tools/spec_plan.rs` (register all three)
- Test: extend `codex-rs/core/tests/suite/manage_task.rs`

**Interfaces:**
- Consumes: `UnifiedExecProcessManager::list_all_processes`, `::process_status`, `::terminate_process(process_id: i32) -> bool` (from Task 4 and pre-existing), accessed via `session.services.unified_exec_manager`.
- Produces: `manage_task_list() -> [{ task_id, command, status }]`, `manage_task_output(task_id, wait?) -> { status, exit_code?, output }`, `manage_task_stop(task_id) -> { stopped }`.

- [ ] **Step 1: Write the failing integration test**

Append to `codex-rs/core/tests/suite/manage_task.rs`:

```rust
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manage_task_list_output_and_stop_round_trip() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mut builder = test_codex().with_config(|config| {
        config.features.enable(Feature::UnifiedExec).expect("enable UnifiedExec");
        config.features.enable(Feature::ManageTask).expect("enable ManageTask");
    });
    let TestCodex { codex, .. } = builder.build(&server).await?;

    let start_call_id = "list-output-stop-start";
    let start_args = json!({ "command": "sleep 60" });
    let list_call_id = "list-output-stop-list";
    let stop_call_id = "list-output-stop-stop";

    mount_sse_sequence(
        &server,
        vec![sse(vec![
            ev_response_created("resp-1"),
            ev_function_call(
                start_call_id,
                "manage_task_start",
                &serde_json::to_string(&start_args)?,
            ),
            ev_completed("resp-1"),
        ])],
    )
    .await;

    codex
        .submit(Op::UserInput {
            items: vec![codex_protocol::protocol::UserInput::Text {
                text: "start a background task".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            responsesapi_client_metadata: None,
            additional_context: Default::default(),
            thread_settings: Default::default(),
        })
        .await?;
    wait_for_event(&codex, |msg| matches!(msg, EventMsg::TurnComplete(_))).await;

    mount_sse_sequence(
        &server,
        vec![sse(vec![
            ev_response_created("resp-2"),
            ev_function_call(list_call_id, "manage_task_list", "{}"),
            ev_function_call(
                stop_call_id,
                "manage_task_stop",
                &json!({ "task_id": "placeholder" }).to_string(),
            ),
            ev_completed("resp-2"),
        ])],
    )
    .await;
    // NOTE: this second turn's exact shape (whether list+stop can run in the same
    // turn, and how task_id from the first call_id's output flows into the second)
    // depends on how the mock harness resolves tool_call outputs across a single
    // SSE batch. If the harness does not support referencing a prior call's output
    // within the same mocked turn, split this into two separate turns/mounts:
    // one that calls manage_task_list and asserts the returned task_id, then a
    // second mount that calls manage_task_stop with that exact task_id.

    codex.submit(Op::CleanBackgroundTerminals).await?;
    Ok(())
}
```

- [ ] **Step 2: Run it to confirm it fails**

Run: `cargo test -p codex-core --test suite manage_task_list_output_and_stop_round_trip -- --nocapture 2>&1 | tail -40`
Expected: FAIL — unknown tools `manage_task_list`/`manage_task_stop`.

- [ ] **Step 3: Add the three tool specs**

Append to `codex-rs/core/src/tools/handlers/manage_task_spec.rs`:

```rust
pub(crate) fn create_manage_task_list_tool() -> ToolSpec {
    ToolSpec::Function(ResponsesApiTool {
        name: "manage_task_list".to_string(),
        description: "List all background tasks started with manage_task_start in this \
            session, including whether each is still running."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(BTreeMap::new(), Some(Vec::new()), Some(false.into())),
        output_schema: None,
    })
}

pub(crate) fn create_manage_task_output_tool() -> ToolSpec {
    let properties = BTreeMap::from([(
        "task_id".to_string(),
        JsonSchema::string(Some(
            "The task_id returned by manage_task_start.".to_string(),
        )),
    )]);
    ToolSpec::Function(ResponsesApiTool {
        name: "manage_task_output".to_string(),
        description: "Get the current status and output of a background task, whether it is \
            still running or has finished. Does not wait for the task to finish."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["task_id".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

pub(crate) fn create_manage_task_stop_tool() -> ToolSpec {
    let properties = BTreeMap::from([(
        "task_id".to_string(),
        JsonSchema::string(Some(
            "The task_id returned by manage_task_start.".to_string(),
        )),
    )]);
    ToolSpec::Function(ResponsesApiTool {
        name: "manage_task_stop".to_string(),
        description: "Stop a running background task.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["task_id".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}
```

- [ ] **Step 4: Add the three handlers**

Append to `codex-rs/core/src/tools/handlers/manage_task.rs`:

```rust
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManageTaskIdArgs {
    task_id: String,
}

fn parse_task_id(raw: &str) -> Result<i32, FunctionCallError> {
    raw.parse::<i32>().map_err(|_| {
        FunctionCallError::RespondToModel(format!("unknown task_id: {raw}"))
    })
}

pub struct ManageTaskListHandler;

impl ToolExecutor<ToolInvocation> for ManageTaskListHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("manage_task_list")
    }

    fn spec(&self) -> ToolSpec {
        crate::tools::handlers::manage_task_spec::create_manage_task_list_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let entries = invocation
                .session
                .services
                .unified_exec_manager
                .list_all_processes()
                .await;
            let payload: Vec<_> = entries
                .into_iter()
                .map(|entry| {
                    json!({
                        "task_id": entry.process_id.to_string(),
                        "command": entry.command,
                        "status": if entry.running { "running" } else { "exited" },
                    })
                })
                .collect();
            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                json!(payload).to_string(),
                Some(true),
            )))
        })
    }
}

impl CoreToolRuntime for ManageTaskListHandler {}

pub struct ManageTaskOutputHandler;

impl ToolExecutor<ToolInvocation> for ManageTaskOutputHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("manage_task_output")
    }

    fn spec(&self) -> ToolSpec {
        crate::tools::handlers::manage_task_spec::create_manage_task_output_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolPayload::Function { arguments } = &invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "manage_task_output handler received unsupported payload".to_string(),
                ));
            };
            let args: ManageTaskIdArgs = parse_arguments(arguments)?;
            let process_id = parse_task_id(&args.task_id)?;
            let status = invocation
                .session
                .services
                .unified_exec_manager
                .process_status(process_id)
                .await
                .ok_or_else(|| {
                    FunctionCallError::RespondToModel(format!(
                        "unknown task_id: {}",
                        args.task_id
                    ))
                })?;
            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                json!({
                    "status": if status.running { "running" } else { "exited" },
                    "exit_code": status.exit_code,
                    "output": status.aggregated_output,
                })
                .to_string(),
                Some(true),
            )))
        })
    }
}

impl CoreToolRuntime for ManageTaskOutputHandler {}

pub struct ManageTaskStopHandler;

impl ToolExecutor<ToolInvocation> for ManageTaskStopHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("manage_task_stop")
    }

    fn spec(&self) -> ToolSpec {
        crate::tools::handlers::manage_task_spec::create_manage_task_stop_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolPayload::Function { arguments } = &invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "manage_task_stop handler received unsupported payload".to_string(),
                ));
            };
            let args: ManageTaskIdArgs = parse_arguments(arguments)?;
            let process_id = parse_task_id(&args.task_id)?;
            let stopped = invocation
                .session
                .services
                .unified_exec_manager
                .terminate_process(process_id)
                .await;
            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                json!({ "stopped": stopped }).to_string(),
                Some(true),
            )))
        })
    }
}

impl CoreToolRuntime for ManageTaskStopHandler {}
```

(`session.services.unified_exec_manager` — confirm the exact field access path matches what `exec_command.rs`'s `let manager: &UnifiedExecProcessManager = &session.services.unified_exec_manager;` already uses; `invocation.session` in a `ToolInvocation` is an `Arc<Session>` per the destructure pattern used throughout `exec_command.rs`.)

- [ ] **Step 5: Register the three tools**

In `codex-rs/core/src/tools/spec_plan.rs`, extend the `Feature::ManageTask` block from Task 5 Step 6:

```rust
    if features.enabled(Feature::ManageTask) {
        planned_tools.add(crate::tools::handlers::manage_task::ManageTaskStartHandler);
        planned_tools.add(crate::tools::handlers::manage_task::ManageTaskListHandler);
        planned_tools.add(crate::tools::handlers::manage_task::ManageTaskOutputHandler);
        planned_tools.add(crate::tools::handlers::manage_task::ManageTaskStopHandler);
    }
```

- [ ] **Step 6: Compile and run**

Run: `cargo check -p codex-core`
Expected: no errors.

Run: `cargo test -p codex-core --test suite manage_task -- --nocapture 2>&1 | tail -80`
Expected: all `manage_task*` tests pass. If Step 1's two-tool-calls-in-one-turn assumption doesn't hold against the actual mock harness, split the test per the note left in Step 1 and re-run.

- [ ] **Step 7: Commit**

```bash
git add codex-rs/core/src/tools/handlers/manage_task.rs \
        codex-rs/core/src/tools/handlers/manage_task_spec.rs \
        codex-rs/core/src/tools/spec_plan.rs \
        codex-rs/core/tests/suite/manage_task.rs
git commit -m "feat(tools): add manage_task_list, manage_task_output, manage_task_stop"
```

---

### Task 7: Full end-to-end regression pass

**Files:** none (verification only)

- [ ] **Step 1: Run the complete ManageTask test file**

Run: `cargo test -p codex-core --test suite manage_task -- --nocapture 2>&1 | tail -100`
Expected: all tests pass.

- [ ] **Step 2: Run the full core test suite to check for any unrelated regression**

Run: `cargo test -p codex-core 2>&1 | tail -100`
Expected: no new failures compared to a baseline run on `main` before this branch's changes (if this is slow, at minimum re-run `unified_exec`, `exec_command`, and `manage_task` targeted suites plus `cargo check --workspace`).

- [ ] **Step 3: Run clippy**

Run: `cargo clippy -p codex-core -- -D warnings 2>&1 | tail -100`
Expected: no new warnings introduced by this plan's changes (pre-existing warnings elsewhere are not this plan's responsibility to fix).

- [ ] **Step 4: Update the design spec's status line**

In `docs/superpowers/specs/2026-07-10-manage-task-schedule-design.md`, change the header:

```markdown
- Status: ManageTask implemented; Schedule pending
```

- [ ] **Step 5: Commit**

```bash
git add docs/superpowers/specs/2026-07-10-manage-task-schedule-design.md
git commit -m "docs: mark ManageTask implemented in design spec"
```

---

## Deferred: TUI labeling

The design spec (section 4.3) asked for a `[task]` prefix in `/ps` output to distinguish ManageTask-spawned processes from interactive `exec_command` PTY sessions. This plan deliberately does not implement that: the research backing this plan did not confirm whether `EventMsg::ExecCommandBegin` (or `ChatWidget::track_unified_exec_process_start`, which builds the TUI's `UnifiedExecProcessSummary`) carries enough information to distinguish which tool triggered a given process, and guessing at that wiring would violate this plan's no-fabricated-signatures standard. `/ps` and `/stop` already list and stop ManageTask's background processes with zero code changes (they share the same `unified_exec` process store) — the only gap is the missing label. Follow up with a small research pass on `EventMsg::ExecCommandBegin`'s exact fields before adding this as its own task.
