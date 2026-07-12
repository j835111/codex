use super::async_watcher;
use super::head_tail_buffer::HeadTailBuffer;
use super::*;
use crate::codex_thread::BackgroundTerminalInfo;
use crate::exec::ExecCapturePolicy;
use crate::exec::ExecExpiration;
use crate::sandboxing::ExecRequest;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::tests::make_session_and_context;
use crate::session::tests::make_session_and_context_with_rx;
use crate::session::turn_context::TurnContext;
use crate::state::TaskKind;
use crate::tasks::SessionTask;
use crate::tasks::SessionTaskContext;
use crate::tasks::SessionTaskResult;
use crate::tools::context::ExecCommandToolOutput;
use crate::unified_exec::WriteStdinRequest;
use crate::unified_exec::process::OutputHandles;
use codex_exec_server::ExecProcess;
use codex_exec_server::ExecProcessEventReceiver;
use codex_exec_server::ExecProcessFuture;
use codex_exec_server::ProcessId;
use codex_exec_server::ProcessSignal;
use codex_exec_server::ReadResponse;
use codex_exec_server::StartedExecProcess;
use codex_exec_server::WriteResponse;
use codex_exec_server::WriteStatus;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandStatus;
use codex_protocol::protocol::TurnAbortReason;
use codex_sandboxing::SandboxType;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::approx_token_count;
use core_test_support::skip_if_no_remote_env;
use core_test_support::skip_if_sandbox;
use core_test_support::test_codex::test_env as remote_test_env;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

async fn test_session_and_turn() -> (Arc<Session>, Arc<TurnContext>) {
    let (session, turn) = make_session_and_context().await;
    (Arc::new(session), Arc::new(turn))
}

async fn exec_command(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    cmd: &str,
    yield_time_ms: u64,
    workdir: Option<PathBuf>,
) -> Result<ExecCommandToolOutput, UnifiedExecError> {
    exec_command_with_tty(
        session,
        turn,
        cmd,
        yield_time_ms,
        workdir,
        /*tty*/ true,
    )
    .await
}

fn shell_env() -> HashMap<String, String> {
    std::env::vars().collect()
}

fn test_exec_request(
    turn: &TurnContext,
    command: Vec<String>,
    cwd: AbsolutePathBuf,
    env: HashMap<String, String>,
) -> ExecRequest {
    let windows_sandbox_private_desktop = false;
    let permission_profile = turn.permission_profile();
    let network = None;
    let arg0 = None;
    ExecRequest::new(
        command,
        cwd,
        env,
        network,
        /*network_environment_id*/ None,
        ExecExpiration::DefaultTimeout,
        ExecCapturePolicy::ShellTool,
        SandboxType::None,
        turn.config.effective_workspace_roots(),
        turn.windows_sandbox_level,
        windows_sandbox_private_desktop,
        permission_profile,
        arg0,
    )
}

async fn exec_command_with_tty(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    cmd: &str,
    yield_time_ms: u64,
    workdir: Option<PathBuf>,
    tty: bool,
) -> Result<ExecCommandToolOutput, UnifiedExecError> {
    let manager = &session.services.unified_exec_manager;
    let process_id = manager.allocate_process_id().await;
    #[allow(deprecated)]
    let cwd = workdir
        .as_ref()
        .map_or_else(|| turn.cwd.clone(), |workdir| turn.cwd.join(workdir));
    let command = vec!["bash".to_string(), "-lc".to_string(), cmd.to_string()];
    let request = test_exec_request(turn, command.clone(), cwd.clone(), shell_env());

    let process = Arc::new(
        manager
            .open_session_with_prepared_exec_env(
                process_id,
                &request,
                tty,
                Box::new(NoopSpawnLifecycle),
                turn.environments
                    .primary()
                    .expect("turn environment")
                    .environment
                    .as_ref(),
            )
            .await?,
    );
    let context =
        UnifiedExecContext::new(Arc::clone(session), Arc::clone(turn), "call".to_string());
    let started_at = Instant::now();
    let process_started_alive = !process.has_exited() && process.exit_code().is_none();
    if process_started_alive {
        let entry = ProcessEntry {
            process: Arc::clone(&process),
            call_id: context.call_id.clone(),
            process_id,
            cwd: cwd.clone().into(),
            initial_exec_command_active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            hook_command: cmd.to_string(),
            tty,
            network_approval: None,
            session: Arc::downgrade(session),
            last_used: started_at,
            transcript: Arc::new(tokio::sync::Mutex::new(HeadTailBuffer::default())),
            wake_on_exit: false,
        };
        manager
            .process_store
            .lock()
            .await
            .processes
            .insert(process_id, entry);
    }

    let OutputHandles {
        output_buffer,
        output_notify,
        output_closed,
        output_closed_notify,
        cancellation_token,
    } = process.output_handles();
    let deadline = started_at + Duration::from_millis(yield_time_ms);
    let collected = UnifiedExecProcessManager::collect_output_until_deadline(
        &output_buffer,
        &output_notify,
        &output_closed,
        &output_closed_notify,
        &cancellation_token,
        Some(session.subscribe_elicitation_pause_state()),
        deadline,
    )
    .await;
    let wall_time = Instant::now().saturating_duration_since(started_at);
    let text = String::from_utf8_lossy(&collected).to_string();
    let has_exited = process.has_exited();
    let exit_code = process.exit_code();
    let response_process_id = if process_started_alive && !has_exited {
        Some(process_id)
    } else {
        manager.release_process_id(process_id).await;
        None
    };
    if response_process_id.is_some()
        && let Some(entry) = manager
            .process_store
            .lock()
            .await
            .processes
            .get_mut(&process_id)
    {
        entry
            .initial_exec_command_active
            .store(false, std::sync::atomic::Ordering::Release);
    }

    Ok(ExecCommandToolOutput {
        event_call_id: context.call_id,
        chunk_id: generate_chunk_id(),
        wall_time,
        raw_output: collected,
        truncation_policy: turn.model_info.truncation_policy.into(),
        max_output_tokens: None,
        process_id: response_process_id,
        exit_code,
        original_token_count: Some(approx_token_count(&text)),
        hook_command: Some(cmd.to_string()),
    })
}

