use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Deserialize)]
pub struct McpConfig {
    #[serde(rename = "mcpServers")]
    pub mcp_servers: HashMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct McpServerConfig {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
}

pub enum McpNotice {
    MissingConfig(PathBuf),
    ParseError(PathBuf, String),
    IoError(PathBuf, String),
}

pub struct McpManager {
    servers: HashMap<String, McpServerConfig>,
    running: HashMap<String, McpRuntime>,
}

enum McpRuntime {
    Command(CommandRuntime),
    Sse(SseRuntime),
}

struct CommandRuntime {
    child: Child,
    stdout_handle: Option<thread::JoinHandle<()>>,
    stderr_handle: Option<thread::JoinHandle<()>>,
}

struct SseRuntime {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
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

    pub fn connect(&mut self, name: &str) -> Result<()> {
        if self.running.contains_key(name) {
            return Err(anyhow!("MCP server '{name}' is already connected"));
        }
        let config = self
            .servers
            .get(name)
            .ok_or_else(|| anyhow!("MCP server '{name}' not found in configuration"))?;

        let runtime = if let Some(command) = &config.command {
            if config.url.is_some() {
                return Err(anyhow!(
                    "MCP server '{name}' configuration must not specify both command and url"
                ));
            }
            McpRuntime::Command(start_command_runtime(name, command, &config.args)?)
        } else if let Some(url) = &config.url {
            McpRuntime::Sse(start_sse_runtime(name, url)?)
        } else {
            return Err(anyhow!(
                "MCP server '{name}' configuration requires either 'command' or 'url'"
            ));
        };

        self.running.insert(name.to_string(), runtime);
        Ok(())
    }

    pub fn disconnect(&mut self, name: &str) -> Result<()> {
        let runtime = self
            .running
            .remove(name)
            .ok_or_else(|| anyhow!("MCP server '{name}' is not connected"))?;

        match runtime {
            McpRuntime::Command(mut process) => {
                let kill_result = match process.child.kill() {
                    Ok(()) => Ok(()),
                    Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
                    Err(err) => Err(err).context("failed to terminate MCP server"),
                };
                let _ = process.child.wait();
                if let Some(handle) = process.stdout_handle.take() {
                    let _ = handle.join();
                }
                if let Some(handle) = process.stderr_handle.take() {
                    let _ = handle.join();
                }
                kill_result
            }
            McpRuntime::Sse(mut process) => {
                process.stop.store(true, Ordering::SeqCst);
                if let Some(handle) = process.handle.take() {
                    let _ = handle.join();
                }
                Ok(())
            }
        }
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        for (name, mut runtime) in self.running.drain() {
            match &mut runtime {
                McpRuntime::Command(process) => {
                    if let Err(err) = process.child.kill() {
                        eprintln!("Failed to terminate MCP server '{name}': {err}");
                    }
                    let _ = process.child.wait();
                    if let Some(handle) = process.stdout_handle.take() {
                        let _ = handle.join();
                    }
                    if let Some(handle) = process.stderr_handle.take() {
                        let _ = handle.join();
                    }
                }
                McpRuntime::Sse(process) => {
                    process.stop.store(true, Ordering::SeqCst);
                    if let Some(handle) = process.handle.take() {
                        let _ = handle.join();
                    }
                }
            }
        }
    }
}

pub struct McpStatus<'a> {
    pub name: &'a str,
    pub running: bool,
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

fn start_command_runtime(name: &str, command: &str, args: &[String]) -> Result<CommandRuntime> {
    let mut cmd = Command::new(command);
    if !args.is_empty() {
        cmd.args(args);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to start MCP server '{name}'"))?;

    let stdout_handle = child
        .stdout
        .take()
        .map(|stdout| spawn_stream_forwarder(stdout));
    let stderr_handle = child
        .stderr
        .take()
        .map(|stderr| spawn_stream_forwarder(stderr));

    Ok(CommandRuntime {
        child,
        stdout_handle,
        stderr_handle,
    })
}

fn start_sse_runtime(name: &str, url: &str) -> Result<SseRuntime> {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let url = url.to_string();
    let name = name.to_string();

    let handle = thread::Builder::new()
        .name(format!("mcp-sse-{name}"))
        .spawn(move || run_sse_stream(&name, &url, thread_stop))
        .context("failed to spawn MCP SSE reader thread")?;

    Ok(SseRuntime {
        stop,
        handle: Some(handle),
    })
}

fn spawn_stream_forwarder<R>(stream: R) -> thread::JoinHandle<()>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut buffer = String::new();
        while let Ok(bytes) = reader.read_line(&mut buffer) {
            if bytes == 0 {
                break;
            }
            if buffer.is_empty() {
                continue;
            }
            if let Err(err) = forward_line_to_stdout(&buffer) {
                eprintln!("Failed to forward MCP output: {err}");
                break;
            }
            buffer.clear();
        }
    })
}

