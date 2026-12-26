//! The parent delegates. A worker can only send messages back to its parent.
use super::{Catalog, Tool, function};
use serde_json::json;

pub(super) fn parent(catalog: &Catalog) -> Tool {
    let mut properties = json!({
        "action":{"type":"string","enum":["message","reply","steer","wait","status","stop","close","approve","deny"]},
        "name":{"type":"string","description":"Choose a short worker name, e.g. scout. Reuse it for follow-ups.","pattern":"^[A-Za-z0-9_-]{1,64}$"},
        "message":{"type":"string","description":"Task, follow-up, steering or reply."},
        "task":{"type":"string","description":"Synchronous task shorthand. Omit action and message for this form."},
        "message_id":{"type":"string","description":"Optional unique ID to deduplicate a task for this worker."},
        "provider":{"type":"string","description":"Provider ID for a new worker only. Must be provided together with model (and effort when the target model supports thinking levels)."},
        "model":{"type":"string","description":"Model ID for a new worker only. Must be provided together with provider (and effort when the target model supports thinking levels)."},
        "effort":{"type":"string","description":"Thinking level for a new worker only. Must be provided together with provider and model."},
        "instructions":{"type":"string","description":"Standing instructions for a new worker, separate from its task."},
        "report":{"type":"string","enum":["final","every_turn","never"],"description":"Report on assigned work, on all turns, or on failures only."},
        "approval_id":{"type":"string","description":"Exact pending request ID for approve or deny."},
        "agents":{"type":"array","minItems":1,"maxItems":256,"uniqueItems":true,"items":{"type":"string"},"description":"For close only. Supply several names instead of name."}
    });
    if !catalog.agents.is_empty() {
        properties["profile"] = json!({"type":"string", "enum":catalog.profile_names(),
            "description":"Optional role for a new worker only. Omit for follow-ups."});
    }
    function(
        "subagent",
        concat!(
            "Send name and task for a synchronous result. Use action message with name and message to start or queue asynchronous work. Batch independent assignments. ",
            "Workers inherit session tools and MCP servers subject to their profile and cannot delegate. ",
            "Use reply for questions, steer for running work, wait for a report, status for progress, stop to cancel, close to archive read-only history and release the name. ",
            "Review exact arguments before approve or deny. Never approve outside the user's authorization."
        ),
        properties,
        &[],
    )
}

pub(super) fn worker() -> Tool {
    function(
        "subagent",
        "Send a message to parent. Progress stays in your view. Findings, blockers and questions notify the parent. A question waits for a reply.",
        json!({"action":{"type":"string","enum":["message"]},"name":{"type":"string","enum":["parent"]},
               "kind":{"type":"string","enum":["progress","finding","blocked","question"]},"message":{"type":"string"}}),
        &["action", "name", "kind", "message"],
    )
}
