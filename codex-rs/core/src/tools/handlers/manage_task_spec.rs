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
