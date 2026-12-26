//! The tools the model can call: how they are described to it, and what kind of tool each one is.

use std::sync::LazyLock;

use serde_json::{json, Map, Value};

use crate::desktop::capture::Frame;

/// Of the 64x36 cells frames are compared on: a spinner, caret or the cursor stays at or below this; a new button or
/// dialog does not.
pub use crate::desktop::capture::CHANGED_CELLS;
pub use crate::tools::STILL_MS;

const PATIENCE_MS: u32 = 800; // how much longer to wait while nothing at all has changed: a busy app can take over a second to react
const CAPTION_CHARS: usize = 32;

struct Registry {
    tools: Vec<Value>,
    powershell: Value,
    raycast: Value,
}

static REGISTRY: LazyLock<Registry> = LazyLock::new(|| {
    let mut file: Value = serde_json::from_str(include_str!("tools.json")).expect("tools.json is part of the program");
    let mut take = |name: &str| file[name].take();
    let (tools, powershell, raycast) = (take("tools"), take("powershell"), take("raycast"));
    let Value::Array(tools) = tools else { panic!("tools.json lists its tools") };
    Registry { tools, powershell, raycast }
});

/// The declarations to send to the model, with the tools of the browser bridge last.
pub fn declarations(powershell: bool, raycast: bool, browser: &[Value]) -> Vec<Value> {
    let registry = &*REGISTRY;
    let optional = [(powershell, &registry.powershell), (raycast, &registry.raycast)];
    let optional = optional.into_iter().filter(|(available, _)| *available).map(|(_, declaration)| declaration);
    registry.tools.iter().chain(optional).chain(browser).cloned().collect()
}

// Gemini declarations spell types in capitals ("STRING"); JSON Schema wants them lower case.
fn json_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(fields) => fields.iter().map(|(name, value)| match value {
            Value::String(kind) if name == "type" => (name.clone(), kind.to_lowercase().into()),
            other => (name.clone(), json_schema(other)),
        }).collect::<Map<_, _>>().into(),
        Value::Array(items) => items.iter().map(json_schema).collect(),
        other => other.clone(),
    }
}

/// A declaration in the form the OpenAI API takes.
pub fn openai_tool(declaration: &Value) -> Value {
    let filled = |name: &str| declaration.get(name).filter(|v| v.as_object().is_some_and(|fields| !fields.is_empty()));
    let parameters = match (filled("parameters_json_schema"), filled("parameters")) {
        (Some(schema), _) => schema.clone(),
        (None, Some(schema)) => json_schema(schema),
        (None, None) => json!({"type": "object", "properties": {}}),
    };
    json!({
        "type": "function", "name": declaration["name"],
        "description": declaration["description"].as_str().unwrap_or_default(),
        "parameters": parameters, "strict": false,
    })
}

/// Whether a tool reads the desktop and changes nothing, so that it needs no place in the order of actions.
pub fn only_observes(name: &str) -> bool {
    matches!(name, "look" | "find_element" | "list_windows")
}

/// Whether a tool draws on the overlay.
pub fn draws(name: &str) -> bool {
    matches!(name, "show_text" | "point_at" | "annotate")
}

/// Whether a tool's effect is expected on the desktop, so that an unchanged screen says something about it.
pub fn shows_on_screen(name: &str) -> bool {
    // The overlay is left out of screen captures. A command answers with its output, and wait reports on its own.
    !only_observes(name) && !draws(name) && !matches!(name, "wait" | "run_powershell" | "request_confirmation")
}

pub fn has_error(result: &Value) -> bool {
    result.get("error").is_some_and(|error| !error.is_null())
}

/// How much longer to wait for a call to show while the screen has not changed at all.
pub fn patience_ms(name: &str, result: &Value) -> u32 {
    if shows_on_screen(name) && !has_error(result) { PATIENCE_MS } else { 0 }
}

/// The result, saying so if the action worked as far as its tool knows but no part of the screen has changed.
pub fn label_unchanged(name: &str, mut result: Value, before: Option<&Frame>, after: &Frame) -> Value {
    // A single changed cell is enough here: a ticked box or a short word is an effect, though too small to be a new
    // screen. Browser tools answer from the page itself.
    let acted = crate::tools::handles(name) && shows_on_screen(name) && !has_error(&result);
    if acted && before.is_some_and(|before| after.changed_cells(before) == 0) {
        result["screen"] = "unchanged".into();
    }
    result
}

/// Whether a tool can take seconds. Such a tool is declared non-blocking, so that the model keeps hearing and
/// answering the user while it runs. The rest stay blocking: input tools finish at once, raycast is a short burst of
/// keys into whatever has focus, and request_confirmation is a gate the model must not talk or act past.
pub fn runs_in_background(name: &str, is_browser_tool: bool) -> bool {
    matches!(name, "wait" | "run_powershell" | "launch_app") || is_browser_tool
}

