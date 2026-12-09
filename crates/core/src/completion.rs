//! One-shot text completions the backend asks a model for itself, outside any
//! agent: the seam a feature such as task titles builds its prompt on.

use std::sync::Arc;

use async_trait::async_trait;
use moatless_types::http::HttpTimeouts;
use serde::{Deserialize, Serialize};

pub use crate::completion_config::{
    CompletionConfig, DEFAULT_COMPLETION_MODEL, DEFAULT_OPENAI_COMPLETION_MODEL, OPENAI_API_BASE,
};

/// One prompt and the instructions it is answered under.
#[derive(Debug, Clone, Copy)]
pub struct CompletionRequest<'a> {
    pub system: &'a str,
    pub prompt: &'a str,
}

#[derive(Debug, thiserror::Error)]
pub enum CompletionError {
    #[error("completion endpoint returned HTTP {status}")]
    Upstream { status: u16 },
    #[error("completion request failed")]
    Transport(#[source] reqwest::Error),
    #[error("completion answer malformed: {0}")]
    Malformed(&'static str),
}

/// A model that answers a [`CompletionRequest`] with text.
#[async_trait]
pub trait Completer: Send + Sync {
    async fn complete(&self, request: CompletionRequest<'_>) -> Result<String, CompletionError>;
}

/// The completer `config` names; `None` when completions are not configured.
pub fn completer(
    config: Option<&CompletionConfig>,
    timeouts: HttpTimeouts,
) -> Option<Arc<dyn Completer>> {
    config.map(|config| Arc::new(ChatCompletions::new(config, timeouts)) as Arc<dyn Completer>)
}

/// An OpenAI-compatible `/chat/completions` endpoint: OpenAI itself or the
/// deployment's `CLIProxyAPI` hub.
pub struct ChatCompletions {
    client: reqwest::Client,
    url: String,
    api_key: String,
    model: String,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: [ChatMessage<'a>; 2],
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: AnswerMessage,
}

#[derive(Deserialize)]
struct AnswerMessage {
    content: Option<String>,
}

impl ChatCompletions {
    #[expect(
        clippy::disallowed_methods,
        clippy::expect_used,
        reason = "sets the timeouts `Config::http.completion` holds, and fails as `Client::new` would"
    )]
    pub fn new(config: &CompletionConfig, timeouts: HttpTimeouts) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(timeouts.connect)
            .timeout(timeouts.total)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(crate::USER_AGENT)
            .build()
            .expect("the TLS backend initialises");
        Self {
            client,
            url: format!("{}/chat/completions", config.base_url),
            api_key: config.api_key.clone(),
            model: config.model.clone(),
        }
    }
}

#[async_trait]
impl Completer for ChatCompletions {
    async fn complete(&self, request: CompletionRequest<'_>) -> Result<String, CompletionError> {
        let body = ChatRequest {
            model: &self.model,
            messages: [
                ChatMessage {
                    role: "system",
                    content: request.system,
                },
                ChatMessage {
                    role: "user",
                    content: request.prompt,
                },
            ],
        };
        let response = self
            .client
            .post(&self.url)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(CompletionError::Transport)?;
        let status = response.status();
        if !status.is_success() {
            return Err(CompletionError::Upstream {
                status: status.as_u16(),
            });
        }
        let answer: ChatResponse = response.json().await.map_err(CompletionError::Transport)?;
        answer
            .choices
            .into_iter()
            .next()
            .ok_or(CompletionError::Malformed("no choices"))?
            .message
            .content
            .ok_or(CompletionError::Malformed("no content"))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::Json;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use serde_json::{Value, json};

    use super::*;

    async fn serve(router: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("http://{addr}/v1")
    }

    fn completions(base_url: String) -> ChatCompletions {
        ChatCompletions::new(
            &CompletionConfig {
                base_url,
                api_key: "key".into(),
                model: "claude-test".into(),
            },
            HttpTimeouts {
                connect: Duration::from_secs(5),
                total: Duration::from_secs(5),
            },
        )
    }

    const REQUEST: CompletionRequest<'static> = CompletionRequest {
        system: "be brief",
        prompt: "hello",
    };

    #[tokio::test]
    async fn sends_the_model_and_messages_and_returns_the_first_choice() {
        let router = axum::Router::new().route(
            "/v1/chat/completions",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer key");
                assert_eq!(body["model"], "claude-test");
                assert_eq!(body["messages"][0]["role"], "system");
                assert_eq!(body["messages"][0]["content"], "be brief");
                assert_eq!(body["messages"][1]["content"], "hello");
                Json(json!({ "choices": [{ "message": { "content": "hi" } }] }))
            }),
        );
        let answer = completions(serve(router).await)
            .complete(REQUEST)
            .await
            .unwrap();
        assert_eq!(answer, "hi");
    }

    #[tokio::test]
    async fn an_error_status_is_upstream() {
        let router = axum::Router::new().route(
            "/v1/chat/completions",
            post(|| async { StatusCode::TOO_MANY_REQUESTS }),
        );
        let error = completions(serve(router).await)
            .complete(REQUEST)
            .await
            .unwrap_err();
        assert!(matches!(error, CompletionError::Upstream { status: 429 }));
    }

    #[tokio::test]
    async fn an_answer_without_choices_is_malformed() {
        let router = axum::Router::new().route(
            "/v1/chat/completions",
            post(|| async { Json(json!({ "choices": [] })) }),
        );
        let error = completions(serve(router).await)
            .complete(REQUEST)
            .await
            .unwrap_err();
        assert!(matches!(error, CompletionError::Malformed(_)));
    }
}
