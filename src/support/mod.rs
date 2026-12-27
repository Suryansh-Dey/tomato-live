//! "Where is my order?" and "why is it late?"
//!
//! The facts come from the database, the reason for a delay from rules, and only the wording from
//! a model. Without the model the same facts go into a plain sentence, so an answer always comes
//! and is always true.

pub mod agent;
pub mod delay;
pub mod facts;
pub mod llm;

use axum::{Json, extract::State};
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
use facts::{Facts, clock, meaning};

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
    /// `llm`, or `rules` if no model was available or its answer didn't match the facts.
    #[schema(example = "llm")]
    pub source: &'static str,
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
        (status = 429, body = ErrorBody)))]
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

    let mut tool_calls = vec![];
    if let Some(llm) = &state.llm {
        let asked = agent::run(&state, llm, user, question, named, &mut tool_calls);
        let answer = match tokio::time::timeout(state.config.support_timeout, asked).await {
            Ok(answer) => answer,
            Err(_) => Err(anyhow::anyhow!("the model took too long")),
        };
        match answer {
            Ok(answer) => {
                let facts = match answer.order_id {
                    Some(id) => Some(Facts::load(&state, user, id).await?),
                    None => None,
                };
                return Ok(Json(respond(answer.text, facts.as_ref(), "llm", tool_calls)));
            }
            Err(error) => {
                tracing::warn!(error = format!("{error:#}"), "answering a support question by rules")
            }
        }
    }

    let id = match named {
        Some(id) => Some(id),
        None => facts::mine(&state, user).await?.first().map(|order| order.order_id),
    };
    let Some(id) = id else {
        let answer = "I couldn't find any orders on your account.".to_owned();
        return Ok(Json(respond(answer, None, "rules", tool_calls)));
    };
    let facts = Facts::load(&state, user, id).await?;
    let arguments = serde_json::json!({ "order_id": id });
    tool_calls = vec![
        ToolUse { name: "get_order_status".to_owned(), arguments: arguments.clone(), result: facts.status() },
        ToolUse { name: "explain_delay".to_owned(), arguments, result: facts.why() },
    ];
    Ok(Json(respond(by_rules(&facts), Some(&facts), "rules", tool_calls)))
}

fn respond(
    answer: String,
    facts: Option<&Facts>,
    source: &'static str,
    tool_calls: Vec<ToolUse>,
) -> SupportAnswer {
    SupportAnswer {
        answer,
        order_id: facts.map(|facts| facts.live.order.id),
        status: facts.map(|facts| facts.live.order.status),
        eta_minutes: facts.and_then(Facts::eta_minutes),
        delay: facts.map(|facts| facts.delay.clone()),
        source,
        tool_calls,
    }
}

/// The facts in plain sentences.
fn by_rules(facts: &Facts) -> String {
    let (order, delay) = (&facts.live.order, &facts.delay);
    match (order.status, order.delivered_at) {
        (Status::Delivered, Some(at)) if delay.late => {
            return format!(
                "Your order was delivered at {}, {} minutes late. {}.",
                clock(at),
                delay.minutes_late,
                past(delay.reason)
            );
        }
        (Status::Delivered, Some(at)) => return format!("Your order was delivered at {}.", clock(at)),
        (Status::Cancelled, _) => {
            let refund =
                if order.payment_status == "REFUND_DUE" { " Your payment will be refunded." } else { "" };
            return format!("Your order was cancelled, so it isn't coming.{refund}");
        }
        _ => {}
    }
    let mut answer = format!("{}.", meaning(order));
    if let Some(eta) = facts.live.eta() {
        answer += &format!(" It should reach you in about {} minutes, by {}.", eta.minutes, clock(eta.at));
    }
    if delay.late {
        answer +=
            &format!(" That is {} minutes later than promised. {}.", delay.minutes_late, delay.explanation);
    } else if !matches!(delay.reason, delay::Reason::OnTime | delay::Reason::AwaitingPayment) {
        answer += &format!(" It isn't late yet. {}.", delay.explanation);
    } else if order.promised_at.is_some() {
        answer += " It's on time.";
    }
    answer
}

/// What held a delivered order up.
fn past(reason: delay::Reason) -> &'static str {
    use delay::Reason;
    match reason {
        Reason::KitchenDelay => "The restaurant took longer than usual to prepare it",
        Reason::NoRiderAvailable => "Every rider nearby was busy when the food was ready",
        Reason::RidersNotResponding => "The first riders asked didn't take it",
        Reason::RiderSlowToPickup => "The rider took longer than usual to reach the restaurant",
        Reason::BatchedRoute => "The rider was dropping off another order on the same route",
        _ => "The ride took longer than usual",
    }
}
