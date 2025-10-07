mod mcp;
mod openai;

use std::collections::HashMap;
use std::env;
use std::io::{self, Write};

use crate::mcp::{ListToolsResult, McpManager, McpNotice, ToolCallResult, ToolDefinition};
use crate::openai::{ChatClient, ChatMessage};
use anyhow::{Context, Result, anyhow};
use dialoguer::Select;
use dotenvy::dotenv;
use nanoid::nanoid;
use serde::Deserialize;
use serde_json::{self, Map, Value, json};

struct ChatSession {
    id: String,
    title: Option<String>,
    history: Vec<ChatMessage>,
}

enum ChatSelection {
    Existing(usize),
    NewChat,
}

impl ChatSession {
    fn new(id: String, system_prompt: Option<&str>) -> Self {
        let mut history = Vec::new();
        if let Some(prompt) = system_prompt {
            let trimmed = prompt.trim();
            if !trimmed.is_empty() {
                history.push(ChatMessage::system(trimmed.to_string()));
            }
        }
        Self {
            id,
            title: None,
            history,
        }
    }

    fn display_title(&self) -> String {
        self.title.clone().unwrap_or_else(|| "New chat".to_string())
    }

    fn label(&self) -> String {
        format!("{} ({})", self.display_title(), self.id)
    }
}

