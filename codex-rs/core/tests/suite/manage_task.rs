use anyhow::Result;
use codex_features::Feature;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_sandbox;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event_match;
use core_test_support::wait_for_event_with_timeout;
use serde_json::json;

// NOTE: The end-to-end wake proof that used to live here
// (`wake_on_exit_starts_a_new_turn_with_exit_code`) drove the wake by passing a
// raw `"wake_on_exit": true` through a plain `exec_command` call. That field is
// no longer honored on the model-facing path (it is not a field of
// `ExecCommandArgs`; only `manage_task_start` enables it out-of-band), and
// `manage_task_start`'s fixed 10s yield makes a fast idle-wake integration test
// impractical. The wake-starts-a-new-turn guarantee is now proven for both the
// success and failure branches by the faster, more reliable unit tests
// `wake_on_exit_success_branch_starts_a_new_turn_when_idle` and
// `wake_on_exit_failure_branch_starts_a_new_turn_when_idle` in
// `core/src/unified_exec/mod_tests.rs`.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manage_task_start_returns_task_id_without_blocking_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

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
    let TestCodex { codex, cwd, .. } = builder.build_with_auto_env(&server).await?;
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd.path());

    let call_id = "manage-task-start-test";
    let args = json!({ "command": "sleep 60" });

    mount_sse_sequence(
        &server,
        vec![
            // Turn 1: model starts the background task.
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "manage_task_start", &serde_json::to_string(&args)?),
                ev_completed("resp-1"),
            ]),
            // Turn 1 (continued): model acknowledges the task started and ends
            // the turn without waiting for the (still-running) background
            // process — that's the "without blocking the turn" this test name
            // promises.
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "started the background task"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    codex
        .submit(Op::UserInput {
            items: vec![UserInput::Text {
                text: "start a long-running background task".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            responsesapi_client_metadata: None,
            additional_context: Default::default(),
            thread_settings: codex_protocol::protocol::ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                ..Default::default()
            },
        })
        .await?;

    // Assert the underlying exec pipeline was actually reached (not just that
    // some turn-ending event eventually showed up): `manage_task_start` must
    // delegate into the same `ExecCommandBegin`/`process_id` machinery that
    // `exec_command` uses, tagged with a live process_id, and it must not have
    // routed through `intercept_apply_patch`'s early-return path.
    let begin_event = wait_for_event_match(&codex, |msg| match msg {
        EventMsg::ExecCommandBegin(ev) if ev.call_id == call_id => Some(ev.clone()),
        _ => None,
    })
    .await;
    assert!(
        begin_event.process_id.is_some(),
        "manage_task_start should start a real background process with a process_id"
    );

    // A generous timeout here: this turn needs a second round-trip to the
    // (mocked) model after the background task starts, and CI/sandboxed
    // environments can be slow enough that the default ~10s budget used by
    // `wait_for_event` is occasionally too tight.
    let turn_complete = wait_for_event_with_timeout(
        &codex,
        |msg| matches!(msg, EventMsg::TurnComplete(_)),
        std::time::Duration::from_secs(30),
    )
    .await;
    assert!(matches!(turn_complete, EventMsg::TurnComplete(_)));

    codex.submit(Op::CleanBackgroundTerminals).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manage_task_start_surfaces_output_for_fast_finishing_command() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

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
    let TestCodex { codex, cwd, .. } = builder.build_with_auto_env(&server).await?;
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd.path());

    let call_id = "manage-task-start-fast-test";
    // `echo hello` finishes almost instantly, well within the exec yield
    // window, so `exec_command` never hands back a `process_id` for it. The
    // handler must surface the real exit code and output directly instead of
    // the old generic "no task_id available" error.
    let args = json!({ "command": "echo hello" });

    let response_mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "manage_task_start", &serde_json::to_string(&args)?),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    codex
        .submit(Op::UserInput {
            items: vec![UserInput::Text {
                text: "run a quick command".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            responsesapi_client_metadata: None,
            additional_context: Default::default(),
            thread_settings: codex_protocol::protocol::ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                ..Default::default()
            },
        })
        .await?;

    let turn_complete = wait_for_event_with_timeout(
        &codex,
        |msg| matches!(msg, EventMsg::TurnComplete(_)),
        std::time::Duration::from_secs(30),
    )
    .await;
    assert!(matches!(turn_complete, EventMsg::TurnComplete(_)));

    let output_text = response_mock
        .function_call_output_text(call_id)
        .expect("missing function_call_output text for manage_task_start call");
    let parsed: serde_json::Value = serde_json::from_str(&output_text)
        .expect("manage_task_start output for a fast command should be JSON");

    assert!(
        parsed.get("task_id").is_none(),
        "a fast-finishing command has nothing to poll, so no task_id should be returned: {parsed}"
    );
    assert_eq!(
        parsed.get("status").and_then(serde_json::Value::as_str),
        Some("exited"),
        "expected status to mark the task as already finished: {parsed}"
    );
    assert_eq!(
        parsed.get("exit_code").and_then(serde_json::Value::as_i64),
        Some(0),
        "expected the real exit code from `echo hello`: {parsed}"
    );
    assert_eq!(
        parsed
            .get("output")
            .and_then(serde_json::Value::as_str)
            .map(str::trim),
        Some("hello"),
        "expected the real command output to be surfaced: {parsed}"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manage_task_list_output_and_stop_round_trip() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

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
    let TestCodex { codex, cwd, .. } = builder.build_with_auto_env(&server).await?;
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd.path());

    // Turn 1: start a long-running background task so there is something
    // real to list/inspect/stop in turn 2. We read the live `process_id`
    // straight off the `ExecCommandBegin` event (the same way
    // `manage_task_start_returns_task_id_without_blocking_turn` does) so
    // that turn 2 can call `manage_task_stop` with the *real* task_id
    // instead of needing the mock harness to thread one tool call's output
    // into another tool call's arguments within the same mocked turn.
    let start_call_id = "list-output-stop-start";
    let start_args = json!({ "command": "sleep 60" });

    mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(
                    start_call_id,
                    "manage_task_start",
                    &serde_json::to_string(&start_args)?,
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "started the background task"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    codex
        .submit(Op::UserInput {
            items: vec![UserInput::Text {
                text: "start a background task".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            responsesapi_client_metadata: None,
            additional_context: Default::default(),
            thread_settings: codex_protocol::protocol::ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy.clone()),
                permission_profile: permission_profile.clone(),
                ..Default::default()
            },
        })
        .await?;

    let begin_event = wait_for_event_match(&codex, |msg| match msg {
        EventMsg::ExecCommandBegin(ev) if ev.call_id == start_call_id => Some(ev.clone()),
        _ => None,
    })
    .await;
    let task_id = begin_event
        .process_id
        .expect("manage_task_start should start a real background process with a process_id")
        .to_string();

    let _turn_one_complete = wait_for_event_with_timeout(
        &codex,
        |msg| matches!(msg, EventMsg::TurnComplete(_)),
        std::time::Duration::from_secs(30),
    )
    .await;

    // Turn 2: list the running tasks and stop the one we just started, both
    // in the same turn. Since `task_id` above is already known ahead of
    // time, `manage_task_stop`'s arguments are literal JSON rather than
    // something threaded through from `manage_task_list`'s output, sidestepping
    // any question of whether the mock harness can resolve one tool call's
    // output into another tool call's arguments within a single mocked turn.
    let list_call_id = "list-output-stop-list";
    let stop_call_id = "list-output-stop-stop";
    let stop_args = json!({ "task_id": task_id });

    let response_mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-3"),
                ev_function_call(list_call_id, "manage_task_list", "{}"),
                ev_function_call(stop_call_id, "manage_task_stop", &stop_args.to_string()),
                ev_completed("resp-3"),
            ]),
            sse(vec![
                ev_response_created("resp-4"),
                ev_assistant_message("msg-4", "listed and stopped"),
                ev_completed("resp-4"),
            ]),
        ],
    )
    .await;

    codex
        .submit(Op::UserInput {
            items: vec![UserInput::Text {
                text: "list background tasks and stop the running one".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            responsesapi_client_metadata: None,
            additional_context: Default::default(),
            thread_settings: codex_protocol::protocol::ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                ..Default::default()
            },
        })
        .await?;

    let _turn_two_complete = wait_for_event_with_timeout(
        &codex,
        |msg| matches!(msg, EventMsg::TurnComplete(_)),
        std::time::Duration::from_secs(30),
    )
    .await;

    let list_output_text = response_mock
        .function_call_output_text(list_call_id)
        .expect("missing function_call_output text for manage_task_list call");
    let list_parsed: serde_json::Value = serde_json::from_str(&list_output_text)
        .expect("manage_task_list output should be JSON");
    let entries = list_parsed
        .as_array()
        .expect("manage_task_list output should be a JSON array");
    assert!(
        entries.iter().any(|entry| {
            entry.get("task_id").and_then(serde_json::Value::as_str) == Some(task_id.as_str())
        }),
        "expected manage_task_list to include the started task: {list_parsed}"
    );

    let stop_output_text = response_mock
        .function_call_output_text(stop_call_id)
        .expect("missing function_call_output text for manage_task_stop call");
    let stop_parsed: serde_json::Value = serde_json::from_str(&stop_output_text)
        .expect("manage_task_stop output should be JSON");
    assert_eq!(
        stop_parsed.get("stopped").and_then(serde_json::Value::as_bool),
        Some(true),
        "expected manage_task_stop to report the task as stopped: {stop_parsed}"
    );

    codex.submit(Op::CleanBackgroundTerminals).await?;
    Ok(())
}

