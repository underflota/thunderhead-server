//! A minimal Ollama client: `/api/chat` with native tool calling.
//!
//! Requests are deterministic (`temperature: 0`), never "think" (Qwen3's
//! reasoning mode adds hundreds of tokens per request), and ask Ollama to keep
//! the model loaded forever (`keep_alive: -1`) so the first message after a
//! quiet spell doesn't pay a reload. Ollama reuses its KV cache for an
//! identical prompt prefix, so the system prompt and earlier turns are not
//! re-processed on every request.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::config::LlmConfig;

pub struct Ollama {
    http: ureq::Agent,
    pub config: LlmConfig,
}

/// What the model said: tool calls (native), and/or text.
#[derive(Debug, Default)]
pub struct ChatOutput {
    pub content: String,
    pub tool_calls: Vec<(String, Value)>,
    pub prompt_tokens: u64,
    pub output_tokens: u64,
    pub elapsed: Duration,
}

impl Ollama {
    pub fn new(config: LlmConfig) -> Self {
        let http = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(Duration::from_secs(config.timeout_secs))
            .build();
        Self { http, config }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.config.url.trim_end_matches('/'))
    }

    /// Checks Ollama is up and has the configured model.
    pub fn check(&self) -> Result<()> {
        let tags: Value = self
            .http
            .get(&self.url("/api/tags"))
            .timeout(Duration::from_secs(5))
            .call()
            .map_err(|e| anyhow!("can't reach Ollama at {}: {e}", self.config.url))?
            .into_json()?;
        let have: Vec<&str> = tags["models"]
            .as_array()
            .map(|m| m.iter().filter_map(|m| m["name"].as_str()).collect())
            .unwrap_or_default();
        let want = &self.config.model;
        let found = have
            .iter()
            .any(|h| h == want || *h == format!("{want}:latest"));
        if !found {
            bail!(
                "Ollama has no model {want:?} (have: {}); run `ollama pull {want}`",
                have.join(", ")
            );
        }
        Ok(())
    }

    /// Names of the models Ollama has downloaded.
    pub fn installed(&self) -> Result<Vec<String>> {
        self.names("/api/tags")
    }

    /// Names of the models currently loaded in memory.
    pub fn loaded(&self) -> Result<Vec<String>> {
        self.names("/api/ps")
    }

    fn names(&self, path: &str) -> Result<Vec<String>> {
        let v: Value = self
            .http
            .get(&self.url(path))
            .timeout(Duration::from_secs(5))
            .call()
            .map_err(|e| anyhow!("can't reach Ollama at {}: {e}", self.config.url))?
            .into_json()?;
        Ok(v["models"]
            .as_array()
            .map(|m| {
                m.iter()
                    .filter_map(|m| m["name"].as_str())
                    .map(|n| n.trim_end_matches(":latest").to_string())
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Unloads a model from memory (it stays downloaded).
    pub fn unload(&self, model: &str) -> Result<()> {
        self.http
            .post(&self.url("/api/generate"))
            .send_json(json!({"model": model, "keep_alive": 0}))
            .map_err(|e| anyhow!("unloading {model}: {e}"))?;
        Ok(())
    }

    /// One chat turn. `messages` is the whole conversation, system first.
    pub fn chat(&self, messages: &[Value], tools: &[Value]) -> Result<ChatOutput> {
        let body = json!({
            "model": self.config.model,
            "messages": messages,
            "tools": tools,
            "stream": false,
            "think": false,
            "keep_alive": -1,
            "options": {
                "temperature": 0,
                "num_ctx": self.config.num_ctx,
                "num_predict": self.config.max_tokens,
                "num_gpu": self.config.num_gpu,
            },
        });
        let started = Instant::now();
        let resp: Value = match self.http.post(&self.url("/api/chat")).send_json(&body) {
            Ok(r) => r.into_json().context("reading Ollama's reply")?,
            Err(ureq::Error::Status(code, r)) => {
                let text = r.into_string().unwrap_or_default();
                bail!("Ollama returned {code}: {text}");
            }
            Err(e) => bail!("can't reach Ollama at {}: {e}", self.config.url),
        };
        let msg = &resp["message"];
        let tool_calls = msg["tool_calls"]
            .as_array()
            .map(|calls| {
                calls
                    .iter()
                    .filter_map(|c| {
                        let f = &c["function"];
                        let name = f["name"].as_str()?.to_string();
                        let args = match &f["arguments"] {
                            // Some models double-encode the arguments.
                            Value::String(s) => serde_json::from_str(s).unwrap_or(json!({})),
                            Value::Null => json!({}),
                            other => other.clone(),
                        };
                        Some((name, args))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(ChatOutput {
            content: msg["content"].as_str().unwrap_or_default().to_string(),
            tool_calls,
            prompt_tokens: resp["prompt_eval_count"].as_u64().unwrap_or(0),
            output_tokens: resp["eval_count"].as_u64().unwrap_or(0),
            elapsed: started.elapsed(),
        })
    }

    /// The `message` object to put back into the history for an assistant
    /// turn with native tool calls.
    pub fn assistant_message(content: &str, calls: &[(String, Value)]) -> Value {
        if calls.is_empty() {
            return json!({"role": "assistant", "content": content});
        }
        let calls: Vec<Value> = calls
            .iter()
            .map(|(name, args)| json!({"function": {"name": name, "arguments": args}}))
            .collect();
        json!({"role": "assistant", "content": content, "tool_calls": calls})
    }

    pub fn tool_message(name: &str, result: &Value) -> Value {
        json!({"role": "tool", "tool_name": name, "content": result.to_string()})
    }
}