#[derive(Debug)]
struct TestSpawnLifecycle {
    inherited_fds: Vec<i32>,
}

impl SpawnLifecycle for TestSpawnLifecycle {
    fn inherited_fds(&self) -> Vec<i32> {
        self.inherited_fds.clone()
    }
}

struct BlockingTerminateExecProcess {
    process_id: ProcessId,
    terminate_started: watch::Sender<bool>,
    allow_terminate: Arc<Notify>,
    wake_tx: watch::Sender<u64>,
}

impl BlockingTerminateExecProcess {
    async fn read(&self) -> Result<ReadResponse, codex_exec_server::ExecServerError> {
        Ok(ReadResponse {
            chunks: Vec::new(),
            next_seq: 1,
            exited: false,
            exit_code: None,
            closed: false,
            failure: None,
            sandbox_denied: false,
        })
    }

    async fn write(&self) -> Result<WriteResponse, codex_exec_server::ExecServerError> {
        Ok(WriteResponse {
            status: WriteStatus::Accepted,
        })
    }

    async fn terminate(&self) -> Result<(), codex_exec_server::ExecServerError> {
        let _ = self.terminate_started.send(true);
        self.allow_terminate.notified().await;
        Ok(())
    }
}

impl ExecProcess for BlockingTerminateExecProcess {
    fn process_id(&self) -> &ProcessId {
        &self.process_id
    }

    fn subscribe_wake(&self) -> watch::Receiver<u64> {
        self.wake_tx.subscribe()
    }

    fn subscribe_events(&self) -> ExecProcessEventReceiver {
        ExecProcessEventReceiver::empty()
    }

    fn read(
        &self,
        _after_seq: Option<u64>,
        _max_bytes: Option<usize>,
        _wait_ms: Option<u64>,
    ) -> ExecProcessFuture<'_, ReadResponse> {
        Box::pin(BlockingTerminateExecProcess::read(self))
    }

    fn write(&self, _chunk: Vec<u8>) -> ExecProcessFuture<'_, WriteResponse> {
        Box::pin(BlockingTerminateExecProcess::write(self))
    }

    fn signal(&self, _signal: ProcessSignal) -> ExecProcessFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn terminate(&self) -> ExecProcessFuture<'_, ()> {
        Box::pin(BlockingTerminateExecProcess::terminate(self))
    }
}

async fn blocking_terminate_unified_process(
    process_id: i32,
    terminate_started: watch::Sender<bool>,
    allow_terminate: Arc<Notify>,
) -> anyhow::Result<Arc<UnifiedExecProcess>> {
    let (wake_tx, _wake_rx) = watch::channel(0);
    Ok(Arc::new(
        UnifiedExecProcess::from_exec_server_started(StartedExecProcess {
            process: Arc::new(BlockingTerminateExecProcess {
                process_id: process_id.to_string().into(),
                terminate_started,
                allow_terminate,
                wake_tx,
            }),
        })
        .await?,
    ))
}

async fn write_stdin(
    session: &Arc<Session>,
    process_id: i32,
    input: &str,
    yield_time_ms: u64,
) -> Result<ExecCommandToolOutput, UnifiedExecError> {
    session
        .services
        .unified_exec_manager
        .write_stdin(WriteStdinRequest {
            process_id,
            input,
            yield_time_ms,
            max_output_tokens: None,
            truncation_policy: TruncationPolicy::Tokens(10_000),
        })
        .await
}

#[test]
fn push_chunk_preserves_prefix_and_suffix() {
    let mut buffer = HeadTailBuffer::default();
    buffer.push_chunk(vec![b'a'; UNIFIED_EXEC_OUTPUT_MAX_BYTES]);
    buffer.push_chunk(vec![b'b']);
    buffer.push_chunk(vec![b'c']);

    assert_eq!(buffer.retained_bytes(), UNIFIED_EXEC_OUTPUT_MAX_BYTES);
    let snapshot = buffer.snapshot_chunks();

    let first = snapshot.first().expect("expected at least one chunk");
    assert_eq!(first.first(), Some(&b'a'));
    assert!(snapshot.iter().any(|chunk| chunk.as_slice() == b"b"));
    assert_eq!(
        snapshot
            .last()
            .expect("expected at least one chunk")
            .as_slice(),
        b"c"
    );
}

