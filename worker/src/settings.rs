//! What the user has set, from the Windows app or the environment.

use std::collections::HashMap;
use std::fmt;

pub const DEFAULT_STANDARD_MODEL: &str = "gemini-4-hydrogen";
const DEFAULT_OPENAI_MODEL: &str = "gpt-6.1-terra";
const DEFAULT_TRANSCRIBE_MODEL: &str = "gpt-live-transcribe";
const DEFAULT_REASONING: &str = "none";
const DEFAULT_RAYCAST_HOTKEY: &str = "win+alt+space";
const REASONING_LEVELS: [&str; 7] = ["high", "low", "max", "medium", "minimal", "none", "xhigh"]; // sorted, as the message lists them

#[derive(Debug, Clone, PartialEq)]
pub struct SettingsError {
    pub field: String,
    pub message: String,
}

fn invalid<T>(field: &str, message: impl Into<String>) -> Result<T, SettingsError> {
    Err(SettingsError { field: field.into(), message: message.into() })
}

#[derive(Clone, PartialEq)]
pub struct Settings {
    pub api_key: String, // key for the model's own provider
    pub model: String,
    pub browser_mcp_url: Option<String>,
    pub raycast_hotkey: String,
    pub backend: String,
    pub openai_api_key: Option<String>, // enables live transcription
    pub transcribe_model: String,
    pub reasoning: String,
    pub fast: bool, // OpenAI Fast mode: quicker replies at a higher price per token
}

// The keys and the browser URL, which carries a secret, stay out of logs and panics.
impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("model", &self.model)
            .field("backend", &self.backend)
            .field("raycast_hotkey", &self.raycast_hotkey)
            .field("transcribe_model", &self.transcribe_model)
            .field("reasoning", &self.reasoning)
            .field("fast", &self.fast)
            .finish_non_exhaustive()
    }
}

fn is_openai_model(model: &str) -> bool {
    model.starts_with("gpt-")
}

/// Whether this is a GPT-Live model, which talks with the user and leaves the work to the agent's own model.
/// "gpt-live-transcribe" is not one.
pub fn is_gpt_live(model: &str) -> bool {
    model.strip_prefix("gpt-live-").is_some_and(|version| version.starts_with(|first: char| first.is_ascii_digit()))
}

/// Whether this is the Gemini model of the standard backend, with or without its "models/" prefix.
pub fn is_hydrogen(model: &str) -> bool {
    model.strip_prefix("models/").unwrap_or(model) == DEFAULT_STANDARD_MODEL
}

