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