fn run_sse_stream(name: &str, url: &str, stop: Arc<AtomicBool>) {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(2))
        .timeout_write(Duration::from_secs(10))
        .build();

    let response = agent.get(url).set("Accept", "text/event-stream").call();

    let response = match response {
        Ok(resp) => resp,
        Err(err) => {
            eprintln!("Failed to connect to MCP SSE '{name}': {err}");
            return;
        }
    };

    let mut reader = BufReader::new(response.into_reader());
    let mut buffer = String::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match reader.read_line(&mut buffer) {
            Ok(0) => break,
            Ok(_) => {
                if buffer.trim().is_empty() {
                    buffer.clear();
                    continue;
                }
                if let Err(err) = forward_line_to_stdout(&buffer) {
                    eprintln!("Failed to forward MCP SSE output for '{name}': {err}");
                    break;
                }
                buffer.clear();
            }
            Err(err) => {
                if err.kind() == ErrorKind::TimedOut || err.kind() == ErrorKind::WouldBlock {
                    buffer.clear();
                    continue;
                }
                eprintln!("Error reading MCP SSE '{name}': {err}");
                break;
            }
        }
    }
}

fn forward_line_to_stdout(line: &str) -> io::Result<()> {
    let mut stdout = io::stdout();
    write_line_with_leading_newline(&mut stdout, line)
}

fn write_line_with_leading_newline(writer: &mut dyn Write, line: &str) -> io::Result<()> {
    writer.write_all(b"\n")?;
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;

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
        assert_eq!(server.command.as_deref(), Some("npx"));
        assert_eq!(server.args, vec!["-y", "@upstash/context7-mcp"]);
        assert!(server.url.is_none());
    }

    #[test]
    fn parse_config_with_url() {
        let json = r#"{
            "mcpServers": {
                "figma": {
                    "url": "http://127.0.0.1:3845/mcp"
                }
            }
        }"#;
        let config: McpConfig = serde_json::from_str(json).expect("parse");
        let server = config.mcp_servers.get("figma").expect("figma");
        assert_eq!(server.url.as_deref(), Some("http://127.0.0.1:3845/mcp"));
        assert!(server.command.is_none());
    }

    #[test]
    fn manager_tracks_status() {
        let mut servers = HashMap::new();
        servers.insert(
            "alpha".to_string(),
            McpServerConfig {
                command: Some("noop".to_string()),
                args: vec![],
                url: None,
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

    #[test]
    fn write_line_with_leading_newline_prepends_newline() {
        let mut buffer = Vec::new();
        write_line_with_leading_newline(&mut buffer, "line1\n").expect("write");
        assert_eq!(buffer, b"\nline1\n");
    }

    #[test]
    fn write_line_with_leading_newline_flushes_writer() {
        struct CountingWriter {
            inner: Vec<u8>,
            flushed: bool,
        }

        impl Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.inner.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushed = true;
                Ok(())
            }
        }

        let mut writer = CountingWriter {
            inner: Vec::new(),
            flushed: false,
        };

        write_line_with_leading_newline(&mut writer, "content").expect("write");
        assert_eq!(writer.inner, b"\ncontent");
        assert!(writer.flushed);
    }
}
