//! `browser_batch` (ADR-0017 §11) and how the browser tools' results read:
//! a few lines of text, not JSON.

use crate::mcp::{browser_command, text_result, tool, tools};
use serde_json::{Map, Value, json};

const BATCH: &str = "Run up to 20 browser steps in one call, in order. Prefer it whenever you \
already know the next steps: a whole form with its Continue button, a menu and the item in it. \
Each step is {action, …} with that browser_* tool's own arguments: {\"action\": \"click\", \
\"selector\": \"text=Edit\", \"within\": \"Contoso Ltd\"}, {\"action\": \"fill\", \"ref\": 12, \
\"value\": \"Ada\"}, {\"action\": \"press\", \"key\": \"Enter\"}. All steps are checked before \
any runs. Each waits up to 3 s for its target, so go on in the same batch with what a step \
brings up, by selector (refs exist only for what you have seen): open a menu, then click \
{\"selector\": \"role=option[name=\\\"Finance\\\"]\"}; type into a field that suggests, then click \
its option; save, then follow the next link. End a batch only where you must read something to \
know what to do. It stops at the first step that fails or is blocked, and says which steps \
weren't run. The result ends with what changed on the page \
over the whole batch, so no snapshot is needed afterwards.";

/// The tools that can be steps, by their action's name.
const STEPS: [&str; 18] = [
    "click",
    "fill",
    "type",
    "press",
    "select",
    "paste",
    "scroll",
    "hover",
    "drag",
    "wait_for",
    "navigate",
    "back",
    "forward",
    "dialog",
    "upload",
    "eval",
    "snapshot",
    "screenshot",
];

/// Loaded with the agent's own tools where the agent looks others up when
/// it needs them (Claude Code's tool search): what nearly every task on a
/// page takes. `_meta` means nothing to other agents.
const CORE: [&str; 9] = [
    "browser_navigate",
    "browser_snapshot",
    "browser_batch",
    "browser_click",
    "browser_fill",
    "browser_type",
    "browser_press",
    "browser_select",
    "browser_scroll",
];

pub fn batch_tool() -> Value {
    tool(
        "browser_batch",
        BATCH,
        json!({
            "steps": {
                "type": "array",
                "minItems": 1,
                "maxItems": loft_page_script::MAX_BATCH,
                "items": {
                    "type": "object",
                    "properties": { "action": { "type": "string", "enum": STEPS } },
                    "required": ["action"]
                }
            }
        }),
        &["steps"],
    )
}

pub fn mark_core(tools: &mut [Value]) {
    for tool in tools {
        if CORE.contains(&tool["name"].as_str().unwrap_or_default()) {
            tool["_meta"] = json!({ "anthropic/alwaysLoad": true });
        }
    }
}

/// A batch's steps as the daemon's commands, or everything that is wrong
/// with them: an argument a tool doesn't have, or one of the wrong kind,
/// would otherwise be dropped or fail half-way.
pub fn batch_command(args: &Value) -> Result<Value, String> {
    let Some(steps) = args.get("steps").and_then(Value::as_array) else {
        return Err("browser_batch needs steps, a list of {action, …}".into());
    };
    let tools = tools();
    let mut commands = Vec::new();
    let mut problems = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        match step_command(step, &tools) {
            Ok(command) => commands.push(command),
            Err(why) => problems.push(format!("step {}: {why}", i + 1)),
        }
    }
    if problems.is_empty() {
        Ok(json!({ "action": "batch", "steps": commands }))
    } else {
        Err(format!("nothing was run:\n{}", problems.join("\n")))
    }
}

