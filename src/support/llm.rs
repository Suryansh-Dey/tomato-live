//! OpenRouter's chat API, as much of it as support needs.

use anyhow::{Context, bail};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone)]
pub struct Llm {
    http: reqwest::Client,
    url: String,
    key: String,
    model: String,
}

#[derive(Debug, Deserialize)]
pub struct Reply {
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<ToolCall>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub function: Function,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Function {
    pub name: String,
    /// JSON, as text. The model wrote it, so it may not parse.
    pub arguments: String,
}

impl ToolCall {
    /// As the conversation must repeat it.
    pub fn echo(&self) -> Value {
        json!({ "id": self.id, "type": "function",
                "function": { "name": self.function.name, "arguments": self.function.arguments } })
    }
}

impl Llm {
    pub fn new(http: reqwest::Client, url: &str, key: String, model: String) -> Self {
        Self { http, url: format!("{url}/chat/completions"), key, model }
    }

    /// The model's next message. It must call a tool.
    pub async fn next(&self, messages: &[Value], tools: &Value) -> anyhow::Result<Reply> {
        let request = json!({
            "model": self.model,
            "messages": messages,
            "tools": tools,
            "tool_choice": "required",
            "parallel_tool_calls": true,
            "temperature": 0,
            "max_tokens": 700,
            // A look-up and a sentence. Thinking first would only keep the customer waiting.
            "reasoning": { "enabled": false },
        });
        let response = match self.send(&request).await {
            // Asking again can't do anything twice.
            Err(error) if error.is_connect() || error.is_request() => self.send(&request).await,
            Ok(busy) if busy.status().is_server_error() || busy.status() == StatusCode::TOO_MANY_REQUESTS => {
                self.send(&request).await
            }
            sent => sent,
        }?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            bail!("the model's provider answered {status}: {}", body.chars().take(300).collect::<String>());
        }
        #[derive(Deserialize)]
        struct Completion {
            choices: Vec<Choice>,
        }
        #[derive(Deserialize)]
        struct Choice {
            message: Reply,
        }
        let completion: Completion = serde_json::from_str(&body).context("reading the model's answer")?;
        let choice = completion.choices.into_iter().next().context("the model sent no answer")?;
        Ok(choice.message)
    }

    async fn send(&self, request: &Value) -> reqwest::Result<reqwest::Response> {
        self.http.post(&self.url).bearer_auth(&self.key).json(request).send().await
    }
}
