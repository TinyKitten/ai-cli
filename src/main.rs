mod mcp;
mod openai;

use std::env;
use std::io::{self, Write};

use crate::mcp::{McpManager, McpNotice};
use crate::openai::{ChatClient, ChatMessage};
use anyhow::{Context, Result};
use dialoguer::Select;
use dotenvy::dotenv;
use nanoid::nanoid;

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
                        Ok(()) => println!("Connected to MCP server '{name}'."),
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
                println!("  {marker} {}", status.name);
            }
        }
        Some("connect") => {
            if let Some(name) = args.get(1) {
                match manager.connect(name) {
                    Ok(()) => println!("Connected to MCP server '{name}'."),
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
        Some("help") => {
            println!("MCP commands: /mcp list | /mcp connect <name> | /mcp disconnect <name>");
        }
        Some(other) => {
            println!("Unknown MCP subcommand '{other}'. Try /mcp help.");
        }
    }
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
}
