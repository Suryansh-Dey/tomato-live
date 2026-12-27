//! "Where is my order?" and "why is it late?"
//!
//! A model looks the order up with tools and words the answer, which is checked against what the
//! tools returned before it is sent. If no answer passes, the caller is told so.

pub mod agent;
pub mod delay;
pub mod facts;
pub mod llm;

use axum::{Json, extract::State, http::StatusCode};
use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    auth::User,
    error::{ApiError, ApiResult, ErrorBody},
    input::{self, JsonBody},
    orders::status::Status,
    state::AppState,
};
use delay::Delay;
use facts::Facts;

#[derive(ToSchema)]
#[allow(dead_code)] // Documents the body.
pub struct Question {
    #[schema(example = "Why is my order late?")]
    question: String,
    /// Your latest unfinished order if left out.
    order_id: Option<Uuid>,
}

#[derive(Serialize, ToSchema)]
pub struct SupportAnswer {
    #[schema(
        example = "The food is ready and a rider is on the way to the restaurant. It should reach you in 14 minutes, by 8:05 pm."
    )]
    pub answer: String,
    /// The fields below are read from the database, never from the model.
    pub order_id: Option<Uuid>,
    pub status: Option<Status>,
    pub eta_minutes: Option<i64>,
    pub delay: Option<Delay>,
    /// What was looked up to answer.
    pub tool_calls: Vec<ToolUse>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ToolUse {
    #[schema(example = "explain_delay")]
    pub name: String,
    #[schema(value_type = Object)]
    pub arguments: Value,
    #[schema(value_type = Object)]
    pub result: Value,
}

/// Ask about an order
///
/// "Where is my order?", "why is it late?", in any language. The answer is made from look-ups that
/// run as you, and is checked against them before it is sent.
#[utoipa::path(post, path = "/api/support/ask", tag = "Support", security(("token" = [])), request_body = Question,
    responses(
        (status = 200, body = SupportAnswer),
        (status = 403, description = "Not your order", body = ErrorBody),
        (status = 404, description = "No such order", body = ErrorBody),
        (status = 422, body = ErrorBody),
        (status = 429, body = ErrorBody),
        (status = 503, description = "No answer that matches the facts", body = ErrorBody)))]
pub async fn ask(
    State(state): State<AppState>,
    user: User,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<SupportAnswer>> {
    let question =
        input::required_text(&body, &["question", "message", "query", "text", "prompt", "q"], 1_000)?;
    let named = match input::text(&body, &["order_id", "orderId"])? {
        Some(id) => Some(Uuid::parse_str(id).map_err(|_| ApiError::not_found("order"))?),
        None => question
            .split(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
            .find_map(|word| (word.len() == 36).then(|| Uuid::parse_str(word).ok()).flatten()),
    };
    if let Some(id) = named {
        // An order that isn't theirs is refused here, before any model hears of it.
        crate::orders::load(&state, id).await?.require_part(user)?;
    }

    let llm = state.llm.as_ref().ok_or_else(|| unavailable("no model is set up"))?;
    let mut tool_calls = vec![];
    let asked = agent::run(&state, llm, user, question, named, &mut tool_calls);
    let answer = tokio::time::timeout(state.config.support_timeout, asked)
        .await
        .map_err(|_| unavailable("the model took too long"))?
        .map_err(|error| unavailable(&format!("{error:#}")))?;
    let facts = match answer.order_id {
        Some(id) => Some(Facts::load(&state, user, id).await?),
        None => None,
    };
    Ok(Json(SupportAnswer {
        answer: answer.text,
        order_id: facts.as_ref().map(|facts| facts.live.order.id),
        status: facts.as_ref().map(|facts| facts.live.order.status),
        eta_minutes: facts.as_ref().and_then(Facts::eta_minutes),
        delay: facts.map(|facts| facts.delay),
        tool_calls,
    }))
}

/// No answer is better than one nobody checked.
fn unavailable(why: &str) -> ApiError {
    tracing::warn!(why, "couldn't answer a support question");
    let message = "Support can't answer right now. Try again in a moment, or read the order itself";
    let mut error = ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "support_unavailable", message);
    error.retry_after = Some(5);
    error
}
