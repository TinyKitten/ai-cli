use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{self, Value, json};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Deserialize)]
pub struct McpConfig {
    #[serde(rename = "mcpServers")]
    pub mcp_servers: HashMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

pub enum McpNotice {
    MissingConfig(PathBuf),
    ParseError(PathBuf, String),
    IoError(PathBuf, String),
}

pub struct McpManager {
    servers: HashMap<String, McpServerConfig>,
    running: HashMap<String, McpProcess>,
}

struct McpProcess {
    child: Child,
    client: Arc<McpClient>,
    reader_handle: Option<JoinHandle<()>>,
    stderr_handle: Option<JoinHandle<()>>,
    session: McpSessionState,
}

#[derive(Clone)]
pub struct McpSessionSnapshot {
    pub protocol_version: String,
    pub server_info: Option<ServerInfo>,
    pub instructions: Option<String>,
}

#[derive(Clone)]
struct McpSessionState {
    protocol_version: String,
    server_info: Option<ServerInfo>,
    instructions: Option<String>,
}

impl McpSessionState {
    fn snapshot(&self) -> McpSessionSnapshot {
        McpSessionSnapshot {
            protocol_version: self.protocol_version.clone(),
            server_info: self.server_info.clone(),
            instructions: self.instructions.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
}

impl McpManager {
    pub fn load_default() -> (Self, Option<McpNotice>) {
        let path = default_config_path();
        match fs::read_to_string(&path) {
            Ok(contents) => match serde_json::from_str::<McpConfig>(&contents) {
                Ok(config) => (Self::from_config(Some(config)), None),
                Err(err) => (
                    Self::from_config(None),
                    Some(McpNotice::ParseError(path, err.to_string())),
                ),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (
                Self::from_config(None),
                Some(McpNotice::MissingConfig(path)),
            ),
            Err(err) => (
                Self::from_config(None),
                Some(McpNotice::IoError(path, err.to_string())),
            ),
        }
    }

    fn from_config(config: Option<McpConfig>) -> Self {
        let servers = config
            .map(|cfg| cfg.mcp_servers)
            .unwrap_or_else(HashMap::new);
        Self {
            servers,
            running: HashMap::new(),
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.servers.is_empty()
    }

    pub fn server_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.servers.keys().cloned().collect();
        names.sort();
        names
    }

    pub fn list_status(&self) -> Vec<McpStatus<'_>> {
        let mut names: Vec<_> = self.servers.keys().collect();
        names.sort();

        names
            .into_iter()
            .map(|name| McpStatus {
                name,
                running: self.running.contains_key(name.as_str()),
            })
            .collect()
    }

    pub fn connect(&mut self, name: &str) -> Result<McpSessionSnapshot> {
        if self.running.contains_key(name) {
            return Err(anyhow!("MCP server '{name}' is already connected"));
        }
        let config = self
            .servers
            .get(name)
            .ok_or_else(|| anyhow!("MCP server '{name}' not found in configuration"))?;

        let mut command = Command::new(&config.command);
        if !config.args.is_empty() {
            command.args(&config.args);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command
            .spawn()
            .with_context(|| format!("failed to start MCP server '{name}'"))?;

        let (client, reader_handle, stderr_handle) =
            McpClient::attach(name.to_string(), &mut child)?;

        let init = client.initialize()?;
        client.send_initialized_notification()?;

        let session_state = McpSessionState {
            protocol_version: init.protocol_version.clone(),
            server_info: init.server_info.clone(),
            instructions: init.instructions.clone(),
        };

        self.running.insert(
            name.to_string(),
            McpProcess {
                child,
                client,
                reader_handle,
                stderr_handle,
                session: session_state.clone(),
            },
        );

        Ok(session_state.snapshot())
    }

    pub fn disconnect(&mut self, name: &str) -> Result<()> {
        let mut process = self
            .running
            .remove(name)
            .ok_or_else(|| anyhow!("MCP server '{name}' is not connected"))?;

        let kill_result = match process.child.kill() {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
            Err(err) => Err(err).context("failed to terminate MCP server"),
        };
        let _ = process.child.wait();
        if let Some(handle) = process.reader_handle.take() {
            let _ = handle.join();
        }
        if let Some(handle) = process.stderr_handle.take() {
            let _ = handle.join();
        }
        kill_result
    }

    pub fn session_snapshot(&self, name: &str) -> Option<McpSessionSnapshot> {
        self.running
            .get(name)
            .map(|process| process.session.snapshot())
    }

    pub fn list_tools(&self, name: &str, cursor: Option<&str>) -> Result<ListToolsResult> {
        let process = self
            .running
            .get(name)
            .ok_or_else(|| anyhow!("MCP server '{name}' is not connected"))?;
        process.client.list_tools(cursor)
    }

    pub fn call_tool(
        &self,
        name: &str,
        tool_name: &str,
        arguments: Value,
    ) -> Result<ToolCallResult> {
        let process = self
            .running
            .get(name)
            .ok_or_else(|| anyhow!("MCP server '{name}' is not connected"))?;
        process.client.call_tool(tool_name, arguments)
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        for (name, mut process) in self.running.drain() {
            if let Err(err) = process.child.kill() {
                eprintln!("Failed to terminate MCP server '{name}': {err}");
            }
            let _ = process.child.wait();
            if let Some(handle) = process.reader_handle.take() {
                let _ = handle.join();
            }
            if let Some(handle) = process.stderr_handle.take() {
                let _ = handle.join();
            }
        }
    }
}

pub struct McpStatus<'a> {
    pub name: &'a str,
    pub running: bool,
}

struct McpClient {
    name: String,
    writer: Arc<Mutex<BufWriter<ChildStdin>>>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
    next_id: AtomicU64,
}

impl McpClient {
    fn attach(
        name: String,
        child: &mut Child,
    ) -> Result<(Arc<Self>, Option<JoinHandle<()>>, Option<JoinHandle<()>>)> {
        let stdin = child
            .stdin
            .take()
            .context("MCP server did not expose stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("MCP server did not expose stdout")?;
        let stderr = child.stderr.take();

        let writer = Arc::new(Mutex::new(BufWriter::new(stdin)));
        let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let reader_pending = Arc::clone(&pending);
        let reader_name = name.clone();
        let reader_handle = Some(spawn_stdout_reader(reader_pending, reader_name, stdout));

        let stderr_handle = stderr.map(|stderr| spawn_stderr_forwarder(name.clone(), stderr));

        let client = Arc::new(Self {
            name,
            writer,
            pending,
            next_id: AtomicU64::new(1),
        });

        Ok((client, reader_handle, stderr_handle))
    }

    fn initialize(&self) -> Result<InitializeResult> {
        let params = InitializeParams {
            protocol_version: DEFAULT_PROTOCOL_VERSION.to_string(),
            capabilities: InitializeCapabilities {
                tools: Some(ToolsCapability {
                    list_changed: Some(true),
                }),
            },
            client_info: ClientInfo {
                name: "tkai-cli".to_string(),
                title: Some("TkAI CLI".to_string()),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
        };

        let response: InitializeResult =
            self.request("initialize", Some(serde_json::to_value(params)?))?;

        Ok(response)
    }

    fn send_initialized_notification(&self) -> Result<()> {
        self.send_notification("notifications/initialized", None)
    }

    fn list_tools(&self, cursor: Option<&str>) -> Result<ListToolsResult> {
        let params = cursor.map(|cursor| json!({ "cursor": cursor }));
        self.request("tools/list", params)
    }

    fn call_tool(&self, name: &str, arguments: Value) -> Result<ToolCallResult> {
        self.request(
            "tools/call",
            Some(json!({
                "name": name,
                "arguments": arguments
            })),
        )
    }

    fn request<T>(&self, method: &str, params: Option<Value>) -> Result<T>
    where
        T: DeserializeOwned,
    {
        let value = self.request_value(method, params)?;
        serde_json::from_value(value).context("failed to decode MCP response")
    }

    fn request_value(&self, method: &str, params: Option<Value>) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();

        {
            let mut pending = self.pending.lock().expect("pending poisoned");
            pending.insert(id, tx);
        }

        let request = match params {
            Some(params) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }),
            None => json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
            }),
        };

