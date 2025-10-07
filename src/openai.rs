use std::io::{BufRead, BufReader};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use reqwest::blocking::Client;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn system<T: Into<String>>(content: T) -> Self {
        Self {
            role: "system".to_string(),
            content: content.into(),
        }
    }

    pub fn user<T: Into<String>>(content: T) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
        }
    }
}

pub struct ChatClient {
    client: Client,
    model: String,
    endpoint: String,
}

impl ChatClient {
    pub fn new(
        api_key: impl Into<String>,
        model: impl Into<String>,
        base_url: Option<String>,
    ) -> Result<Self> {
        let api_key = api_key.into();
        let model = model.into();
        let endpoint = base_url.unwrap_or_else(|| "https://api.openai.com/v1".to_string());

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", api_key))
                .context("failed to encode Authorization header")?,
        );

        let client = Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(60))
            .build()
            .context("failed to build HTTP client")?;

        Ok(Self {
            client,
            model,
            endpoint,
        })
    }

    pub fn chat_completion(&self, messages: &[ChatMessage]) -> Result<ChatMessage> {
        let url = format!("{}/chat/completions", self.endpoint);
        let request = ChatCompletionRequest {
            model: self.model.clone(),
            messages: messages.to_vec(),
            stream: false,
        };

        let response = self
            .client
            .post(&url)
            .json(&request)
            .send()
            .context("failed to send request to OpenAI API")?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            return Err(anyhow!("OpenAI API returned {}: {}", status, body));
        }

        let completion: ChatCompletionResponse = response
            .json()
            .context("failed to parse OpenAI completion response")?;

        completion
            .choices
            .into_iter()
            .next()
            .map(|choice| choice.message)
            .ok_or_else(|| anyhow!("OpenAI API returned no choices"))
    }

    pub fn chat_stream<F>(&self, messages: &[ChatMessage], mut on_delta: F) -> Result<ChatMessage>
    where
        F: FnMut(&str),
    {
        let url = format!("{}/chat/completions", self.endpoint);
        let request = ChatCompletionRequest {
            model: self.model.clone(),
            messages: messages.to_vec(),
            stream: true,
        };

        let response = self
            .client
            .post(&url)
            .json(&request)
            .send()
            .context("failed to send request to OpenAI API")?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            return Err(anyhow!("OpenAI API returned {}: {}", status, body));
        }

        let mut reader = BufReader::new(response);
        let mut line = String::new();
        let mut role: Option<String> = None;
        let mut content = String::new();
        let mut finished = false;

        while !finished {
            line.clear();
            let read = reader
                .read_line(&mut line)
                .context("failed to read streaming line from OpenAI API")?;

            if read == 0 {
                break;
            }

            let trimmed = line.trim_end_matches(['\r', '\n']);

            if trimmed.is_empty() {
                continue;
            }

            if let Some(stripped) = trimmed.strip_prefix("data:") {
                let payload = stripped.trim_start();
                if payload == "[DONE]" {
                    finished = true;
                    continue;
                }

                let event: ChatCompletionStreamResponse = serde_json::from_str(payload)
                    .context("failed to parse OpenAI stream payload")?;

                for choice in event.choices {
                    if let Some(delta) = choice.delta {
                        if let Some(new_role) = delta.role {
                            role = Some(new_role);
                        }
                        if let Some(piece) = delta.content {
                            if !piece.is_empty() {
                                on_delta(&piece);
                                content.push_str(&piece);
                            }
                        }
                    }
                }
            }
        }

        Ok(ChatMessage {
            role: role.unwrap_or_else(|| "assistant".to_string()),
            content,
        })
    }
}

#[derive(Debug, Serialize)]
struct ChatCompletionRequest {
    model: String,
    messages: Vec<ChatMessage>,
    stream: bool,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionStreamResponse {
    choices: Vec<StreamChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<CompletionChoice>,
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    delta: Option<ChatMessageDelta>,
}

#[derive(Debug, Deserialize)]
struct CompletionChoice {
    message: ChatMessage,
}

#[derive(Debug, Deserialize)]
struct ChatMessageDelta {
    role: Option<String>,
    content: Option<String>,
}
