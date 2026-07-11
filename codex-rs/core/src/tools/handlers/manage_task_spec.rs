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
            without waiting for the command to finish, unless the command finishes very \
            quickly, in which case its exit code and output are returned directly instead \
            of a task_id (there is nothing left to poll). Use manage_task_output to check on \
            a still-running task, manage_task_list to see all running tasks, and \
            manage_task_stop to kill one. When a still-running task finishes, its exit code \
            and output are automatically delivered as a new message — you do not need to \
            poll if you don't want to."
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