fn main() -> Result<()> {
    dotenv().ok();

    let api_key =
        env::var("OPENAI_API_KEY").context("set OPENAI_API_KEY to a valid OpenAI API token")?;
    let model = env::var("OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());
    let base_url = env::var("OPENAI_BASE_URL").ok();

    let system_prompt = env::var("OPENAI_SYSTEM_PROMPT")
        .unwrap_or_else(|_| "You are a helpful assistant for an internal CLI PoC.".to_string());
    let system_prompt = system_prompt;
    let system_prompt_ref = (!system_prompt.trim().is_empty()).then(|| system_prompt.as_str());

    let client = ChatClient::new(api_key, model, base_url)?;
    let (mut mcp_manager, mcp_notice) = McpManager::load_default();

    let mut sessions = Vec::new();
    let mut active_index = start_new_session(&mut sessions, system_prompt_ref);

    println!("Interactive OpenAI chat. Type /exit or /quit to stop.\n");
    println!("Commands: /new (start chat) /chats (switch) /mcp (manage MCP) /exit (quit)\n");
    match mcp_notice {
        Some(McpNotice::MissingConfig(path)) => {
            println!(
                "MCP configuration not found at {}. MCP features are disabled.",
                path.display()
            );
        }
        Some(McpNotice::ParseError(path, err)) => {
            println!(
                "Failed to parse MCP configuration at {}: {}. MCP features are disabled until fixed.",
                path.display(),
                err
            );
        }
        Some(McpNotice::IoError(path, err)) => {
            println!(
                "Failed to load MCP configuration at {}: {}. MCP features are disabled.",
                path.display(),
                err
            );
        }
        None => {
            if mcp_manager.is_configured() {
                for name in mcp_manager.server_names() {
                    match mcp_manager.connect(&name) {
                        Ok(snapshot) => {
                            let display_name = snapshot
                                .server_info
                                .as_ref()
                                .map(|info| info.title.as_deref().unwrap_or(&info.name))
                                .unwrap_or("unknown");
                            let version = snapshot
                                .server_info
                                .as_ref()
                                .and_then(|info| info.version.as_deref())
                                .unwrap_or("n/a");
                            println!(
                                "Connected to MCP server '{name}' ({display_name}, v{version}, protocol {}).",
                                snapshot.protocol_version
                            );

                            if let Some(instructions) = snapshot.instructions.as_ref() {
                                let trimmed = instructions.trim();
                                if !trimmed.is_empty() {
                                    println!("[MCP:{name}] {trimmed}");
                                }
                            }
                        }
                        Err(err) => {
                            eprintln!("Failed to connect to MCP server '{name}' on startup: {err}");
                        }
                    }
                }
            }
        }
    }

    let mut input = String::new();
    loop {
        let prompt_title = sessions
            .get(active_index)
            .map(|session| truncate_for_label(&session.display_title(), 20))
            .unwrap_or_else(|| "unknown".to_string());
        print!("you[{prompt_title}]> ");
        io::stdout().flush().ok();

        input.clear();
        let bytes = io::stdin()
            .read_line(&mut input)
            .context("failed to read stdin")?;
        if bytes == 0 {
            println!("\nEOF reached, exiting.");
            break;
        }

        let trimmed = input.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed.starts_with('/') {
            let mut parts = trimmed.split_whitespace();
            let command = parts.next().unwrap_or("");
            match command {
                "/exit" | "/quit" => {
                    println!("Goodbye.");
                    break;
                }
                "/new" => {
                    active_index = start_new_session(&mut sessions, system_prompt_ref);
                    let new_title = sessions[active_index].display_title();
                    println!("Started new chat '{new_title}'.");
                }
                "/chats" | "/switch" | "/list" => match select_chat(&sessions, active_index) {
                    Ok(Some(ChatSelection::Existing(index))) => {
                        active_index = index;
                        let selected = sessions[active_index].display_title();
                        println!("Switched to '{selected}'.");
                    }
                    Ok(Some(ChatSelection::NewChat)) => {
                        active_index = start_new_session(&mut sessions, system_prompt_ref);
                        let new_title = sessions[active_index].display_title();
                        println!("Started new chat '{new_title}'.");
                    }
                    Ok(None) => {
                        println!("Chat selection cancelled.");
                    }
                    Err(err) => {
                        eprintln!("Failed to select chat: {err}");
                    }
                },
                "/mcp" => {
                    let args: Vec<&str> = parts.collect();
                    handle_mcp_command(&mut mcp_manager, &args);
                }
                "/help" => {
                    println!("Available commands: /new, /chats, /mcp, /exit");
                }
                other => {
                    println!("Unknown command '{other}'. Try /help.");
                }
            }
            continue;
        }

        let session = sessions
            .get_mut(active_index)
            .expect("active chat session should exist");
        session.history.push(ChatMessage::user(trimmed.to_string()));
        attempt_auto_tool_calls(session, trimmed, &mut mcp_manager, &client);
        let needs_title = session.title.is_none();

        const THINKING_LABEL: &str = "assistant (thinking...)> ";
        const ASSISTANT_LABEL: &str = "assistant> ";
        let clear_width = THINKING_LABEL.len().max(ASSISTANT_LABEL.len()) + 2;

        print!("{THINKING_LABEL}");
        io::stdout().flush().ok();

        let mut printed_any = false;
        let mut last_char_newline = false;

        let result = client.chat_stream(&session.history, |delta| {
            if !printed_any {
                print!("\r{:width$}", "", width = clear_width);
                print!("\r{ASSISTANT_LABEL}");
            }
            if let Some(last) = delta.chars().last() {
                last_char_newline = last == '\n';
            }
            printed_any = true;
            print!("{delta}");
            io::stdout().flush().ok();
        });

        match result {
            Ok(reply) => {
                if !printed_any {
                    print!("\r{:width$}", "", width = clear_width);
                    print!("\r{ASSISTANT_LABEL}");
                }
                if !last_char_newline {
                    println!();
                }
                println!();
                session.history.push(reply);
                if needs_title && session.title.is_none() {
                    ensure_title(session, &client);
                }
            }
            Err(err) => {
                print!("\r{:width$}", "", width = clear_width);
                print!("\r{ASSISTANT_LABEL}");
                println!();
                eprintln!("Error: {err}");
                session.history.pop();
                println!();
            }
        }
        if needs_title && session.title.is_none() {
            ensure_title(session, &client);
        }
    }

    Ok(())
}

fn start_new_session(sessions: &mut Vec<ChatSession>, system_prompt: Option<&str>) -> usize {
    let id = nanoid!(8);
    let session = ChatSession::new(id, system_prompt);
    sessions.push(session);
    sessions.len() - 1
}

fn select_chat(sessions: &[ChatSession], active_index: usize) -> Result<Option<ChatSelection>> {
    let mut items: Vec<String> = sessions.iter().map(|session| session.label()).collect();
    items.push("Start new conversation".to_string());

    let default_index = if items.is_empty() {
        0
    } else {
        active_index
            .min(sessions.len().saturating_sub(1))
            .min(items.len().saturating_sub(1))
    };

    Select::new()
        .with_prompt("Select chat")
        .items(&items)
        .default(default_index)
        .interact_opt()
        .context("chat selection failed")
        .map(|selection| match selection {
            Some(choice) if choice < sessions.len() => Some(ChatSelection::Existing(choice)),
            Some(choice) if choice == sessions.len() => Some(ChatSelection::NewChat),
            Some(_) => None,
            None => None,
        })
}

fn handle_mcp_command(manager: &mut McpManager, args: &[&str]) {
    if !manager.is_configured() {
        println!("No MCP configuration loaded. Configure ~/.tkai/mcp.json to enable MCP features.");
        return;
    }

    match args.first().copied() {
        Some("list") | None => {
            let statuses = manager.list_status();
            if statuses.is_empty() {
                println!("No MCP servers defined in configuration.");
                return;
            }
            println!("Configured MCP servers:");
            for status in statuses {
                let marker = if status.running {
                    "[connected]"
                } else {
                    "[idle]"
                };
                if status.running {
                    if let Some(snapshot) = manager.session_snapshot(status.name) {
                        let label = snapshot
                            .server_info
                            .as_ref()
                            .map(|info| info.title.as_deref().unwrap_or(&info.name))
                            .unwrap_or("unknown");
                        let version = snapshot
                            .server_info
                            .as_ref()
                            .and_then(|info| info.version.as_deref())
                            .unwrap_or("n/a");
                        println!(
                            "  {marker} {} ({label}, v{version}, protocol {})",
                            status.name, snapshot.protocol_version
                        );
                    } else {
                        println!("  {marker} {}", status.name);
                    }
                } else {
                    println!("  {marker} {}", status.name);
                }
            }
        }
        Some("connect") => {
            if let Some(name) = args.get(1) {
                match manager.connect(name) {
                    Ok(snapshot) => {
                        let display_name = snapshot
                            .server_info
                            .as_ref()
                            .map(|info| info.title.as_deref().unwrap_or(&info.name))
                            .unwrap_or("unknown");
                        let version = snapshot
                            .server_info
                            .as_ref()
                            .and_then(|info| info.version.as_deref())
                            .unwrap_or("n/a");
                        println!(
                            "Connected to MCP server '{name}' ({display_name}, v{version}, protocol {}).",
                            snapshot.protocol_version
                        );

                        if let Some(instructions) = snapshot.instructions.as_ref() {
                            let trimmed = instructions.trim();
                            if !trimmed.is_empty() {
                                println!("[MCP:{name}] {trimmed}");
                            }
                        }
                    }
                    Err(err) => eprintln!("Failed to connect to '{name}': {err}"),
                }
            } else {
                println!("Usage: /mcp connect <server-name>");
            }
        }
        Some("disconnect") => {
            if let Some(name) = args.get(1) {
                match manager.disconnect(name) {
                    Ok(()) => println!("Disconnected MCP server '{name}'."),
                    Err(err) => eprintln!("Failed to disconnect '{name}': {err}"),
                }
            } else {
                println!("Usage: /mcp disconnect <server-name>");
            }
        }
        Some("tools") => {
            if let Some(name) = args.get(1) {
                let cursor = args.get(2).copied();
                match manager.list_tools(name, cursor) {
                    Ok(list) => display_tools(name, list),
                    Err(err) => eprintln!("Failed to list tools for '{name}': {err}"),
                }
            } else {
                println!("Usage: /mcp tools <server-name> [cursor]");
            }
        }
        Some("call") => {
            if args.len() < 3 {
                println!("Usage: /mcp call <server-name> <tool-name> [json-arguments]");
                return;
            }
            let server = args[1];
            let tool = args[2];
            let json_args = if args.len() > 3 {
                let joined = args[3..].join(" ");
                if joined.trim().is_empty() {
                    json!({})
                } else {
                    match serde_json::from_str::<Value>(&joined) {
                        Ok(value) => value,
                        Err(err) => {
                            eprintln!("Failed to parse tool arguments as JSON: {err}");
                            return;
                        }
                    }
                }
            } else {
                json!({})
            };

            if !json_args.is_object() {
                eprintln!("Tool arguments must be a JSON object.");
                return;
            }

            match manager.call_tool(server, tool, json_args) {
                Ok(result) => display_tool_result(server, tool, result),
                Err(err) => eprintln!("Failed to call '{tool}' on '{server}': {err}"),
            }
        }
        Some("help") => {
            println!(
                "MCP commands: /mcp list | /mcp connect <name> | /mcp disconnect <name> | \
 /mcp tools <name> [cursor] | /mcp call <name> <tool> [json-arguments]"
            );
        }
        Some(other) => {
            println!("Unknown MCP subcommand '{other}'. Try /mcp help.");
        }
    }
}

fn display_tools(server: &str, list: ListToolsResult) {
    if list.tools.is_empty() {
        println!("No tools exposed by '{server}'.");
    } else {
        println!("Tools exposed by '{server}':");
        for tool in list.tools {
            let title = tool.title.as_deref().unwrap_or_else(|| tool.name.as_str());
            if let Some(description) = tool.description.as_deref() {
                println!("  - {} ({title})", tool.name);
                println!("      {description}");
            } else {
                println!("  - {} ({title})", tool.name);
            }

            if let Some(summary) = schema_param_summary(&tool.input_schema) {
                println!("      {summary}");
            }
            if !tool.output_schema.is_null() {
                println!("      returns schema available");
            }
        }
    }

    if let Some(cursor) = list.next_cursor {
        println!("Next cursor: {cursor}");
    }
}

fn display_tool_result(server: &str, tool: &str, result: ToolCallResult) {
    let (lines, flagged_error) = summarize_tool_result(&result);
    if flagged_error {
        println!("[MCP:{server}] Tool '{tool}' reported an error flag.");
    }

    if lines.len() == 1 && lines[0] == "(no content)" {
        println!("[MCP:{server}] Tool '{tool}' returned no content.");
        return;
    }

    println!("[MCP:{server}] Tool '{tool}' returned:");
    for line in &lines {
        println!("  - {}", line);
    }
}

fn format_tool_content(value: &Value) -> String {
    match value.get("type").and_then(Value::as_str) {
        Some("text") => value
            .get("text")
            .and_then(Value::as_str)
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "(empty text)".to_string()),
        Some(_) => value.to_string(),
        None => value.to_string(),
    }
}

