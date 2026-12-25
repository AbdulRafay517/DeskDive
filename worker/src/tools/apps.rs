//! The apps in the Start menu, and the optional helpers found on this machine.

use std::collections::HashMap;
use std::env;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::Value;

use super::shell::CREATE_NO_WINDOW;

const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
const LOAD_COMMAND: &str =
    "[Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-StartApps | ConvertTo-Json -Compress";
const MAX_CANDIDATES: usize = 5;
const CLOSE_ENOUGH: f64 = 0.6;

#[derive(Debug, Clone, PartialEq)]
pub struct StartApp {
    pub name: String,
    pub app_id: String,
}

/// What this machine has beyond Windows itself.
#[derive(Debug, Clone, PartialEq)]
pub struct Helpers {
    pub raycast: bool,
    pub everything_cli: Option<PathBuf>, // es.exe
    pub everything_app: bool,
}

#[derive(Debug, PartialEq)]
pub(super) enum AppMatch<'a> {
    One(&'a StartApp),
    Candidates(Vec<&'a str>),
}

fn parse_start_apps(json: &str) -> Result<Vec<StartApp>, String> {
    if json.trim().is_empty() {
        return Ok(Vec::new());
    }
    let data: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let items = match data {
        Value::Array(items) => items,
        single => vec![single],
    };
    let field = |item: &Value, name: &str| {
        item[name].as_str().map(str::to_owned).ok_or_else(|| format!("a Start menu entry has no {name}"))
    };
    items.iter().map(|item| Ok(StartApp { name: field(item, "Name")?, app_id: field(item, "AppID")? })).collect()
}

/// Asks Windows for the apps in the Start menu.
pub(super) fn load() -> Result<Vec<StartApp>, String> {
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-Command", LOAD_COMMAND])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().ok_or("the PowerShell pipe is missing")?;
    let (sender, output) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = sender.send(stdout.read_to_end(&mut bytes).map(|_| bytes));
    });
    let bytes = output.recv_timeout(LOAD_TIMEOUT);
    let _ = child.kill(); // only does something when the time ran out
    let status = child.wait().map_err(|e| e.to_string())?;
    let bytes = bytes.map_err(|_| "Get-StartApps took too long")?.map_err(|e| e.to_string())?;
    let apps = parse_start_apps(&String::from_utf8_lossy(&bytes))?;
    if apps.is_empty() && !status.success() { Err(format!("Get-StartApps failed: {status}")) } else { Ok(apps) }
}

pub(super) fn match_app<'a>(query: &str, apps: &'a [StartApp]) -> AppMatch<'a> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return AppMatch::Candidates(Vec::new());
    }
    if let Some(exact) = apps.iter().find(|a| a.name.to_lowercase() == query) {
        return AppMatch::One(exact);
    }
    let hits: Vec<&StartApp> = apps.iter().filter(|a| a.name.to_lowercase().contains(&query)).collect();
    match hits[..] {
        [one] => AppMatch::One(one),
        [] => AppMatch::Candidates(close_names(&query, apps)),
        _ => AppMatch::Candidates(hits.iter().take(MAX_CANDIDATES).map(|a| a.name.as_str()).collect()),
    }
}

// The names most like the query, best first.
fn close_names<'a>(query: &str, apps: &'a [StartApp]) -> Vec<&'a str> {
    let by_name: HashMap<String, &str> = apps.iter().map(|a| (a.name.to_lowercase(), a.name.as_str())).collect();
    let mut scored: Vec<(f64, &String, &str)> = by_name.iter()
        .map(|(lower, name)| (ratio(lower, query), lower, *name))
        .filter(|(score, ..)| *score >= CLOSE_ENOUGH)
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(a.1)));
    scored.into_iter().take(MAX_CANDIDATES).map(|(.., name)| name).collect()
}

// How alike two texts are, from 0 to 1, by the Ratcliff/Obershelp measure Python's difflib uses.
fn ratio(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    2.0 * matching(&a, &b) as f64 / (a.len() + b.len()) as f64
}

// The longest common run, plus what matches on either side of it.
fn matching(a: &[char], b: &[char]) -> usize {
    let (mut start_a, mut start_b, mut size) = (0, 0, 0);
    let mut runs = vec![0; b.len() + 1]; // runs[j + 1]: length of the common run ending at a[i], b[j]
    for (i, letter) in a.iter().enumerate() {
        for j in (0..b.len()).rev() {
            runs[j + 1] = if *letter == b[j] { runs[j] + 1 } else { 0 };
        }
        for (j, &run) in runs[1..].iter().enumerate() {
            if run > size {
                (start_a, start_b, size) = (i + 1 - run, j + 1 - run, run);
            }
        }
    }
    if size == 0 {
        return 0;
    }
    size + matching(&a[..start_a], &b[..start_b]) + matching(&a[start_a + size..], &b[start_b + size..])
}