fn step_command(step: &Value, tools: &[Value]) -> Result<Value, String> {
    let mut args = step
        .as_object()
        .cloned()
        .ok_or("a step is an object: {action, …}")?;
    let action = match args.remove("action") {
        Some(Value::String(action)) => action,
        _ => return Err(format!("needs action, one of {}", STEPS.join(", "))),
    };
    let action = action.trim_start_matches("browser_");
    if !STEPS.contains(&action) {
        return Err(format!(
            "{action:?} can't be a step; the actions are {}",
            STEPS.join(", ")
        ));
    }
    let name = format!("browser_{action}");
    let schema = tools
        .iter()
        .find(|t| t["name"] == name.as_str())
        .map(|t| &t["inputSchema"])
        .ok_or("unknown action")?;
    if args.contains_key("tab") {
        return Err("tab goes with the batch, not with a step".into());
    }
    args.retain(|_, value| !value.is_null());
    for (key, value) in &args {
        let Some(property) = schema["properties"].get(key) else {
            let known: Vec<&str> = schema["properties"]
                .as_object()
                .into_iter()
                .flat_map(Map::keys)
                .map(String::as_str)
                .filter(|k| *k != "tab")
                .collect();
            return Err(format!(
                "{action} has no {key:?} (it takes {})",
                known.join(", ")
            ));
        };
        if !fits(property, value) {
            return Err(format!("{key} can't be {value}"));
        }
    }
    for key in schema["required"].as_array().into_iter().flatten() {
        let key = key.as_str().unwrap_or_default();
        if !args.contains_key(key) {
            return Err(format!("{action} needs {key}"));
        }
    }
    let command = browser_command(&name, &Value::Object(args)).ok_or("unknown action")?;
    serde_json::from_value::<loft_page_script::BrowserCommand>(command.clone())
        .map_err(|e| format!("{action}: {e}"))?;
    Ok(command)
}

/// Whether `value` is of the kind a schema's property says, as far as our
/// own schemas go (types, enums and `anyOf`).
fn fits(property: &Value, value: &Value) -> bool {
    if let Some(any) = property["anyOf"].as_array() {
        return any.iter().any(|one| fits(one, value));
    }
    if let Some(known) = property["enum"].as_array() {
        return known.contains(value);
    }
    match property["type"].as_str() {
        Some("string") => value.is_string(),
        Some("integer") => value.is_u64() || value.is_i64(),
        Some("number") => value.is_number(),
        Some("boolean") => value.is_boolean(),
        Some("object") => value.is_object(),
        Some("array") => value
            .as_array()
            .is_some_and(|items| items.iter().all(|item| fits(&property["items"], item))),
        _ => true,
    }
}

/// An action's result in a line: what it was done to, then whatever else it
/// says that the agent doesn't know already.
fn action_line(action: &str, result: &Value) -> String {
    let Some(map) = result.as_object() else {
        return format!("{action} {result}");
    };
    const DONE_TO: [&str; 4] = ["clicked", "element", "hovered", "dragged"];
    let mut line = action.to_owned();
    if let Some(what) = DONE_TO.iter().find_map(|key| map.get(*key)) {
        line.push(' ');
        line.push_str(&plain(what));
    }
    let mut parts = Vec::new();
    let mut notes = Vec::new();
    for (key, value) in map {
        match key.as_str() {
            "changes" | "url" | "title" | "snapshot" | "data" | "mime_type" | "truncated"
            | "refs" | "ok" => {}
            // As asked, unless there is a warning.
            "value" if !map.contains_key("warning") => {}
            "typed" | "pasted" | "key" | "x" | "y" | "waited_ms" | "html" | "html5" | "count" => {}
            "navigated" | "submitted" if *value == false => {}
            key if DONE_TO.contains(&key) => {}
            "warning" | "note" | "blocked" | "navigation_error" | "still_loading" => {
                notes.push(format!("{key}: {}", plain(value)));
            }
            _ => parts.push(match value {
                Value::Bool(true) => key.replace('_', " "),
                _ => format!("{}: {}", key.replace('_', " "), plain(value)),
            }),
        }
    }
    if !parts.is_empty() {
        line.push_str(&format!(" ({})", parts.join(", ")));
    }
    for note in notes {
        line.push_str("\n  ");
        line.push_str(&note);
    }
    line
}

fn plain(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) if items.iter().all(|i| !i.is_object() && !i.is_array()) => {
            items.iter().map(plain).collect::<Vec<_>>().join(", ")
        }
        other => other.to_string(),
    }
}

/// The result of an action that says what it changed, as text; `None` for
/// any other result.
pub fn action_text(tool: &str, value: &Value) -> Option<Value> {
    let changes = value.get("changes")?.as_str()?;
    if value.get("steps").is_some() {
        return Some(batch_result(value, changes));
    }
    let line = action_line(tool.trim_start_matches("browser_"), value);
    let text = [line.as_str(), changes]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    Some(text_result(text, false))
}