fn summarize_tool_result(result: &ToolCallResult) -> (Vec<String>, bool) {
    let mut lines = Vec::new();
    if result.content.is_empty() {
        lines.push("(no content)".to_string());
    } else {
        for item in &result.content {
            let text = format_tool_content(item);
            if !text.is_empty() {
                lines.push(text);
            }
        }
        if lines.is_empty() {
            lines.push("(no content)".to_string());
        }
    }
    (lines, result.is_error)
}

fn attempt_auto_tool_calls(
    session: &mut ChatSession,
    input: &str,
    mcp_manager: &mut McpManager,
    client: &ChatClient,
) -> bool {
    let (tool_catalog, tool_map) = match build_tool_catalog(mcp_manager) {
        Ok(result) => result,
        Err(err) => {
            eprintln!("[MCP] Failed to build tool catalog: {err}");
            return false;
        }
    };

    if tool_catalog.is_empty() {
        return false;
    }

    let summary = format_tool_catalog(&tool_catalog, 12, 1500);
    let decision = match request_tool_decision(client, &summary, input) {
        Ok(decision) => decision,
        Err(err) => {
            eprintln!("[MCP] Tool decision failed: {err}");
            return false;
        }
    };

    if !decision.invoke {
        return false;
    }

    let server = match decision.server.as_deref() {
        Some(name) => name,
        None => return false,
    };
    let tool = match decision.tool.as_deref() {
        Some(name) => name,
        None => return false,
    };

    let arguments = match decision.arguments {
        Some(Value::Object(map)) => map,
        Some(other) => {
            eprintln!("[MCP:{server}] Tool '{tool}' decision has non-object arguments: {other}");
            return false;
        }
        None => Map::new(),
    };

    if let Err(err) = ensure_server_connected(mcp_manager, server) {
        eprintln!("[MCP:{server}] Failed to ensure connection: {err}");
        return false;
    }

    let tools_for_server = match tool_map.get(server) {
        Some(map) => map,
        None => return false,
    };
    let tool_definition = match tools_for_server.get(tool) {
        Some(definition) => definition,
        None => {
            eprintln!("[MCP:{server}] Tool '{tool}' not found in catalog.");
            return false;
        }
    };

    if let Err(err) = validate_arguments(tool_definition, &arguments) {
        eprintln!("[MCP:{server}] Tool '{tool}' arguments rejected: {err}");
        return false;
    }

    match mcp_manager.call_tool(server, tool, Value::Object(arguments.clone())) {
        Ok(result) => {
            let (lines, flagged_error) = summarize_tool_result(&result);
            println!("[MCP:{server}] Tool '{tool}' auto-invoked via LLM-driven decision.");
            for line in &lines {
                println!("  - {}", line);
            }
            if flagged_error {
                println!("  (tool flagged error)");
            }

            let mut content = format!("[MCP auto] {}::{}\n{}", server, tool, lines.join("\n"));
            if flagged_error {
                content.push_str("\n(tool flagged error)");
            }
            session.history.push(ChatMessage {
                role: "assistant".to_string(),
                content,
            });
            true
        }
        Err(err) => {
            eprintln!("[MCP:{server}] Failed to call '{tool}': {err}");
            false
        }
    }
}

