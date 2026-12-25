//! Turns the arguments a model sent into a typed tool call, before anything is touched.

use serde_json::Value;

use super::ToolError;

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Tool {
    LaunchApp { name: String },
    ListWindows,
    FocusWindow { id: isize },
    CloseWindow { id: isize },
    Hover { at: (f64, f64) },
    Click { at: (f64, f64), button: String, double: bool },
    ClickAll { points: Vec<(f64, f64)> },
    ClickNamed { name: String, role: String, double: bool },
    Scroll { at: (f64, f64), notches: i32 },
    PressKeys { combo: String },
    TypeText { text: String, replace: bool },
    FindElement { name: String },
    ShowText { text: String, seconds: f64, at: Option<(f64, f64)>, position: Option<String>, color: Option<String> },
    Wait { seconds: Option<f64> },
    Look,
    PointAt { at: (f64, f64) },
    Annotate { shape: String, points: Vec<(f64, f64)>, label: Option<String>, color: Option<String>, seconds: f64 },
    RunPowershell { command: String },
    Raycast { query: String, run: bool },
    RequestConfirmation { action: String },
}

impl Tool {
    // Whether the tool acts on the desktop, rather than reading it, drawing over it or waiting for it.
    pub(super) fn is_action(&self) -> bool {
        !matches!(
            self,
            Self::Look | Self::FindElement { .. } | Self::ListWindows | Self::Wait { .. }
                | Self::ShowText { .. } | Self::PointAt { .. } | Self::Annotate { .. }
        )
    }
}

const TEXT_S: f64 = 4.0;
const MARK_S: f64 = 8.0;

type Parsed<T> = Result<T, ToolError>;

fn bad<T>(name: &str, expected: &str) -> Parsed<T> {
    Err(ToolError::BadArguments(format!("{name}: expected {expected}")))
}

// Models write numbers as integers, floats or, now and then, strings.
fn as_number(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    };
    number.filter(|n: &f64| n.is_finite())
}

struct Args<'a>(&'a Value);

impl Args<'_> {
    // An argument sent as null counts as left out.
    fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name).filter(|v| !v.is_null())
    }

    fn opt_number(&self, name: &str) -> Parsed<Option<f64>> {
        let Some(value) = self.get(name) else { return Ok(None) };
        as_number(value).map_or_else(|| bad(name, "a number"), |n| Ok(Some(n)))
    }

    fn number(&self, name: &str) -> Parsed<f64> {
        self.opt_number(name)?.map_or_else(|| bad(name, "a number"), Ok)
    }

    fn opt_text(&self, name: &str) -> Parsed<Option<String>> {
        match self.get(name) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => bad(name, "text"),
        }
    }

    fn text(&self, name: &str) -> Parsed<String> {
        self.opt_text(name)?.map_or_else(|| bad(name, "text"), Ok)
    }

    // Optional text that means nothing when it is blank.
    fn opt_word(&self, name: &str) -> Parsed<Option<String>> {
        Ok(self.opt_text(name)?.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()))
    }

    fn flag(&self, name: &str) -> Parsed<bool> {
        match self.get(name) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => bad(name, "true or false"),
        }
    }

    fn at(&self) -> Parsed<(f64, f64)> {
        Ok((self.number("x")?, self.number("y")?))
    }

    fn opt_point(&self, x: &str, y: &str) -> Parsed<Option<(f64, f64)>> {
        Ok(self.opt_number(x)?.zip(self.opt_number(y)?))
    }

    fn numbers(&self, name: &str, items: &[Value]) -> Parsed<Vec<f64>> {
        items.iter().map(as_number).collect::<Option<_>>().map_or_else(|| bad(name, "a list of numbers"), Ok)
    }

    // The points of click_all: a flat list, which has to come out even.
    fn pairs(&self, name: &str) -> Parsed<Vec<(f64, f64)>> {
        match self.get(name) {
            None => bad(name, "a list of numbers"),
            Some(Value::Array(items)) if !items.is_empty() && items.len() % 2 == 0 => {
                Ok(paired(&self.numbers(name, items)?))
            }
            Some(_) => Err(ToolError::PointsNotInPairs),
        }
    }

    // x, y, then the optional x2, y2 and list of further points.
    fn shape_points(&self) -> Parsed<Vec<(f64, f64)>> {
        let mut points = vec![self.at()?];
        points.extend(self.opt_point("x2", "y2")?);
        if let Some(Value::Array(items)) = self.get("points") {
            points.extend(paired(&self.numbers("points", items)?));
        }
        Ok(points)
    }
}