        self.write_message(&request)?;

        match rx.recv_timeout(REQUEST_TIMEOUT) {
            Ok(message) => match extract_result(message) {
                Ok(result) => Ok(result),
                Err(err) => Err(err),
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().expect("pending poisoned").remove(&id);
                Err(anyhow!("MCP request '{method}' timed out"))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(anyhow!("MCP server '{}' closed the connection", self.name))
            }
        }
    }

    fn send_notification(&self, method: &str, params: Option<Value>) -> Result<()> {
        let payload = match params {
            Some(params) => json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
            }),
            None => json!({
                "jsonrpc": "2.0",
                "method": method,
            }),
        };
        self.write_message(&payload)
    }

    fn write_message(&self, payload: &Value) -> Result<()> {
        let mut writer = self.writer.lock().expect("writer poisoned");
        let data = serde_json::to_vec(payload)?;
        writer.write_all(&data)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        Ok(())
    }
}

fn spawn_stdout_reader(
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
    name: String,
    stdout: ChildStdout,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buffer = String::new();

        while let Ok(bytes) = reader.read_line(&mut buffer) {
            if bytes == 0 {
                break;
            }
            let line = buffer.trim();
            if line.is_empty() {
                buffer.clear();
                continue;
            }

            match serde_json::from_str::<Value>(line) {
                Ok(value) => {
                    if let Some(id) = extract_id(&value) {
                        if let Some(sender) = pending.lock().expect("pending poisoned").remove(&id)
                        {
                            let _ = sender.send(value);
                        }
                    }
                    // Notifications with no id are ignored for now.
                }
                Err(err) => {
                    eprintln!("[MCP:{name}] Failed to parse JSON message '{line}': {err}");
                }
            }

            buffer.clear();
        }
    })
}

