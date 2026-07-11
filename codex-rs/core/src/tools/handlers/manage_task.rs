use crate::function_tool::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::ExecCommandHandler;
use crate::tools::handlers::manage_task_spec::create_manage_task_start_tool;
use crate::tools::handlers::parse_arguments;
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
                // Internal-only field on `ExecCommandArgs`, never part of the
                // model-visible `exec_command` schema. Setting it here — and
                // only here — is what makes a background task started via
                // `manage_task_start` proactively deliver its exit code as a
                // new turn once it finishes. This must always be `true` for
                // this handler; the model has no way to turn it off.
                "wake_on_exit": true,
            });
            if let Some(cwd) = args.cwd {
                rewritten["workdir"] = json!(cwd);
            }
            invocation.payload = ToolPayload::Function {
                arguments: serde_json::to_string(&rewritten).map_err(|err| {
                    FunctionCallError::Fatal(format!("failed to build exec_command payload: {err}"))
                })?,
            };

            let output = ExecCommandHandler::default()
                .handle_call(invocation)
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