fn trimmed(args: &Value, name: &str) -> String {
    let text = args[name].as_str().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= CAPTION_CHARS {
        return text;
    }
    text.chars().take(CAPTION_CHARS - 1).chain(['\u{2026}']).collect()
}

/// Short caption while a tool is running; empty for tools that own the overlay.
pub fn tool_status(name: &str, args: &Value) -> String {
    let about = |argument: &str, with: &str, without: &str| match trimmed(args, argument) {
        text if text.is_empty() => without.to_owned(),
        text => format!("{with}{text}"),
    };
    match name {
        "show_text" | "request_confirmation" => "",
        "launch_app" => return about("name", "Opening ", "Opening app"),
        "run_powershell" => "Running command",
        "wait" => "Waiting for screen",
        "look" => "Checking screen",
        "list_windows" => "Checking windows",
        "focus_window" => "Switching window",
        "close_window" => "Closing window",
        "hover" => "Hovering",
        "raycast" => return about("query", "Raycast: ", "Opening Raycast"),
        "click_named" => return about("name", "Clicking ", "Clicking"),
        "click" | "click_all" => "Clicking",
        "type_text" => "Typing",
        "press_keys" => return about("combo", "Pressing ", "Pressing keys"),
        "scroll" => "Scrolling",
        "find_element" => return about("name", "Looking for ", "Looking for control"),
        "new_page" | "navigate_page" => "Opening page",
        "read_page" => "Reading page",
        "click_element" | "fill_element" => "Updating page",
        other => return format!("Running {}", other.replace('_', " ")),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::testing::golden_json;

    #[test]
    fn declarations_match_the_python_worker() {
        // Compared as text, because the model reads the fields in this order.
        let expected = golden_json("declarations.json");
        assert_eq!(Value::from(declarations(false, false, &[])).to_string(), expected.to_string());
        let all = declarations(true, true, &[]);
        let optional = [golden_json("declaration_powershell.json"), golden_json("declaration_raycast.json")];
        assert_eq!(Value::from(all[expected.as_array().unwrap().len()..].to_vec()).to_string(), Value::from(optional.to_vec()).to_string());
        let openai: Value = all.iter().map(openai_tool).collect();
        assert_eq!(openai.to_string(), golden_json("openai_tools.json").to_string());
    }

    #[test]
    fn every_declared_tool_is_executable() {
        for declaration in declarations(true, true, &[]) {
            assert!(crate::tools::handles(declaration["name"].as_str().unwrap()), "{declaration}");
        }
    }

    #[test]
    fn optional_tools_follow_what_is_available() {
        let base = declarations(false, false, &[]).len();
        let names = |powershell, raycast, browser: &[Value]| -> Vec<String> {
            let declared = declarations(powershell, raycast, browser);
            declared[base..].iter().map(|d| d["name"].as_str().unwrap().to_owned()).collect()
        };
        assert_eq!(names(true, false, &[]), ["run_powershell"]);
        assert_eq!(names(false, true, &[json!({"name": "read_page"})]), ["raycast", "read_page"]);
    }

    #[test]
    fn status_captions_match_the_python_worker() {
        for case in golden_json("tool_status.json").as_array().unwrap() {
            assert_eq!(json!(tool_status(case[0].as_str().unwrap(), &case[1])), case[2], "{case}");
        }
    }

    #[test]
    fn json_schema_of_a_browser_tool_is_sent_as_it_is() {
        let schema = json!({"type": "object", "properties": {"ref": {"type": "number"}}});
        let tool = openai_tool(&json!({"name": "click_element", "parameters_json_schema": schema}));
        assert_eq!((&tool["parameters"], &tool["description"]), (&schema, &json!("")));
        let bare = openai_tool(&json!({"name": "new_page", "parameters_json_schema": {}}));
        assert_eq!(bare["parameters"], json!({"type": "object", "properties": {}}));
    }

    #[test]
    fn unchanged_is_only_said_when_it_is_true() {
        let frame = |seq, cells| Frame::fake(b"", seq, cells, (1280, 720));
        let label = |name: &str, result: Value, cells| label_unchanged(name, result, Some(&frame(1, 0)), &frame(2, cells));
        let ok = json!({"ok": true});
        assert_eq!(label("click", ok.clone(), 0), json!({"ok": true, "screen": "unchanged"}));
        assert_eq!(label("click", ok.clone(), 1), ok); // a ticked box is an effect
        assert_eq!(label("click", json!({"error": "blocked"}), 0), json!({"error": "blocked"}));
        for name in ["run_powershell", "look", "wait", "show_text", "annotate", "request_confirmation", "read_page"] {
            assert_eq!(label(name, ok.clone(), 0), ok, "{name}");
        }
        assert_eq!(label_unchanged("click", ok.clone(), None, &frame(2, 0)), ok);
        assert_eq!((patience_ms("click", &ok), patience_ms("click", &json!({"error": "x"})), patience_ms("wait", &ok)), (800, 0, 0));
    }
}