// An unpaired trailing number is dropped.
fn paired(flat: &[f64]) -> Vec<(f64, f64)> {
    flat.chunks_exact(2).map(|p| (p[0], p[1])).collect()
}

pub(super) fn parse(name: &str, args: &Value) -> Parsed<Tool> {
    let a = Args(args);
    Ok(match name {
        "launch_app" => Tool::LaunchApp { name: a.text("name")? },
        "list_windows" => Tool::ListWindows,
        "focus_window" => Tool::FocusWindow { id: a.number("id")? as isize },
        "close_window" => Tool::CloseWindow { id: a.number("id")? as isize },
        "hover" => Tool::Hover { at: a.at()? },
        "click" => Tool::Click {
            at: a.at()?,
            button: a.opt_text("button")?.unwrap_or_else(|| "left".into()),
            double: a.flag("double")?,
        },
        "click_all" => Tool::ClickAll { points: a.pairs("points")? },
        "click_named" => Tool::ClickNamed {
            name: a.text("name")?.trim().to_owned(),
            role: a.opt_word("role")?.unwrap_or_default(),
            double: a.flag("double")?,
        },
        "scroll" => Tool::Scroll { at: a.at()?, notches: a.number("notches")? as i32 },
        "press_keys" => Tool::PressKeys { combo: a.text("combo")? },
        "type_text" => Tool::TypeText { text: a.text("text")?, replace: a.flag("replace")? },
        "find_element" => Tool::FindElement { name: a.text("name")? },
        "show_text" => Tool::ShowText {
            text: a.text("text")?,
            seconds: a.opt_number("seconds")?.unwrap_or(TEXT_S),
            at: a.opt_point("x", "y")?,
            position: a.opt_word("position")?,
            color: a.opt_word("color")?,
        },
        "wait" => Tool::Wait { seconds: a.opt_number("seconds")? },
        "look" => Tool::Look,
        "point_at" => Tool::PointAt { at: a.at()? },
        "annotate" => Tool::Annotate {
            shape: a.text("shape")?.trim().to_lowercase(),
            points: a.shape_points()?,
            label: a.opt_word("label")?,
            color: a.opt_word("color")?,
            seconds: a.opt_number("seconds")?.unwrap_or(MARK_S),
        },
        "run_powershell" => Tool::RunPowershell { command: a.text("command")? },
        "raycast" => Tool::Raycast { query: a.text("query")?, run: a.flag("run")? },
        "request_confirmation" => Tool::RequestConfirmation { action: a.text("action")? },
        _ => return Err(ToolError::Unknown),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn detail(name: &str, args: Value) -> String {
        match parse(name, &args) {
            Err(ToolError::BadArguments(detail)) => detail,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_wrong_or_missing_argument_is_named() {
        assert_eq!(detail("click", json!({"x": "left", "y": 5})), "x: expected a number");
        assert_eq!(detail("click", json!({"x": 5})), "y: expected a number");
        assert_eq!(detail("click", json!({"x": 1, "y": 1, "double": "yes"})), "double: expected true or false");
        assert_eq!(detail("press_keys", json!({})), "combo: expected text");
        assert_eq!(detail("type_text", json!({"text": ["a"]})), "text: expected text");
        assert_eq!(detail("click_all", json!({"points": [1, "b"]})), "points: expected a list of numbers");
        assert_eq!(detail("click", json!({"x": "nan", "y": 1})), "x: expected a number");
    }

    #[test]
    fn numbers_may_be_integers_floats_or_text() {
        let click = |x: Value| parse("click", &json!({"x": x, "y": 5.0})).unwrap();
        assert_eq!(click(json!(12)), click(json!("12")));
        assert_eq!(click(json!(12)), click(json!(12.0)));
    }

    #[test]
    fn a_null_argument_counts_as_left_out() {
        assert_eq!(parse("wait", &json!({"seconds": null})).unwrap(), Tool::Wait { seconds: None });
        assert_eq!(parse("click_named", &json!({"name": " OK ", "role": null})).unwrap(),
            Tool::ClickNamed { name: "OK".into(), role: String::new(), double: false });
    }
}