fn batch_result(value: &Value, changes: &str) -> Value {
    let steps = value["steps"].as_array().map_or(&[][..], Vec::as_slice);
    let mut text = String::new();
    let mut pictures = Vec::new();
    for step in steps {
        let result = &step["result"];
        let action = step["action"].as_str().unwrap_or_default();
        let mut line = if action == "eval" {
            format!("eval → {result}")
        } else {
            action_line(action, result)
        };
        if let Some(outline) = result.get("snapshot").and_then(Value::as_str) {
            line = format!("snapshot\n{}", outline.trim_end());
        }
        if let (Some(data), Some(mime)) = (result["data"].as_str(), result["mime_type"].as_str()) {
            pictures.push(json!({ "type": "image", "data": data, "mimeType": mime }));
            line = format!("{action} (picture {})", pictures.len());
        }
        text.push_str(&format!("{}. {line}\n", step["step"]));
    }
    let stopped = value.get("stopped").filter(|s| !s.is_null());
    if let Some(stopped) = stopped {
        text.push_str(&format!(
            "Stopped at step {} ({}): {}\n",
            stopped["step"],
            plain(&stopped["action"]),
            plain(&stopped["why"])
        ));
        let not_run = plain(&value["not_run"]);
        if !not_run.is_empty() {
            text.push_str(&format!("Not run: {not_run}\n"));
        }
    } else {
        text.push_str(&format!("All {} steps ran.\n", steps.len()));
    }
    for key in ["dialog", "note", "dialog_answered"] {
        if let Some(said) = value.get(key) {
            text.push_str(&format!("{key}: {}\n", plain(said)));
        }
    }
    text.push_str(changes);
    let mut result = text_result(text, stopped.is_some());
    if let Some(content) = result["content"].as_array_mut() {
        content.extend(pictures);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_is_checked_whole_before_any_of_it_is_sent() {
        let steps = json!({ "steps": [
            { "action": "click", "selector": "text=Edit", "within": "Contoso Ltd" },
            { "action": "browser_fill", "ref": 3, "value": "Ada" },
            { "action": "drag", "from": 1, "to": "#bin" },
        ] });
        assert_eq!(
            batch_command(&steps).unwrap(),
            json!({ "action": "batch", "steps": [
                { "action": "click", "selector": "text=Edit", "within": "Contoso Ltd" },
                { "action": "fill", "ref_id": 3, "value": "Ada" },
                { "action": "drag", "from": { "ref_id": 1 }, "to": { "selector": "#bin" }, "steps": null },
            ] })
        );
        let wrong = batch_command(&json!({ "steps": [
            { "action": "click", "ref": 1 },
            { "action": "fill", "ref": 1, "text": "Ada" },
            { "action": "press" },
            { "action": "click", "ref": "one" },
            { "action": "handoff", "reason": "x" },
        ] }))
        .unwrap_err();
        for said in [
            "nothing was run",
            "step 2: fill has no \"text\"",
            "step 3: press needs key",
            "step 4: ref can't be",
            "step 5: \"handoff\" can't be a step",
        ] {
            assert!(wrong.contains(said), "{said}: {wrong}");
        }
        assert!(!wrong.contains("step 1"), "{wrong}");
    }

    #[test]
    fn a_stopped_batch_says_what_was_not_run() {
        let value = json!({
            "steps": [{ "step": 1, "action": "fill", "result": { "element": "input \"Name\"", "url": "http://x/" } }],
            "total": 3,
            "stopped": { "step": 2, "action": "click [ref=4]", "why": "div \"Cookies\" is on top of button \"Go\"" },
            "not_run": ["3. press Enter"],
            "changes": "Nothing changed on the page.",
        });
        let result = action_text("browser_batch", &value).unwrap();
        assert_eq!(result["isError"], true);
        assert_eq!(
            result["content"][0]["text"],
            "1. fill input \"Name\"\n\
             Stopped at step 2 (click [ref=4]): div \"Cookies\" is on top of button \"Go\"\n\
             Not run: 3. press Enter\n\
             Nothing changed on the page."
        );
    }
}
