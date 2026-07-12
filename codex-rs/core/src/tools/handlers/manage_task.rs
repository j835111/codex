use crate::function_tool::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::ExecCommandHandler;
use crate::tools::handlers::manage_task_spec::create_manage_task_list_tool;
use crate::tools::handlers::manage_task_spec::create_manage_task_output_tool;
use crate::tools::handlers::manage_task_spec::create_manage_task_start_tool;
use crate::tools::handlers::manage_task_spec::create_manage_task_stop_tool;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use crate::unified_exec::DEFAULT_MAX_OUTPUT_TOKENS;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::formatted_truncate_text;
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
            });
            if let Some(cwd) = args.cwd {
                rewritten["workdir"] = json!(cwd);
            }
            invocation.payload = ToolPayload::Function {
                arguments: serde_json::to_string(&rewritten).map_err(|err| {
                    FunctionCallError::Fatal(format!("failed to build exec_command payload: {err}"))
                })?,
            };

            // `wake_on_exit` is passed out-of-band here rather than through the
            // rewritten JSON: it is NOT a field of `ExecCommandArgs`, so it can
            // only be enabled via this dedicated argument. Setting it `true` —
            // and only here — is what makes a background task started via
            // `manage_task_start` proactively deliver its exit code as a new
            // turn once it finishes. The model has no way to turn it on or off.
            let output = ExecCommandHandler::default()
                .handle_call(invocation, /*wake_on_exit*/ true)
                .await?;

            match output.process_id {
                Some(task_id) => Ok(boxed_tool_output(FunctionToolOutput::from_text(
                    json!({ "task_id": task_id.to_string() }).to_string(),
                    Some(true),
                ))),
                None => {
                    // The command already finished within the exec yield window, so
                    // there is no still-running process to hand back a pollable
                    // `task_id` for. Surface the real result (exit code + output)
                    // instead of discarding it behind a generic error — `output`
                    // already carries the command's actual bytes and exit code.
                    let output_text = output.truncated_output(output.model_output_max_tokens());
                    Ok(boxed_tool_output(FunctionToolOutput::from_text(
                        json!({
                            "status": "exited",
                            "exit_code": output.exit_code,
                            "output": output_text,
                        })
                        .to_string(),
                        Some(true),
                    )))
                }
            }
        })
    }
}

impl CoreToolRuntime for ManageTaskStartHandler {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManageTaskIdArgs {
    task_id: String,
}

fn parse_task_id(raw: &str) -> Result<i32, FunctionCallError> {
    raw.parse::<i32>()
        .map_err(|_| FunctionCallError::RespondToModel(format!("unknown task_id: {raw}")))
}

pub struct ManageTaskListHandler;

impl ToolExecutor<ToolInvocation> for ManageTaskListHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("manage_task_list")
    }

    fn spec(&self) -> ToolSpec {
        create_manage_task_list_tool()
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
        create_manage_task_output_tool()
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
            // `aggregated_output` is only bounded by `HeadTailBuffer`'s
            // byte-level retention cap (`UNIFIED_EXEC_OUTPUT_MAX_BYTES`, 1
            // MiB) — far larger than the token budget every other
            // exec-output-facing tool result respects (`exec_command`'s
            // default of `DEFAULT_MAX_OUTPUT_TOKENS` via
            // `ExecCommandToolOutput::truncated_output`). Apply the same
            // default token-budget truncation here so a chatty background
            // task can't blow past what the model would ever see through
            // `manage_task_start`/`exec_command`.
            let output = formatted_truncate_text(
                &status.aggregated_output,
                TruncationPolicy::Tokens(DEFAULT_MAX_OUTPUT_TOKENS),
            );
            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                json!({
                    "status": if status.running { "running" } else { "exited" },
                    "exit_code": status.exit_code,
                    "output": output,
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
        create_manage_task_stop_tool()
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
            // `terminate_process` is shared with other unified_exec paths and
            // will happily kill ANY process_id. Scope this handler to
            // manage_task-started tasks first so a stray/hostile `task_id` can
            // never terminate an unrelated interactive `exec_command` session.
            if !invocation
                .session
                .services
                .unified_exec_manager
                .is_manage_task_process(process_id)
                .await
            {
                return Err(FunctionCallError::RespondToModel(format!(
                    "unknown task_id: {}",
                    args.task_id
                )));
            }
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