#[derive(Debug, Clone)]
struct ToolSummary {
    server: String,
    display_name: String,
    tool_name: String,
    required: Vec<String>,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ToolDecision {
    invoke: bool,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    arguments: Option<Value>,
}

fn build_tool_catalog(
    mcp_manager: &mut McpManager,
) -> Result<(
    Vec<ToolSummary>,
    HashMap<String, HashMap<String, ToolDefinition>>,
)> {
    let mut summaries = Vec::new();
    let mut tool_map: HashMap<String, HashMap<String, ToolDefinition>> = HashMap::new();

    let servers: Vec<String> = mcp_manager
        .list_status()
        .into_iter()
        .map(|status| status.name.to_string())
        .collect();

    for server_name in servers {
        if ensure_server_connected(mcp_manager, &server_name).is_err() {
            continue;
        }

        let display_name = mcp_manager
            .session_snapshot(&server_name)
            .and_then(|snapshot| {
                snapshot
                    .server_info
                    .map(|info| info.title.unwrap_or(info.name))
            })
            .unwrap_or_else(|| server_name.clone());

        let tools = match collect_all_tools(mcp_manager, &server_name) {
            Ok(list) => list,
            Err(err) => {
                eprintln!("[MCP:{server_name}] Failed to enumerate tools for catalog: {err}");
                continue;
            }
        };

        let entry = tool_map
            .entry(server_name.clone())
            .or_insert_with(HashMap::new);

        for tool in tools {
            entry.insert(tool.name.clone(), tool.clone());
            summaries.push(ToolSummary {
                server: server_name.clone(),
                display_name: display_name.clone(),
                tool_name: tool.name.clone(),
                required: extract_required_fields(&tool.input_schema),
                description: tool.description.clone(),
            });
        }
    }

    Ok((summaries, tool_map))
}

fn format_tool_catalog(entries: &[ToolSummary], max_entries: usize, max_chars: usize) -> String {
    if entries.is_empty() {
        return "(no tools available)".to_string();
    }

    let mut out = String::new();
    for entry in entries.iter().take(max_entries) {
        let required = if entry.required.is_empty() {
            "(none)".to_string()
        } else {
            entry.required.join(", ")
        };
        let description = entry
            .description
            .as_deref()
            .map(|desc| truncate_text(desc, 120))
            .unwrap_or_else(|| "n/a".to_string());
        let line = format!(
            "- server: {} (display: {}) | tool: {} | required: {} | desc: {}",
            entry.server, entry.display_name, entry.tool_name, required, description
        );
        if !out.is_empty() && out.len() + line.len() + 1 > max_chars {
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }

    if out.is_empty() {
        "(tool list omitted)".to_string()
    } else {
        out
    }
}

fn request_tool_decision(
    client: &ChatClient,
    summary: &str,
    user_input: &str,
) -> Result<ToolDecision> {
    static SYSTEM_PROMPT: &str = r#"
You decide whether to invoke an MCP tool. Respond with a single JSON object only.
Schema:
{
  "invoke": boolean,
  "server": string | null,
  "tool": string | null,
  "arguments": object | null
}
Set invoke=false when no tool should run. For invoke=true, provide server/tool names exactly as given and include the arguments object with values copied from the user input. Do not fabricate data you cannot find. Do not add commentary.
"#;

    let user_prompt = format!(
        "Available MCP tools (trimmed):\n{}\n\nUser request:\n{}",
        summary, user_input
    );

    let response = client.chat_completion(&[
        ChatMessage::system(SYSTEM_PROMPT.to_string()),
        ChatMessage::user(user_prompt),
    ])?;

    let payload = extract_json_payload(&response.content);
    let decision: ToolDecision =
        serde_json::from_str(&payload).context("failed to parse tool decision JSON")?;
    Ok(decision)
}

fn ensure_server_connected(mcp_manager: &mut McpManager, server: &str) -> Result<()> {
    if mcp_manager.session_snapshot(server).is_some() {
        return Ok(());
    }
    match mcp_manager.connect(server) {
        Ok(_) => Ok(()),
        Err(err) => {
            if err.to_string().contains("already connected") {
                Ok(())
            } else {
                Err(err)
            }
        }
    }
}

fn validate_arguments(tool: &ToolDefinition, arguments: &Map<String, Value>) -> Result<()> {
    let required = extract_required_fields(&tool.input_schema);
    for key in required {
        if !arguments.contains_key(&key) {
            return Err(anyhow!("missing required argument '{key}'"));
        }
    }
    Ok(())
}

fn extract_required_fields(schema: &Value) -> Vec<String> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn truncate_text(text: &str, max_len: usize) -> String {
    if text.len() <= max_len {
        text.to_string()
    } else {
        let mut truncated = text[..max_len].to_string();
        truncated.push_str("...");
        truncated
    }
}

fn extract_json_payload(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.starts_with("```") {
        let mut lines = trimmed.lines();
        let _ = lines.next();
        let collected: Vec<&str> = lines.collect();
        if let Some(pos) = collected.iter().rposition(|line| line.trim() == "```") {
            collected[..pos].join("\n").trim().to_string()
        } else {
            trimmed.trim_matches('`').to_string()
        }
    } else {
        trimmed.to_string()
    }
}
fn collect_all_tools(mcp_manager: &McpManager, server: &str) -> Result<Vec<ToolDefinition>> {
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let list = mcp_manager.list_tools(server, cursor.as_deref())?;
        tools.extend(list.tools.into_iter());
        if let Some(next) = list.next_cursor {
            cursor = Some(next);
        } else {
            break;
        }
    }
    Ok(tools)
}

fn schema_param_summary(schema: &Value) -> Option<String> {
    let properties = schema.get("properties")?.as_object()?;
    if properties.is_empty() {
        return Some("params: (none)".to_string());
    }

    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let mut labels = Vec::new();
    for key in properties.keys() {
        if required.iter().any(|req| req == key) {
            labels.push(format!("{key}*"));
        } else {
            labels.push(key.clone());
        }
    }

    Some(format!("params: {}", labels.join(", ")))
}

fn truncate_for_label(text: &str, max_chars: usize) -> String {
    let first_line = text.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        return "empty".to_string();
    }

