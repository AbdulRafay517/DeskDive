//! The browser tools: an MCP server run by a bridge in the user's own browser.

use std::fmt::Debug;
use std::time::Duration;

use rmcp::model::{CallToolRequestParams, CallToolResult, Tool};
use rmcp::service::{RoleClient, RunningService, ServiceExt};
use rmcp::transport::StreamableHttpClientTransport;
use serde_json::{json, Map, Value};
use tokio::time::timeout;

use crate::support::{log, LocalFuture};

const LOG: &str = "desksurf.browser";
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(300); // a bridge that accepts and then never answers

/// The tools of the browser bridge.
pub trait Browser {
    fn declarations(&self) -> &[Value];
    fn call(&self, name: String, args: Value) -> LocalFuture<'_, Result<Value, BrowserError>>;
}

/// The bridge did not carry out a call. Holds the kind of error only: its text can hold the bridge's URL, a secret.
#[derive(Debug)]
pub struct BrowserError(pub String);

pub struct Bridge {
    client: RunningService<RoleClient, ()>,
    declarations: Vec<Value>,
}

// The kind of an error, without its text: that can hold the bridge's URL, which carries a secret.
fn kind(error: &impl Debug) -> String {
    format!("{error:?}").chars().take_while(|c| c.is_alphanumeric()).collect()
}

fn to_declarations(tools: &[Tool]) -> Vec<Value> {
    let declaration = |tool: &Tool| {
        // Gemini takes plain JSON Schema here; the "$schema" marker is not part of it.
        let schema: Map<String, Value> =
            tool.input_schema.iter().filter(|(name, _)| *name != "$schema").map(|(k, v)| (k.clone(), v.clone())).collect();
        json!({
            "name": tool.name, "description": tool.description.as_deref().unwrap_or_default(),
            "parameters_json_schema": schema,
        })
    };
    tools.iter().map(declaration).collect()
}

fn to_result(result: &CallToolResult) -> Value {
    let texts: Vec<&str> = result.content.iter().filter_map(|block| block.as_text()).map(|text| text.text.as_str()).collect();
    let text = texts.join("\n");
    if result.is_error == Some(true) { json!({"error": "failed", "detail": text}) } else { json!({"ok": true, "result": text}) }
}

async fn open(url: &str) -> Result<Bridge, String> {
    let client = ().serve(StreamableHttpClientTransport::from_uri(url)).await.map_err(|error| kind(&error))?;
    let tools = client.list_tools(None).await.map_err(|error| kind(&error))?.tools;
    Ok(Bridge { client, declarations: to_declarations(&tools) })
}

/// Connects to the bridge. It is optional: any failure turns browser tools off rather than ending the session.
pub async fn connect(url: Option<&str>) -> Option<Bridge> {
    let Some(url) = url.filter(|url| !url.is_empty()) else {
        log::info(LOG, "browser tools off: DESKSURF_BROWSER_MCP_URL is not set", json!({}));
        return None;
    };
    match timeout(CONNECT_TIMEOUT, open(url)).await.unwrap_or_else(|_| Err("TimeoutError".into())) {
        Ok(bridge) => {
            let names: Vec<&Value> = bridge.declarations.iter().map(|tool| &tool["name"]).collect();
            log::info(LOG, "browser tools on", json!({"tools": names}));
            Some(bridge)
        }
        Err(error_type) => {
            log::warning(LOG, "browser tools off: cannot reach the Brave MCP bridge", json!({"error_type": error_type}));
            None
        }
    }
}

impl Browser for Bridge {
    fn declarations(&self) -> &[Value] {
        &self.declarations
    }

    fn call(&self, name: String, args: Value) -> LocalFuture<'_, Result<Value, BrowserError>> {
        Box::pin(async move {
            let mut request = CallToolRequestParams::new(name);
            if let Value::Object(args) = args {
                request = request.with_arguments(args);
            }
            match timeout(CALL_TIMEOUT, self.client.call_tool(request)).await {
                Err(_) => Err(BrowserError("TimeoutError".into())),
                Ok(Err(error)) => Err(BrowserError(kind(&error))),
                Ok(Ok(result)) => Ok(to_result(&result)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_drop_the_schema_marker() {
        let tools: Vec<Tool> = serde_json::from_value(json!([
            {"name": "open", "description": "Open a tab", "inputSchema": {"$schema": "x", "type": "object"}},
            {"name": "bare", "inputSchema": {}},
        ])).unwrap();
        assert_eq!(to_declarations(&tools), [
            json!({"name": "open", "description": "Open a tab", "parameters_json_schema": {"type": "object"}}),
            json!({"name": "bare", "description": "", "parameters_json_schema": {}}),
        ]);
    }

    #[test]
    fn a_result_is_its_text_and_a_tool_error_is_reported_as_failed() {
        let result = |is_error: bool| -> CallToolResult {
            serde_json::from_value(json!({"isError": is_error, "content": [
                {"type": "text", "text": "no tab"}, {"type": "image", "data": "AA==", "mimeType": "image/png"},
                {"type": "text", "text": "open"},
            ]})).unwrap()
        };
        assert_eq!(to_result(&result(true)), json!({"error": "failed", "detail": "no tab\nopen"}));
        assert_eq!(to_result(&result(false)), json!({"ok": true, "result": "no tab\nopen"}));
    }

    #[tokio::test]
    async fn without_a_bridge_browser_tools_are_off() {
        assert!(connect(None).await.is_none());
        assert!(connect(Some("http://127.0.0.1:9/sensitive-sentinel")).await.is_none());
        let logged = log::recorded::take();
        assert_eq!(logged[0].0, "browser tools off: DESKSURF_BROWSER_MCP_URL is not set");
        assert_eq!(logged[1].0, "browser tools off: cannot reach the Brave MCP bridge");
        assert!(!logged[1].1.to_string().contains("sentinel") && logged[1].1["error_type"] != "");
    }
}