/// Finding 1 regression: a `manage_task_start` command that is still alive when
/// `exec_command` samples liveness but exits within the yield window must
/// deliver its result EXACTLY once (synchronously), never also via a proactive
/// wake. Before the fix, such a command spawned a wake-carrying exit watcher AND
/// reported its exit synchronously, delivering the output twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manage_task_start_fast_command_delivers_output_exactly_once() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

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
    let TestCodex { codex, cwd, .. } = builder.build_with_auto_env(&server).await?;
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd.path());

    let call_id = "manage-task-fast-once";
    // Reliably hit the race window the fix closes: the command is still alive at
    // the moment `exec_command` samples `process_started_alive` (it is sleeping),
    // then exits well within the default 10s yield window.
    let args = json!({ "command": "sleep 0.3 && echo hello" });

    // `mount_sse_sequence` requires every mounted response to be consumed
    // exactly once (it asserts an exact call count), so only the two
    // responses this turn is expected to actually use are mounted here. A
    // duplicate wake (the bug this test guards against) would trigger a
    // THIRD request that has no mounted response to serve it -- the
    // "Background task ... finished" check below is what actually proves the
    // absence of that second delivery; it does not depend on a third
    // response being registered.
    let response_mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "manage_task_start", &serde_json::to_string(&args)?),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    codex
        .submit(Op::UserInput {
            items: vec![UserInput::Text {
                text: "run a quick command".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            responsesapi_client_metadata: None,
            additional_context: Default::default(),
            thread_settings: codex_protocol::protocol::ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                ..Default::default()
            },
        })
        .await?;

    let _turn_complete = wait_for_event_with_timeout(
        &codex,
        |msg| matches!(msg, EventMsg::TurnComplete(_)),
        std::time::Duration::from_secs(30),
    )
    .await;

    // Existing behavior: the fast command's exit is reported synchronously.
    let output_text = response_mock
        .function_call_output_text(call_id)
        .expect("missing function_call_output text for manage_task_start call");
    let parsed: serde_json::Value = serde_json::from_str(&output_text)
        .expect("manage_task_start output for a fast command should be JSON");
    assert!(
        parsed.get("task_id").is_none(),
        "a fast-finishing command has nothing to poll: {parsed}"
    );
    assert_eq!(
        parsed.get("status").and_then(serde_json::Value::as_str),
        Some("exited"),
        "expected the synchronous exited status: {parsed}"
    );
    assert_eq!(
        parsed.get("exit_code").and_then(serde_json::Value::as_i64),
        Some(0),
        "expected the real exit code: {parsed}"
    );
    assert_eq!(
        parsed
            .get("output")
            .and_then(serde_json::Value::as_str)
            .map(str::trim),
        Some("hello"),
        "expected the real command output: {parsed}"
    );

    // New guarantee: NO second delivery. Give any (erroneous) wake ample time to
    // fire (it would fire ~0.3s in), then assert it never injected its
    // "Background task ... finished" completion message into ANY request to the
    // model — whether as a fresh turn or appended to a running turn's input.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let saw_wake_delivery = response_mock
        .requests()
        .iter()
        .any(|request| request.body_contains_text("Background task"));
    assert!(
        !saw_wake_delivery,
        "fast manage_task_start delivered its output twice: a proactive wake message reached the model"
    );

    codex.submit(Op::CleanBackgroundTerminals).await?;
    Ok(())
}