#[test]
fn head_tail_buffer_default_preserves_prefix_and_suffix() {
    let mut buffer = HeadTailBuffer::default();
    buffer.push_chunk(vec![b'a'; UNIFIED_EXEC_OUTPUT_MAX_BYTES]);
    buffer.push_chunk(b"bc".to_vec());

    let rendered = buffer.to_bytes();
    assert_eq!(rendered.first(), Some(&b'a'));
    assert!(rendered.ends_with(b"bc"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_exec_persists_across_requests() -> anyhow::Result<()> {
    skip_if_sandbox!(Ok(()));

    let (session, turn) = test_session_and_turn().await;
    #[allow(deprecated)]
    let cwd = turn.cwd.clone();

    let open_shell = exec_command(
        &session, &turn, "bash -i", /*yield_time_ms*/ 2_500, /*workdir*/ None,
    )
    .await?;
    let process_id = open_shell.process_id.expect("expected process_id");
    assert_eq!(
        session.list_background_terminals().await,
        vec![BackgroundTerminalInfo {
            item_id: "call".to_string(),
            process_id: process_id.to_string(),
            command: "bash -i".to_string(),
            cwd: cwd.into(),
        }]
    );

    write_stdin(
        &session,
        process_id,
        "export CODEX_INTERACTIVE_SHELL_VAR=codex\n",
        /*yield_time_ms*/ 2_500,
    )
    .await?;

    let out_2 = write_stdin(
        &session,
        process_id,
        "echo $CODEX_INTERACTIVE_SHELL_VAR\n",
        /*yield_time_ms*/ 2_500,
    )
    .await?;
    assert!(
        out_2
            .truncated_output(DEFAULT_MAX_OUTPUT_TOKENS)
            .contains("codex"),
        "expected environment variable output"
    );

    assert!(session.terminate_background_terminal(process_id).await);
    assert!(!session.terminate_background_terminal(process_id).await);
    assert!(session.list_background_terminals().await.is_empty());

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_unified_exec_sessions() -> anyhow::Result<()> {
    skip_if_sandbox!(Ok(()));

    let (session, turn) = test_session_and_turn().await;

    let shell_a = exec_command(
        &session, &turn, "bash -i", /*yield_time_ms*/ 2_500, /*workdir*/ None,
    )
    .await?;
    let session_a = shell_a.process_id.expect("expected process id");

    write_stdin(
        &session,
        session_a,
        "export CODEX_INTERACTIVE_SHELL_VAR=codex\n",
        /*yield_time_ms*/ 2_500,
    )
    .await?;

    let out_2 = exec_command(
        &session,
        &turn,
        "echo $CODEX_INTERACTIVE_SHELL_VAR",
        /*yield_time_ms*/ 2_500,
        /*workdir*/ None,
    )
    .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        out_2.process_id.is_none(),
        "short command should not report a process id if it exits quickly"
    );
    assert!(
        !out_2
            .truncated_output(DEFAULT_MAX_OUTPUT_TOKENS)
            .contains("codex"),
        "short command should run in a fresh shell"
    );

    let out_3 = write_stdin(
        &session,
        shell_a.process_id.expect("expected process id"),
        "echo $CODEX_INTERACTIVE_SHELL_VAR\n",
        /*yield_time_ms*/ 2_500,
    )
    .await?;
    assert!(
        out_3
            .truncated_output(DEFAULT_MAX_OUTPUT_TOKENS)
            .contains("codex"),
        "session should preserve state"
    );

    Ok(())
}

#[tokio::test]
async fn unified_exec_timeouts() -> anyhow::Result<()> {
    skip_if_sandbox!(Ok(()));

    const TEST_VAR_VALUE: &str = "unified_exec_var_123";

    let (session, turn) = test_session_and_turn().await;

    let open_shell = exec_command(
        &session, &turn, "bash -i", /*yield_time_ms*/ 2_500, /*workdir*/ None,
    )
    .await?;
    let process_id = open_shell.process_id.expect("expected process id");

    write_stdin(
        &session,
        process_id,
        format!("export CODEX_INTERACTIVE_SHELL_VAR={TEST_VAR_VALUE}\n").as_str(),
        /*yield_time_ms*/ 2_500,
    )
    .await?;

    let out_2 = write_stdin(
        &session,
        process_id,
        "sleep 5 && echo $CODEX_INTERACTIVE_SHELL_VAR\n",
        /*yield_time_ms*/ 10,
    )
    .await?;
    assert!(
        !out_2
            .truncated_output(DEFAULT_MAX_OUTPUT_TOKENS)
            .contains(TEST_VAR_VALUE),
        "timeout too short should yield incomplete output"
    );

    tokio::time::sleep(Duration::from_secs(7)).await;

    let out_3 = write_stdin(&session, process_id, "", /*yield_time_ms*/ 100).await?;

    assert!(
        out_3
            .truncated_output(DEFAULT_MAX_OUTPUT_TOKENS)
            .contains(TEST_VAR_VALUE),
        "subsequent poll should retrieve output"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_exec_pause_blocks_yield_timeout() -> anyhow::Result<()> {
    skip_if_sandbox!(Ok(()));

    let (session, turn) = test_session_and_turn().await;
    let elicitation = session.services.elicitations.register();

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        drop(elicitation);
    });

    let started = tokio::time::Instant::now();
    let response = exec_command(
        &session,
        &turn,
        "sleep 1 && echo unified-exec-done",
        /*yield_time_ms*/ 250,
        /*workdir*/ None,
    )
    .await?;

    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "pause should block the unified exec yield timeout"
    );
    assert!(
        response
            .truncated_output(DEFAULT_MAX_OUTPUT_TOKENS)
            .contains("unified-exec-done"),
        "exec_command should wait for output after the pause lifts"
    );
    assert!(
        response.process_id.is_none(),
        "completed command should not leave a background process"
    );

    Ok(())
}

#[tokio::test]
#[ignore] // Ignored while we have a better way to test this.
async fn requests_with_large_timeout_are_capped() -> anyhow::Result<()> {
    let (session, turn) = test_session_and_turn().await;

    let result = exec_command(
        &session,
        &turn,
        "echo codex",
        /*yield_time_ms*/ 120_000,
        /*workdir*/ None,
    )
    .await?;

    assert!(result.process_id.is_some());
    assert!(
        result
            .truncated_output(DEFAULT_MAX_OUTPUT_TOKENS)
            .contains("codex")
    );

    Ok(())
}

#[tokio::test]
#[ignore] // Ignored while we have a better way to test this.
async fn completed_commands_do_not_persist_sessions() -> anyhow::Result<()> {
    let (session, turn) = test_session_and_turn().await;
    let result = exec_command(
        &session,
        &turn,
        "echo codex",
        /*yield_time_ms*/ 2_500,
        /*workdir*/ None,
    )
    .await?;

    assert!(
        result.process_id.is_some(),
        "completed command should report a process id"
    );
    assert!(
        result
            .truncated_output(DEFAULT_MAX_OUTPUT_TOKENS)
            .contains("codex")
    );

    assert!(
        session
            .services
            .unified_exec_manager
            .process_store
            .lock()
            .await
            .processes
            .is_empty()
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reusing_completed_process_returns_unknown_process() -> anyhow::Result<()> {
    skip_if_sandbox!(Ok(()));

    let (session, turn) = test_session_and_turn().await;

    let open_shell = exec_command(
        &session, &turn, "bash -i", /*yield_time_ms*/ 2_500, /*workdir*/ None,
    )
    .await?;
    let process_id = open_shell.process_id.expect("expected process id");

    write_stdin(&session, process_id, "exit\n", /*yield_time_ms*/ 2_500).await?;

    tokio::time::sleep(Duration::from_millis(200)).await;

    let err = write_stdin(&session, process_id, "", /*yield_time_ms*/ 100)
        .await
        .expect_err("expected unknown process error");

    match err {
        UnifiedExecError::UnknownProcessId { process_id: err_id } => {
            assert_eq!(err_id, process_id, "process id should match request");
        }
        other => panic!("expected UnknownProcessId, got {other:?}"),
    }

    assert!(
        session
            .services
            .unified_exec_manager
            .process_store
            .lock()
            .await
            .processes
            .is_empty()
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminating_initial_exec_command_rechecks_initial_response_state() -> anyhow::Result<()> {
    let (session, turn) = test_session_and_turn().await;
    let manager = &session.services.unified_exec_manager;
    let process_id = manager.allocate_process_id().await;
    let (terminate_started_tx, mut terminate_started_rx) = watch::channel(false);
    let allow_terminate = Arc::new(Notify::new());
    let process = blocking_terminate_unified_process(
        process_id,
        terminate_started_tx,
        Arc::clone(&allow_terminate),
    )
    .await?;
    #[allow(deprecated)]
    let cwd = turn.cwd.clone();
    manager.process_store.lock().await.processes.insert(
        process_id,
        ProcessEntry {
            process,
            call_id: "call".to_string(),
            process_id,
            cwd: cwd.into(),
            initial_exec_command_active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            hook_command: "sleep 60".to_string(),
            tty: true,
            network_approval: None,
            session: Arc::downgrade(&session),
            last_used: Instant::now(),
            transcript: Arc::new(tokio::sync::Mutex::new(HeadTailBuffer::default())),
            wake_on_exit: false,
        },
    );

    let terminate_task = tokio::spawn({
        let session = Arc::clone(&session);
        async move { session.terminate_background_terminal(process_id).await }
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        terminate_started_rx.wait_for(|started| *started),
    )
    .await
    .expect("terminate should start")
    .expect("terminate signal sender should stay open");

    {
        let mut store = manager.process_store.lock().await;
        let entry = store
            .processes
            .get_mut(&process_id)
            .expect("process should remain stored until initial response returns");
        entry
            .initial_exec_command_active
            .store(false, std::sync::atomic::Ordering::Release);
    }

    allow_terminate.notify_waiters();
    let terminated = tokio::time::timeout(Duration::from_secs(2), terminate_task)
        .await
        .expect("terminate should finish")
        .expect("terminate task should not panic");
    assert!(terminated);
    assert!(
        !manager
            .process_store
            .lock()
            .await
            .processes
            .contains_key(&process_id)
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminating_during_stdin_poll_returns_exited_response() -> anyhow::Result<()> {
    let (session, turn) = test_session_and_turn().await;
    let manager = &session.services.unified_exec_manager;
    let process_id = manager.allocate_process_id().await;
    let (terminate_started_tx, _terminate_started_rx) = watch::channel(false);
    let allow_terminate = Arc::new(Notify::new());
    let process = blocking_terminate_unified_process(
        process_id,
        terminate_started_tx,
        Arc::clone(&allow_terminate),
    )
    .await?;
    #[allow(deprecated)]
    let cwd = turn.cwd.clone();
    let last_used = Instant::now() - Duration::from_secs(1);
    manager.process_store.lock().await.processes.insert(
        process_id,
        ProcessEntry {
            process: Arc::clone(&process),
            call_id: "call".to_string(),
            process_id,
            cwd: cwd.into(),
            initial_exec_command_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            hook_command: "sleep 60".to_string(),
            tty: true,
            network_approval: None,
            session: Arc::downgrade(&session),
            last_used,
            transcript: Arc::new(tokio::sync::Mutex::new(HeadTailBuffer::default())),
            wake_on_exit: false,
        },
    );

    let poll_task = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            write_stdin(&session, process_id, "", /*yield_time_ms*/ 60_000).await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let poll_started = manager
                .process_store
                .lock()
                .await
                .processes
                .get(&process_id)
                .is_some_and(|entry| entry.last_used != last_used);
            if poll_started {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("poll should clone process handles");

    manager.release_process_id(process_id).await;
    allow_terminate.notify_one();
    process.terminate_confirmed().await?;

    let output = tokio::time::timeout(Duration::from_secs(2), poll_task)
        .await
        .expect("poll should finish")
        .expect("poll task should not panic")?;
    assert_eq!(output.process_id, None);
    assert!(manager.process_store.lock().await.processes.is_empty());

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_pipe_commands_preserve_exit_code() -> anyhow::Result<()> {
    let (_, turn) = make_session_and_context().await;
    #[allow(deprecated)]
    let cwd = turn.cwd.clone();
    let request = test_exec_request(
        &turn,
        vec!["bash".to_string(), "-lc".to_string(), "exit 17".to_string()],
        cwd,
        shell_env(),
    );

    let environment = codex_exec_server::Environment::default_for_tests();
    let process = UnifiedExecProcessManager::default()
        .open_session_with_prepared_exec_env(
            /*process_id*/ 1234,
            &request,
            /*tty*/ false,
            Box::new(NoopSpawnLifecycle),
            &environment,
        )
        .await?;

    if !process.has_exited() {
        let exit_signal = process.cancellation_token();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), exit_signal.cancelled())
                .await
                .is_ok(),
            "process did not report exit within timeout"
        );
    }

    assert!(process.has_exited());
    assert_eq!(process.exit_code(), Some(17));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_all_processes_includes_exited_entries() -> anyhow::Result<()> {
    let (session, turn) = test_session_and_turn().await;
    let manager = UnifiedExecProcessManager::default();
    let process_id = manager.allocate_process_id().await;
    #[allow(deprecated)]
    let cwd = turn.cwd.clone();
    let request = test_exec_request(
        &turn,
        vec!["bash".to_string(), "-lc".to_string(), "true".to_string()],
        cwd.clone(),
        shell_env(),
    );

    let process = Arc::new(
        manager
            .open_session_with_prepared_exec_env(
                process_id,
                &request,
                /*tty*/ false,
                Box::new(NoopSpawnLifecycle),
                turn.environments
                    .primary()
                    .expect("turn environment")
                    .environment
                    .as_ref(),
            )
            .await?,
    );

    if !process.has_exited() {
        let exit_signal = process.cancellation_token();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), exit_signal.cancelled())
                .await
                .is_ok(),
            "process did not report exit within timeout"
        );
    }
    assert!(process.has_exited());
    assert_eq!(process.exit_code(), Some(0));

    // Register the (now-exited) process the way a real background
    // (`wake_on_exit: true`) entry stays registered after it exits, so that
    // `list_all_processes`/`process_status` have a real exited `ProcessEntry`
    // to read from the store.
    let entry = ProcessEntry {
        process: Arc::clone(&process),
        call_id: "call-list-all-processes".to_string(),
        process_id,
        cwd: cwd.clone().into(),
        initial_exec_command_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        hook_command: "true".to_string(),
        tty: false,
        network_approval: None,
        session: Arc::downgrade(&session),
        last_used: Instant::now(),
        transcript: Arc::new(tokio::sync::Mutex::new(HeadTailBuffer::default())),
        // A real `manage_task_start`-originated background entry always has
        // `wake_on_exit: true`; `list_all_processes`/`process_status` are now
        // scoped to those, so this test must register it as one.
        wake_on_exit: true,
    };
    manager
        .process_store
        .lock()
        .await
        .processes
        .insert(process_id, entry);

    let all = manager.list_all_processes().await;
    assert!(
        all.iter().any(|entry| !entry.running),
        "expected at least one exited entry, got: {all:?}"
    );

    let status = manager
        .process_status(process_id)
        .await
        .expect("status should exist for a known process_id");
    assert!(!status.running, "expected process_status to report exited");
    assert_eq!(status.exit_code, Some(0));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_exec_uses_remote_exec_server_when_configured() -> anyhow::Result<()> {
    skip_if_sandbox!(Ok(()));
    skip_if_no_remote_env!(Ok(()));

    let remote_test_env = remote_test_env().await?;
    let (_, turn) = make_session_and_context().await;
    let request = test_exec_request(
        &turn,
        vec!["bash".to_string(), "-i".to_string()],
        remote_test_env.cwd().clone(),
        shell_env(),
    );

    let manager = UnifiedExecProcessManager::default();
    let process = manager
        .open_session_with_prepared_exec_env(
            /*process_id*/ 1234,
            &request,
            /*tty*/ true,
            Box::new(NoopSpawnLifecycle),
            remote_test_env.environment(),
        )
        .await?;

    process.write(b"printf 'remote-unified-exec\\n'\n").await?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let crate::unified_exec::process::OutputHandles {
        output_buffer,
        output_notify,
        output_closed,
        output_closed_notify,
        cancellation_token,
    } = process.output_handles();
    let collected = UnifiedExecProcessManager::collect_output_until_deadline(
        &output_buffer,
        &output_notify,
        &output_closed,
        &output_closed_notify,
        &cancellation_token,
        /*pause_state*/ None,
        Instant::now() + Duration::from_millis(2_500),
    )
    .await;

    assert!(String::from_utf8_lossy(&collected).contains("remote-unified-exec"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_exec_server_rejects_inherited_fd_launches() -> anyhow::Result<()> {
    skip_if_sandbox!(Ok(()));
    skip_if_no_remote_env!(Ok(()));

    let remote_test_env = remote_test_env().await?;
    let (_, mut turn) = make_session_and_context().await;
    turn.environments.turn_environments[0].environment =
        Arc::new(remote_test_env.environment().clone());

    #[allow(deprecated)]
    let cwd = turn.cwd.clone();
    let request = test_exec_request(
        &turn,
        vec!["bash".to_string(), "-lc".to_string(), "echo ok".to_string()],
        cwd,
        shell_env(),
    );

    let manager = UnifiedExecProcessManager::default();
    let err = manager
        .open_session_with_prepared_exec_env(
            /*process_id*/ 1234,
            &request,
            /*tty*/ true,
            Box::new(TestSpawnLifecycle {
                inherited_fds: vec![42],
            }),
            turn.environments
                .primary()
                .expect("turn environment")
                .environment
                .as_ref(),
        )
        .await
        .expect_err("expected inherited fd rejection");

    assert_eq!(
        err.to_string(),
        "Failed to create unified exec process: remote exec-server does not support inherited file descriptors"
    );
    Ok(())
}


/// Test-only [`SessionTask`] that blocks forever until its cancellation token
/// fires. Used to force a session into the "busy" state deterministically, so
/// [`Session::try_start_turn_if_idle`] takes its reject-and-inject path instead
/// of spawning a real (network-dependent) turn task.
struct IdleBlockerTask;

impl SessionTask for IdleBlockerTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Regular
    }

    fn span_name(&self) -> &'static str {
        "session_task.test_idle_blocker"
    }

    async fn run(
        self: Arc<Self>,
        _session: Arc<SessionTaskContext>,
        _ctx: Arc<TurnContext>,
        _input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> SessionTaskResult {
        cancellation_token.cancelled().await;
        Ok(None)
    }
}

/// Spawns a real, still-running background process (mirroring what a
/// `wake_on_exit: true` `manage_task_start`-style `exec_command` call does),
/// then forcibly fails it via `UnifiedExecProcess::fail_and_terminate` -- the
/// exact same primitive `process_manager::terminate_process_on_network_denial`
/// calls in production on a background network-sandbox denial -- and starts
/// the real `async_watcher::spawn_exit_watcher` on it with `wake_on_exit: true`.
///
/// Returns the process_id and call_id used, so callers can assert on the
/// resulting events/state.
async fn spawn_and_fail_background_process(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    call_id: &str,
) -> anyhow::Result<i32> {
    let manager = &session.services.unified_exec_manager;
    let process_id = manager.allocate_process_id().await;
    #[allow(deprecated)]
    let cwd = turn.cwd.clone();
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "sleep 30".to_string(),
    ];
    let request = test_exec_request(turn, command.clone(), cwd.clone(), shell_env());

    let process = Arc::new(
        manager
            .open_session_with_prepared_exec_env(
                process_id,
                &request,
                /*tty*/ false,
                Box::new(NoopSpawnLifecycle),
                turn.environments
                    .primary()
                    .expect("turn environment")
                    .environment
                    .as_ref(),
            )
            .await?,
    );
    assert!(
        !process.has_exited(),
        "background process should still be alive before we fail it"
    );

    let context =
        UnifiedExecContext::new(Arc::clone(session), Arc::clone(turn), call_id.to_string());
    let transcript = Arc::new(tokio::sync::Mutex::new(HeadTailBuffer::default()));
    async_watcher::start_streaming_output(&process, &context, Arc::clone(&transcript));

    // Force the exit watcher's FAILURE branch instead of waiting for `sleep 30`
    // to exit cleanly. This is the same primitive
    // `terminate_process_on_network_denial` calls in production on a
    // background network-sandbox denial.
    process.fail_and_terminate("simulated background failure for test".to_string());

    async_watcher::spawn_exit_watcher(
        Arc::clone(&process),
        Arc::clone(session),
        Arc::clone(turn),
        call_id.to_string(),
        command,
        cwd.into(),
        process_id,
        transcript,
        Instant::now(),
        /*wake_on_exit*/ true,
    );

    Ok(process_id)
}

/// Spawns a real, still-running background process (mirroring what a
/// `manage_task_start` call does for a process handed back as still-running),
/// starts its output streaming, and runs the real
/// `async_watcher::spawn_exit_watcher` on it with `wake_on_exit: true`. The
/// command exits cleanly with a distinct non-zero exit code shortly after,
/// exercising the watcher's SUCCESS branch.
async fn spawn_and_finish_background_process(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    call_id: &str,
) -> anyhow::Result<i32> {
    let manager = &session.services.unified_exec_manager;
    let process_id = manager.allocate_process_id().await;
    #[allow(deprecated)]
    let cwd = turn.cwd.clone();
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "sleep 0.3; exit 7".to_string(),
    ];
    let request = test_exec_request(turn, command.clone(), cwd.clone(), shell_env());

    let process = Arc::new(
        manager
            .open_session_with_prepared_exec_env(
                process_id,
                &request,
                /*tty*/ false,
                Box::new(NoopSpawnLifecycle),
                turn.environments
                    .primary()
                    .expect("turn environment")
                    .environment
                    .as_ref(),
            )
            .await?,
    );
    assert!(
        !process.has_exited(),
        "background process should still be alive when the exit watcher is armed"
    );

    let context =
        UnifiedExecContext::new(Arc::clone(session), Arc::clone(turn), call_id.to_string());
    let transcript = Arc::new(tokio::sync::Mutex::new(HeadTailBuffer::default()));
    async_watcher::start_streaming_output(&process, &context, Arc::clone(&transcript));

    async_watcher::spawn_exit_watcher(
        Arc::clone(&process),
        Arc::clone(session),
        Arc::clone(turn),
        call_id.to_string(),
        command,
        cwd.into(),
        process_id,
        transcript,
        Instant::now(),
        /*wake_on_exit*/ true,
    );

    Ok(process_id)
}

/// SUCCESS-branch analog of `wake_on_exit_failure_branch_starts_a_new_turn_when_idle`
/// and the removed integration test `wake_on_exit_starts_a_new_turn_with_exit_code`:
/// a cleanly-exiting `wake_on_exit` background process, once it finishes while
/// the thread is idle, must proactively start a genuinely new turn carrying its
/// real exit code. `active_turn` flips synchronously inside
/// `try_start_turn_if_idle` (before the spawned turn task runs), so observing it
/// `Some` here proves a real new turn started -- not a coincidental pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_on_exit_success_branch_starts_a_new_turn_when_idle() -> anyhow::Result<()> {
    let (session, turn, rx_event) = make_session_and_context_with_rx().await;
    let call_id = "wake-on-exit-success-idle";

    assert!(
        session.active_turn.lock().await.is_none(),
        "session should start idle"
    );

    spawn_and_finish_background_process(&session, &turn, call_id).await?;

    // The exit watcher's success (non-failure) branch emits an ExecCommandEnd
    // carrying the process's *real* exit code once it exits. The event's
    // `ExecCommandStatus` is derived purely from that exit code (0 => Completed,
    // non-zero => Failed; see `emit_exec_stage` in tools/events.rs), so a clean
    // `exit 7` surfaces as `Failed` with `exit_code == 7`. The load-bearing
    // assertion here is `exit_code == 7`: it proves the watcher took the SUCCESS
    // (non-failure) branch, which reports the real exit code, rather than the
    // FAILURE branch, which hardcodes `exit_code == -1` (see
    // `wake_on_exit_failure_branch_starts_a_new_turn_when_idle`). A non-zero
    // exit code is not a process failure -- `ExecCommandStatus::Failed` at the
    // protocol level and the watcher's failure-message branch are distinct.
    let end_event = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = rx_event.recv().await.expect("event channel open");
            if let EventMsg::ExecCommandEnd(ev) = event.msg
                && ev.call_id == call_id
            {
                return ev;
            }
        }
    })
    .await
    .expect("timed out waiting for ExecCommandEnd");
    assert_eq!(end_event.status, ExecCommandStatus::Failed);
    assert_eq!(end_event.exit_code, 7);

    let started_new_turn = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if session.active_turn.lock().await.is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    assert!(
        started_new_turn,
        "wake_on_exit should have started a new turn while the thread was idle"
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    Ok(())
}

/// Covers `async_watcher::spawn_exit_watcher`'s FAILURE branch (used when a
/// background process crashes rather than exiting cleanly instead of the
/// SUCCESS branch a clean `sleep`/exit-code path takes) and confirms that,
/// when the thread is idle, it genuinely starts a new turn -- the same
/// wake-mechanism proof `wake_on_exit_success_branch_starts_a_new_turn_when_idle`
/// (above) gives for the clean-exit path, just for the failure path (see the
/// doc comment on `wake_on_exit_failure_message_is_not_an_exit_code` below for
/// why a full SSE-mocked integration test wasn't feasible here).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_on_exit_failure_branch_starts_a_new_turn_when_idle() -> anyhow::Result<()> {
    let (session, turn, rx_event) = make_session_and_context_with_rx().await;
    let call_id = "wake-on-exit-failure-idle";

    assert!(
        session.active_turn.lock().await.is_none(),
        "session should start idle"
    );

    spawn_and_fail_background_process(&session, &turn, call_id).await?;

    // The exit watcher's failure branch should emit a Failed ExecCommandEnd
    // (exit_code -1, not a clean exit code) for the call.
    let end_event = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = rx_event.recv().await.expect("event channel open");
            if let EventMsg::ExecCommandEnd(ev) = event.msg
                && ev.call_id == call_id
            {
                return ev;
            }
        }
    })
    .await
    .expect("timed out waiting for ExecCommandEnd");
    assert_eq!(end_event.status, ExecCommandStatus::Failed);
    assert_eq!(end_event.exit_code, -1);

    // Because wake_on_exit was set and the thread was idle,
    // notify_manage_task_completion's call to try_start_turn_if_idle should
    // have genuinely started a new turn. `active_turn` flips synchronously
    // inside that call (before the spawned turn task itself does anything),
    // so once it is observed `Some` here, a real new turn has started -- this
    // is not a coincidental pass.
    let started_new_turn = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if session.active_turn.lock().await.is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    assert!(
        started_new_turn,
        "wake_on_exit should have started a new turn while the thread was idle"
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    Ok(())
}

