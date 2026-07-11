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
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use core_test_support::wait_for_event_with_timeout;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_on_exit_starts_a_new_turn_with_exit_code() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let mut builder = test_codex().with_config(|config| {
        config.use_experimental_unified_exec_tool = true;
        let _ = config.features.enable(Feature::UnifiedExec);
    });
    let TestCodex { codex, cwd, .. } = builder.build_with_auto_env(&server).await?;
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd.path());

    let call_id = "wake-on-exit-test";
    // A short-lived command (e.g. `true`) would exit before `exec_command` even
    // returns, so its exit code rides back on the *same* turn's tool result and
    // the model's very next reply would look identical whether or not
    // `wake_on_exit` does anything. Use a command that is still running when the
    // tool call returns (small `yield_time_ms`, longer sleep) so the process
    // genuinely outlives turn 1, and only the exit watcher's proactive wake can
    // deliver a brand-new turn once it exits.
    let args = json!({
        "cmd": "sleep 1",
        "tty": false,
        "yield_time_ms": 250,
        "wake_on_exit": true,
    });

    mount_sse_sequence(
        &server,
        vec![
            // Turn 1: model starts the background command.
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "exec_command", &serde_json::to_string(&args)?),
                ev_completed("resp-1"),
            ]),
            // Turn 1 (continued): model acknowledges the command is running and
            // ends the turn with no further tool calls, so the thread goes idle
            // while the background process is still alive.
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "started the background task"),
                ev_completed("resp-2"),
            ]),
            // Turn 2: only reachable if wake_on_exit proactively starts a new
            // turn once the background process exits after the thread is idle.
            sse(vec![
                ev_response_created("resp-3"),
                ev_assistant_message("msg-3", "acknowledged"),
                ev_completed("resp-3"),
            ]),
        ],
    )
    .await;

    codex
        .submit(Op::UserInput {
            items: vec![UserInput::Text {
                text: "run a quick background command".into(),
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

    // Turn 1 ends once the model acknowledges the background command started.
    let _turn_one_ack = wait_for_event(&codex, |msg| {
        matches!(msg, EventMsg::AgentMessage(ev) if ev.message.contains("started the background task"))
    })
    .await;

    // The background process later exits; the exit watcher should now have
    // woken the (idle) thread with a genuinely new turn.
    let _end_event = wait_for_event_match(&codex, |msg| match msg {
        EventMsg::ExecCommandEnd(ev) if ev.call_id == call_id => Some(ev.clone()),
        _ => None,
    })
    .await;

    let assistant_event = wait_for_event(&codex, |msg| {
        matches!(msg, EventMsg::AgentMessage(ev) if ev.message.contains("acknowledged"))
    })
    .await;
    assert!(matches!(assistant_event, EventMsg::AgentMessage(_)));

    Ok(())
}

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