/// Finds a program on PATH, as the command line would.
pub fn which(name: &str) -> Option<PathBuf> {
    let extensions = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    env::split_paths(&env::var_os("PATH")?)
        .flat_map(|dir| extensions.split(';').map(move |ext| dir.join(format!("{name}{ext}"))).collect::<Vec<_>>())
        .find(|path| path.is_file())
}

fn folder(variable: &str, default: &str) -> PathBuf {
    env::var_os(variable).map_or_else(|| default.into(), PathBuf::from)
}

fn find_everything_cli() -> Option<PathBuf> {
    let program_files = folder("ProgramFiles", r"C:\Program Files");
    which("es").or_else(|| {
        [
            program_files.join(r"Everything\es.exe"),
            program_files.join(r"Everything 1.5a\es.exe"),
            folder("ProgramFiles(x86)", r"C:\Program Files (x86)").join(r"Everything\es.exe"),
            folder("LOCALAPPDATA", "").join(r"Microsoft\WinGet\Links\es.exe"),
            folder("USERPROFILE", "").join(r"scoop\shims\es.exe"),
            Path::new(r"C:\ProgramData\chocolatey\bin\es.exe").to_owned(),
        ]
        .into_iter()
        .find(|path| path.is_file())
    })
}

fn has_raycast(apps: &[StartApp]) -> bool {
    apps.iter().any(|a| a.name.to_lowercase() == "raycast")
}

fn has_everything_app(apps: &[StartApp]) -> bool {
    let program_files = folder("ProgramFiles", r"C:\Program Files");
    apps.iter().any(|a| a.name.to_lowercase().starts_with("everything"))
        || program_files.join(r"Everything\Everything.exe").is_file()
        || program_files.join(r"Everything 1.5a\Everything64.exe").is_file()
}

pub(super) fn helpers(apps: &[StartApp]) -> Helpers {
    Helpers {
        raycast: has_raycast(apps),
        everything_cli: find_everything_cli(),
        everything_app: has_everything_app(apps),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, app_id: &str) -> StartApp {
        StartApp { name: name.into(), app_id: app_id.into() }
    }

    fn apps() -> Vec<StartApp> {
        vec![app("Visual Studio Code", "vsc"), app("Code Writer", "cw"), app("Notepad", "np")]
    }

    #[test]
    fn one_app_is_not_a_list() {
        assert_eq!(parse_start_apps(r#"{"Name":"Notepad","AppID":"np"}"#).unwrap(), [app("Notepad", "np")]);
        assert_eq!(parse_start_apps(" ").unwrap(), []);
        assert!(parse_start_apps(r#"[{"Name":"Notepad"}]"#).is_err());
    }

    #[test]
    fn matching_order_is_exact_then_contains_then_close() {
        let list = [app("Notepad++", "npp"), app("Notepad", "np"), app("Paint", "p")];
        assert_eq!(match_app("notepad", &list), AppMatch::One(&list[1]));
        assert_eq!(match_app("pai", &list), AppMatch::One(&list[2]));
        let list = apps();
        assert_eq!(match_app("code", &list), AppMatch::Candidates(vec!["Visual Studio Code", "Code Writer"]));
        assert_eq!(match_app("notpad", &list), AppMatch::Candidates(vec!["Notepad"]));
        assert_eq!(match_app("zzzz-nope", &list), AppMatch::Candidates(vec![]));
        assert_eq!(match_app("   ", &list), AppMatch::Candidates(vec![]));
        let many: Vec<StartApp> = (0..9).map(|i| app(&format!("Tool {i}"), "t")).collect();
        assert_eq!(match_app("tool", &many), AppMatch::Candidates(vec!["Tool 0", "Tool 1", "Tool 2", "Tool 3", "Tool 4"]));
        // As alike as each other: difflib puts the later name first.
        assert_eq!(match_app("toolx", &many), AppMatch::Candidates(vec!["Tool 8", "Tool 7", "Tool 6", "Tool 5", "Tool 4"]));
    }

    #[test]
    fn ratio_matches_difflib() {
        for (a, b, expected) in [
            ("notepad", "notepad++", 0.875),
            ("chrome", "google chrome", 0.631_578_947_368_421),
            ("", "", 1.0),
            ("visual studio", "studio visual", 0.461_538_461_538_461),
        ] {
            assert!((ratio(a, b) - expected).abs() < 1e-9, "{a} {b} {}", ratio(a, b));
        }
    }

    #[test]
    fn raycast_is_found_by_its_exact_name() {
        assert!(has_raycast(&[app("Notepad", "np"), app("Raycast", "Raycast.Raycast_x!Raycast")]));
        assert!(!has_raycast(&[app("Raycast Beta", "x")]));
    }

    #[test]
    fn which_finds_programs_by_their_bare_name() {
        assert!(which("powershell").is_some_and(|path| path.is_file()));
        assert_eq!(which("no-such-program-here"), None);
    }
}