/// Covers the exact wake-up message text `notify_manage_task_completion`
/// produces on the FAILURE branch: it must say "a failure", never "exit code
/// N" (that's the SUCCESS-branch phrasing, see `async_watcher.rs`'s `status`
/// formatting), since a crashed background process has no exit code to report.
///
/// A full end-to-end proof (real SSE-mocked second turn, mirroring
/// `wake_on_exit_starts_a_new_turn_with_exit_code`) was attempted first using
/// `core_test_support::test_codex()`, but that harness builds `Codex`/session
/// objects against the *plain* (non-`#[cfg(test)]`) compilation of `codex-core`
/// that `core_test_support` itself depends on, whereas this file compiles as
/// part of `codex-core`'s *own* `--cfg test` unit-test build. Those are two
/// distinct compilations of the same crate, so `pub(crate)` fields (like
/// `CodexThread::codex` / `Codex::session`, needed to reach
/// `unified_exec_manager` and force the failure) are private from this test's
/// perspective (`error[E0616]`), even though the source is identical -- a hard
/// compiler boundary, not a design choice. The other realistic option (a
/// `tests/suite` integration test triggering the failure via real
/// network-sandbox denial, as `unified_exec_network_denial_emits_failed_background_end_event`
/// already does) proved unreliable in this dev container (see the doc comment
/// above `spawn_and_fail_background_process`'s caller).
///
/// So instead: put the session into a deterministic "busy" state with a
/// controlled [`IdleBlockerTask`] first. That makes
/// `notify_manage_task_completion`'s `try_start_turn_if_idle` call reject with
/// `Busy` and fall into `Session::inject_no_new_turn`, which appends the
/// wake-up message directly onto the *currently running* task's pending input
/// -- no new task is spawned, so there is no race to drain it before this test
/// can inspect it (unlike the idle/accept path, which spawns a real
/// network-dependent turn task).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_on_exit_failure_message_is_not_an_exit_code() -> anyhow::Result<()> {
    let (session, turn) = make_session_and_context().await;
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    // Occupy the session deterministically so the wake-up message is injected
    // into pending input rather than triggering a real (network-dependent)
    // turn task.
    session
        .spawn_task(Arc::clone(&turn), Vec::new(), IdleBlockerTask)
        .await;
    assert!(session.active_turn.lock().await.is_some());

    let call_id = "wake-on-exit-failure-busy";
    spawn_and_fail_background_process(&session, &turn, call_id).await?;

    let pending_text = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let pending = session
                .input_queue
                .get_pending_input(&session.active_turn)
                .await;
            for item in pending {
                if let TurnInput::ResponseItem(ResponseItem::Message { role, content, .. }) = item
                    && role == "user"
                {
                    for part in content {
                        if let ContentItem::InputText { text } = part
                            && text.contains("Background task")
                        {
                            return text;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for the wake-up message to be injected");

    assert!(
        pending_text.contains("finished with a failure"),
        "expected the failure wake-up message to say 'a failure'; got: {pending_text:?}"
    );
    assert!(
        !pending_text.contains("finished with exit code"),
        "failure wake-up message should not claim an exit code; got: {pending_text:?}"
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    Ok(())
}