impl Settings {
    pub fn provider(&self) -> &'static str {
        if is_openai_model(&self.model) { "openai" } else { "gemini" }
    }

    /// The settings of the model that does the work: GPT-Live itself only listens and talks.
    pub fn for_agent(&self) -> Self {
        let model = if is_gpt_live(&self.model) { DEFAULT_OPENAI_MODEL } else { &self.model };
        Self { model: model.into(), ..self.clone() }
    }

    /// Reads the settings from values, and from the environment those that values does not mention.
    pub fn from_values(
        values: &HashMap<String, Option<String>>,
        env: &dyn Fn(&str) -> Option<String>,
        require_credentials: bool,
    ) -> Result<Self, SettingsError> {
        let read = |name: &str| {
            let value = values.get(name).cloned().unwrap_or_else(|| env(name));
            value.unwrap_or_default().trim().to_owned()
        };
        let optional = |name: &str| Some(read(name)).filter(|value| !value.is_empty());
        let or_default = |name: &str, default: &str| optional(name).unwrap_or_else(|| default.into());

        let openai_api_key = optional("OPENAI_API_KEY");
        let model = or_default("DESKSURF_MODEL", DEFAULT_OPENAI_MODEL);
        let openai = is_openai_model(&model);
        let standard_only = openai || is_hydrogen(&model);
        let backend = or_default("DESKSURF_BACKEND", if standard_only { "standard" } else { "live" }).to_lowercase();
        if !["live", "standard"].contains(&backend.as_str()) {
            return invalid("DESKSURF_BACKEND", "DESKSURF_BACKEND must be live or standard.");
        }
        if standard_only && backend == "live" {
            return invalid("DESKSURF_BACKEND", "The selected model requires DESKSURF_BACKEND=standard.");
        }
        let (key_name, provider, api_key) = if openai {
            ("OPENAI_API_KEY", "OpenAI", openai_api_key.clone())
        } else {
            ("GEMINI_API_KEY", "Gemini", optional("GEMINI_API_KEY"))
        };
        if require_credentials && api_key.is_none() {
            return invalid(key_name, format!("{key_name} is not set. Set it to your {provider} API key and run again."));
        }
        let reasoning = or_default("DESKSURF_REASONING", DEFAULT_REASONING).to_lowercase();
        if !REASONING_LEVELS.contains(&reasoning.as_str()) {
            let message = format!("DESKSURF_REASONING must be one of {}.", REASONING_LEVELS.join(", "));
            return invalid("DESKSURF_REASONING", message);
        }
        let speed = or_default("DESKSURF_SPEED", "standard").to_lowercase();
        if !["standard", "fast"].contains(&speed.as_str()) {
            return invalid("DESKSURF_SPEED", "DESKSURF_SPEED must be standard or fast.");
        }
        Ok(Self {
            api_key: api_key.unwrap_or_default(),
            model,
            browser_mcp_url: optional("DESKSURF_BROWSER_MCP_URL"),
            raycast_hotkey: or_default("DESKSURF_RAYCAST_HOTKEY", DEFAULT_RAYCAST_HOTKEY),
            backend,
            openai_api_key,
            transcribe_model: or_default("DESKSURF_TRANSCRIBE_MODEL", DEFAULT_TRANSCRIBE_MODEL),
            reasoning,
            fast: speed == "fast",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::testing::golden_json;
    use serde_json::{json, Value};

    fn read(values: Value, env: Value, require: bool) -> Result<Settings, SettingsError> {
        let values = values.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().map(Into::into))).collect();
        Settings::from_values(&values, &|name| env[name].as_str().map(Into::into), require)
    }

    #[test]
    fn a_gpt_live_model_leaves_the_work_to_the_default_model() {
        let settings = |model: &str| read(json!({"DESKSURF_MODEL": model, "OPENAI_API_KEY": "k"}), json!({}), true).unwrap();
        let live = settings("gpt-live-1.2");
        assert_eq!((live.backend.as_str(), live.model.as_str()), ("standard", "gpt-live-1.2"));
        assert_eq!(live.for_agent().model, DEFAULT_OPENAI_MODEL);
        assert_eq!(settings("gpt-6-luna").for_agent().model, "gpt-6-luna");
        assert!(is_gpt_live("gpt-live-1") && !is_gpt_live("gpt-live-transcribe"));
    }

    #[test]
    fn settings_match_the_python_worker() {
        for case in golden_json("settings.json").as_array().unwrap() {
            let [values, env, require, expected] = case.as_array().unwrap().as_slice() else { panic!("{case}") };
            let outcome = match read(values.clone(), env.clone(), require.as_bool().unwrap()) {
                Err(e) => json!({"field": e.field, "message": e.message}),
                Ok(s) => json!({
                    "api_key": s.api_key, "model": s.model, "browser_mcp_url": s.browser_mcp_url,
                    "raycast_hotkey": s.raycast_hotkey, "backend": s.backend, "openai_api_key": s.openai_api_key,
                    "transcribe_model": s.transcribe_model, "reasoning": s.reasoning, "fast": s.fast,
                    "provider": s.provider(),
                }),
            };
            assert_eq!(outcome, *expected, "{case}");
        }
    }

    #[test]
    fn desktop_settings_override_the_environment_and_stay_out_of_debug_output() {
        let settings = read(
            json!({"GEMINI_API_KEY": "saved", "DESKSURF_MODEL": "models/gemini-4-hydrogen", "DESKSURF_BROWSER_MCP_URL": null}),
            json!({
                "GEMINI_API_KEY": "inherited", "DESKSURF_MODEL": "gemini-4-live",
                "DESKSURF_BROWSER_MCP_URL": "https://host/secret", "DESKSURF_RAYCAST_HOTKEY": "win+space",
            }),
            true,
        ).unwrap();
        assert_eq!((settings.api_key.as_str(), settings.model.as_str()), ("saved", "models/gemini-4-hydrogen"));
        assert_eq!((settings.backend.as_str(), settings.raycast_hotkey.as_str()), ("standard", "win+space"));
        assert_eq!(settings.browser_mcp_url, None);
        assert!(!format!("{settings:?}").contains("saved"));
        let with_url = read(json!({"DESKSURF_BROWSER_MCP_URL": "https://host/secret"}), json!({}), false).unwrap();
        assert!(!format!("{with_url:?}").contains("secret"));
    }

    #[test]
    fn a_cleared_key_is_not_recovered_from_the_environment() {
        let values = json!({"GEMINI_API_KEY": null, "DESKSURF_MODEL": "gemini-4-live"});
        let error = read(values, json!({"GEMINI_API_KEY": "inherited"}), true).unwrap_err();
        assert_eq!(error.field, "GEMINI_API_KEY");
        assert!(!error.message.contains("inherited"));
    }

    #[test]
    fn an_invalid_entry_is_named_but_not_repeated() {
        for (field, extra) in [
            ("DESKSURF_REASONING", json!({})), ("DESKSURF_SPEED", json!({})), ("DESKSURF_BACKEND", json!({})),
        ] {
            let mut values = extra;
            values[field] = "sensitive-sentinel".into();
            let error = read(values, json!({}), false).unwrap_err();
            assert_eq!(error.field, field);
            assert!(!error.message.contains("sentinel"));
        }
    }
}