    truncate_with_ellipsis(first_line, max_chars)
}

fn truncate_with_ellipsis(text: &str, max_chars: usize) -> String {
    let mut truncated = String::new();
    let mut count = 0;
    for ch in text.chars() {
        if count >= max_chars {
            truncated.push_str("...");
            break;
        }
        truncated.push(ch);
        count += 1;
    }
    truncated
}

fn ensure_title(session: &mut ChatSession, client: &ChatClient) {
    if session.title.is_some() {
        return;
    }

    let model_title = generate_title_with_model(client, &session.history)
        .ok()
        .flatten();
    let fallback = infer_title_locally(&session.history);

    if let Some(title) = model_title.or(fallback) {
        session.title = Some(title);
    }
}

fn generate_title_with_model(
    client: &ChatClient,
    history: &[ChatMessage],
) -> Result<Option<String>> {
    let has_non_system = history
        .iter()
        .any(|message| message.role != "system" && !message.content.trim().is_empty());

    if !has_non_system {
        return Ok(None);
    }

    let mut messages = Vec::new();
    messages.push(ChatMessage::system(
        "You create concise titles for chat conversations. ".to_string()
            + "Summarize the main topic in 6 words or fewer and return only the title.",
    ));
    messages.extend(history.iter().cloned());
    messages.push(ChatMessage::user(
        "Return only the concise title without extra commentary.".to_string(),
    ));

    let completion = client.chat_completion(&messages)?;
    let title = sanitize_title(&completion.content);
    if title.is_empty() {
        return Ok(None);
    }

    Ok(Some(truncate_with_ellipsis(&title, 60)))
}