fn spawn_stderr_forwarder(name: String, stderr: ChildStderr) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut buffer = String::new();
        while let Ok(bytes) = reader.read_line(&mut buffer) {
            if bytes == 0 {
                break;
            }
            let line = buffer.trim();
            if !line.is_empty() && should_forward_stderr(line) {
                eprintln!("[MCP:{name}:err] {line}");
            }
            buffer.clear();
        }
    })
}

fn should_forward_stderr(line: &str) -> bool {
    let lowered = line.to_ascii_lowercase();
    const KEYWORDS: [&str; 5] = ["error", "fail", "failed", "warn", "exception"];
    KEYWORDS.iter().any(|kw| lowered.contains(kw))
}

fn extract_id(value: &Value) -> Option<u64> {
    match value.get("id") {
        Some(Value::Number(num)) => num.as_u64(),
        Some(Value::String(s)) => s.parse::<u64>().ok(),
        _ => None,
    }
}

fn extract_result(value: Value) -> Result<Value> {
    if let Some(result) = value.get("result") {
        return Ok(result.clone());
    }
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unknown MCP error");
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let data = error.get("data");
        if let Some(data) = data {
            return Err(anyhow!("MCP error {code}: {message} ({data})"));
        }
        return Err(anyhow!("MCP error {code}: {message}"));
    }
    Err(anyhow!("Malformed MCP response: missing result and error"))
}

fn default_json_value() -> Value {
    Value::Null
}

#[derive(Debug, Deserialize, Clone)]
struct InitializeResult {
    #[serde(rename = "protocolVersion")]
    protocol_version: String,
    #[serde(rename = "serverInfo")]
    #[serde(default)]
    server_info: Option<ServerInfo>,
    #[serde(default)]
    instructions: Option<String>,
}

#[derive(Serialize)]
struct InitializeParams {
    #[serde(rename = "protocolVersion")]
    protocol_version: String,
    capabilities: InitializeCapabilities,
    #[serde(rename = "clientInfo")]
    client_info: ClientInfo,
}

#[derive(Serialize)]
struct InitializeCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<ToolsCapability>,
}

#[derive(Serialize)]
struct ToolsCapability {
    #[serde(rename = "listChanged")]
    #[serde(skip_serializing_if = "Option::is_none")]
    list_changed: Option<bool>,
}

#[derive(Serialize)]
struct ClientInfo {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    version: String,
}

#[derive(Debug, Deserialize)]
pub struct ListToolsResult {
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    #[serde(rename = "nextCursor")]
    #[serde(default)]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(rename = "inputSchema")]
    #[serde(default = "default_json_value")]
    pub input_schema: Value,
    #[serde(rename = "outputSchema")]
    #[serde(default = "default_json_value")]
    pub output_schema: Value,
}

#[derive(Debug, Deserialize)]
pub struct ToolCallResult {
    #[serde(default)]
    pub content: Vec<Value>,
    #[serde(rename = "isError")]
    #[serde(default)]
    pub is_error: bool,
}

fn default_config_path() -> PathBuf {
    home_dir().join(".tkai").join("mcp.json")
}

fn home_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home);
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile);
    }
    PathBuf::from(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_config_with_args() {
        let json = r#"{
            "mcpServers": {
                "context7": {
                    "command": "npx",
                    "args": ["-y", "@upstash/context7-mcp"]
                }
            }
        }"#;
        let config: McpConfig = serde_json::from_str(json).expect("parse");
        assert_eq!(config.mcp_servers.len(), 1);
        let server = config.mcp_servers.get("context7").expect("context7");
        assert_eq!(server.command, "npx");
        assert_eq!(server.args, vec!["-y", "@upstash/context7-mcp"]);
    }

    #[test]
    fn manager_tracks_status() {
        let mut servers = HashMap::new();
        servers.insert(
            "alpha".to_string(),
            McpServerConfig {
                command: "noop".to_string(),
                args: vec![],
            },
        );
        let manager = McpManager {
            servers,
            running: HashMap::new(),
        };
        let statuses = manager.list_status();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].name, "alpha");
        assert!(!statuses[0].running);
    }
}
