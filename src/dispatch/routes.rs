use axum::{Json, extract::State};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    auth::{Role, User},
    error::{ApiError, ApiResult, ErrorBody},
    input::Id,
    orders,
    state::AppState,
};

#[derive(Serialize, ToSchema)]
pub struct Decisions {
    pub order_id: Uuid,
    /// One per offer, oldest first.
    pub offers: Vec<Decision>,
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Decision {
    pub offer_id: Uuid,
    pub rider_id: Uuid,
    /// `PENDING`, `ACCEPTED`, `EXPIRED`, `DECLINED` or `REVOKED`.
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub responded_at: Option<DateTime<Utc>>,
    /// Why this rider: the reason in words, the radius and surge at that moment, and the best
    /// five candidates with what each would have cost.
    #[schema(value_type = Object)]
    pub decision: Value,
}

/// Why this rider? The dispatcher's reasoning, offer by offer
///
/// For the order's restaurant and admins.
#[utoipa::path(get, path = "/api/orders/{id}/dispatch", tag = "Dispatch", security(("token" = [])),
    params(("id" = Uuid, Path)),
    responses((status = 200, body = Decisions), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)))]
pub async fn explain(State(state): State<AppState>, user: User, Id(id): Id) -> ApiResult<Json<Decisions>> {
    orders::load(&state, id).await?.require_part(user)?;
    if !matches!(user.role, Role::Restaurant | Role::Admin) {
        return Err(ApiError::forbidden("Only the restaurant and admins can see this"));
    }
    let offers = sqlx::query_as(
        "SELECT id AS offer_id, rider_id, status, created_at, expires_at, responded_at, decision
         FROM offers WHERE order_id = $1 ORDER BY created_at",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(Decisions { order_id: id, offers }))
}