fn infer_title_locally(history: &[ChatMessage]) -> Option<String> {
    let candidate = history
        .iter()
        .find(|message| message.role == "user" && !message.content.trim().is_empty())
        .or_else(|| {
            history
                .iter()
                .find(|message| message.role == "assistant" && !message.content.trim().is_empty())
        })?;

    let first_line = candidate.content.lines().next()?.trim();
    if first_line.is_empty() {
        return None;
    }

    let cleaned = sanitize_title(first_line);
    if cleaned.is_empty() {
        return None;
    }

    let capitalized = capitalize_first(&cleaned);
    let title = truncate_with_ellipsis(&capitalized, 60);
    Some(title)
}

fn capitalize_first(text: &str) -> String {
    let mut chars = text.chars();
    if let Some(first) = chars.next() {
        let mut result = String::new();
        result.extend(first.to_uppercase());
        result.extend(chars);
        result
    } else {
        String::new()
    }
}

fn sanitize_title(raw: &str) -> String {
    let first_line = raw.lines().next().unwrap_or("").trim();
    let trimmed = first_line
        .trim_matches(|c: char| {
            matches!(c, '"' | '\'' | '`' | '.' | '!' | '?' | '。' | '！' | '？')
        })
        .trim();
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user_msg(content: &str) -> ChatMessage {
        ChatMessage::user(content.to_string())
    }

    fn assistant_msg(content: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: content.to_string(),
        }
    }

    #[test]
    fn infer_title_locally_prefers_first_user_message() {
        let history = vec![
            ChatMessage::system("System"),
            user_msg("rustのチャットツールを作りたい"),
            assistant_msg("いいですね"),
        ];

        let title = infer_title_locally(&history).expect("title should infer");
        assert_eq!(title, "Rustのチャットツールを作りたい");
    }

    #[test]
    fn infer_title_locally_falls_back_to_assistant_when_user_missing() {
        let history = vec![assistant_msg("sample suggestion")];
        let title = infer_title_locally(&history).expect("assistant title");
        assert_eq!(title, "Sample suggestion");
    }

    #[test]
    fn infer_title_locally_truncates_at_sixty_chars() {
        let long_text = "a".repeat(70);
        let history = vec![user_msg(&long_text)];

        let title = infer_title_locally(&history).expect("title");
        assert_eq!(title.len(), 63); // 60 chars + "..."
        assert!(title.ends_with("..."));
    }

    #[test]
    fn sanitize_title_strips_quotes_and_punctuation() {
        assert_eq!(sanitize_title("\"hello world!\""), "hello world");
        assert_eq!(sanitize_title("  `sample?`  "), "sample");
    }

    #[test]
    fn truncate_with_ellipsis_handles_short_text() {
        let text = truncate_with_ellipsis("hello", 10);
        assert_eq!(text, "hello");

        let truncated = truncate_with_ellipsis("longexample", 4);
        assert_eq!(truncated, "long...");
    }

    #[test]
    fn capitalize_first_handles_non_ascii() {
        assert_eq!(capitalize_first("éclair"), "Éclair");
        assert_eq!(capitalize_first(""), "");
    }

    #[test]
    fn extract_json_payload_handles_fence() {
        let input = "```json\n{\"invoke\":false}\n```";
        assert_eq!(extract_json_payload(input), "{\"invoke\":false}");
    }

    #[test]
    fn format_tool_catalog_caps_entries_and_length() {
        let entries = (0..3)
            .map(|i| ToolSummary {
                server: format!("srv{i}"),
                display_name: format!("Server {i}"),
                tool_name: format!("tool{i}"),
                required: vec!["url".to_string()],
                description: Some("Lorem ipsum dolor sit amet".to_string()),
            })
            .collect::<Vec<_>>();

        let rendered = format_tool_catalog(&entries, 2, 120);
        assert!(rendered.lines().count() <= 2);
        assert!(rendered.len() <= 120);
    }

    #[test]
    fn summarize_tool_result_extracts_text() {
        let result = ToolCallResult {
            content: vec![json!({"type": "text", "text": "  result  "})],
            is_error: true,
        };
        let (lines, flagged) = summarize_tool_result(&result);
        assert_eq!(lines, vec!["result".to_string()]);
        assert!(flagged);
    }

    #[test]
    fn validate_arguments_detects_missing_required() {
        let tool = ToolDefinition {
            name: "sample".to_string(),
            title: None,
            description: None,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file_key": { "type": "string" }
                },
                "required": ["file_key"]
            }),
            output_schema: json!({}),
        };

        let mut good_args = Map::new();
        good_args.insert("file_key".to_string(), Value::String("abc123".to_string()));
        assert!(validate_arguments(&tool, &good_args).is_ok());

        let bad_args = Map::new();
        assert!(validate_arguments(&tool, &bad_args).is_err());
    }
}