/// Finding 2 regression: `manage_task_list`/`manage_task_output`/`manage_task_stop`
/// must be scoped to `manage_task_start`-originated processes and must NOT
/// touch ordinary interactive `exec_command` PTY sessions — most importantly,
/// `manage_task_stop` must never terminate an unrelated `exec_command` session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manage_task_tools_are_scoped_to_manage_task_processes() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let mut builder = test_codex().with_config(|config| {
        config.use_experimental_unified_exec_tool = true;
        config
            .features
            .enable(Feature::UnifiedExec)
            .expect("test config should allow feature update");
        config
            .features
            .enable(Feature::ManageTask)
            .expect("test config should allow feature update");
    });
    let TestCodex { codex, cwd, .. } = builder.build_with_auto_env(&server).await?;
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd.path());

    // Turn 1: start a PLAIN `exec_command` PTY session (NOT via
    // manage_task_start) and a manage_task_start background task, so the store
    // holds one of each kind. Small yield keeps the plain session alive past the
    // call so it retains a pollable process_id.
    let plain_call_id = "scope-plain-exec";
    let plain_args = json!({ "cmd": "sleep 60", "yield_time_ms": 250 });
    let task_call_id = "scope-manage-task";
    let task_args = json!({ "command": "sleep 60" });

    mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(
                    plain_call_id,
                    "exec_command",
                    &serde_json::to_string(&plain_args)?,
                ),
                ev_function_call(
                    task_call_id,
                    "manage_task_start",
                    &serde_json::to_string(&task_args)?,
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "started both"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    codex
        .submit(Op::UserInput {
            items: vec![UserInput::Text {
                text: "start a plain session and a background task".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            responsesapi_client_metadata: None,
            additional_context: Default::default(),
            thread_settings: codex_protocol::protocol::ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy.clone()),
                permission_profile: permission_profile.clone(),
                ..Default::default()
            },
        })
        .await?;

    let mut plain_pid: Option<String> = None;
    let mut task_pid: Option<String> = None;
    while plain_pid.is_none() || task_pid.is_none() {
        let begin = wait_for_event_match(&codex, |msg| match msg {
            EventMsg::ExecCommandBegin(ev)
                if ev.call_id == plain_call_id || ev.call_id == task_call_id =>
            {
                Some(ev.clone())
            }
            _ => None,
        })
        .await;
        if begin.call_id == plain_call_id {
            plain_pid = begin.process_id;
        } else {
            task_pid = begin.process_id;
        }
    }
    let plain_pid = plain_pid.expect("plain exec_command should have a process_id");
    let task_pid = task_pid.expect("manage_task_start should have a process_id");

    let _turn_one_complete = wait_for_event_with_timeout(
        &codex,
        |msg| matches!(msg, EventMsg::TurnComplete(_)),
        std::time::Duration::from_secs(30),
    )
    .await;

    // Turn 2: list all tasks, and target the PLAIN session's process_id with
    // manage_task_output and manage_task_stop.
    let list_call_id = "scope-list";
    let output_call_id = "scope-output";
    let stop_call_id = "scope-stop";
    let plain_task_id = json!({ "task_id": plain_pid.to_string() });

    let response_mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-3"),
                ev_function_call(list_call_id, "manage_task_list", "{}"),
                ev_function_call(
                    output_call_id,
                    "manage_task_output",
                    &plain_task_id.to_string(),
                ),
                ev_function_call(stop_call_id, "manage_task_stop", &plain_task_id.to_string()),
                ev_completed("resp-3"),
            ]),
            sse(vec![
                ev_response_created("resp-4"),
                ev_assistant_message("msg-4", "inspected"),
                ev_completed("resp-4"),
            ]),
        ],
    )
    .await;

    codex
        .submit(Op::UserInput {
            items: vec![UserInput::Text {
                text: "list tasks and try to inspect/stop the plain session".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            responsesapi_client_metadata: None,
            additional_context: Default::default(),
            thread_settings: codex_protocol::protocol::ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                ..Default::default()
            },
        })
        .await?;

    let _turn_two_complete = wait_for_event_with_timeout(
        &codex,
        |msg| matches!(msg, EventMsg::TurnComplete(_)),
        std::time::Duration::from_secs(30),
    )
    .await;

    // manage_task_list must include ONLY the manage_task task, never the plain
    // exec_command session.
    let list_output_text = response_mock
        .function_call_output_text(list_call_id)
        .expect("missing function_call_output text for manage_task_list call");
    let list_parsed: serde_json::Value =
        serde_json::from_str(&list_output_text).expect("manage_task_list output should be JSON");
    let entries = list_parsed
        .as_array()
        .expect("manage_task_list output should be a JSON array");
    let listed_ids: Vec<String> = entries
        .iter()
        .filter_map(|entry| {
            entry
                .get("task_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect();
    assert!(
        listed_ids.contains(&task_pid.to_string()),
        "manage_task_list should include the manage_task task: {list_parsed}"
    );
    assert!(
        !listed_ids.contains(&plain_pid.to_string()),
        "manage_task_list must NOT include the plain exec_command session: {list_parsed}"
    );

    // manage_task_output on the plain session's process_id is treated like an
    // unknown task_id (its transcript is never dumped).
    let output_output_text = response_mock
        .function_call_output_text(output_call_id)
        .expect("missing function_call_output text for manage_task_output call");
    assert!(
        output_output_text.contains("unknown task_id"),
        "manage_task_output on a plain session must report unknown task_id: {output_output_text}"
    );

    // manage_task_stop on the plain session's process_id must fail with unknown
    // task_id rather than terminating it...
    let stop_output_text = response_mock
        .function_call_output_text(stop_call_id)
        .expect("missing function_call_output text for manage_task_stop call");
    assert!(
        stop_output_text.contains("unknown task_id"),
        "manage_task_stop on a plain session must report unknown task_id: {stop_output_text}"
    );

    // ...and the plain session must still be alive afterward.
    // `list_background_terminals` (the unscoped live-PTY listing) still shows it.
    let live_terminals = codex.list_background_terminals().await;
    assert!(
        live_terminals
            .iter()
            .any(|terminal| terminal.process_id == plain_pid.to_string()),
        "the plain exec_command session must still be alive after a rejected manage_task_stop; live terminals: {live_terminals:?}"
    );

    codex.submit(Op::CleanBackgroundTerminals).await?;
    Ok(())
}
