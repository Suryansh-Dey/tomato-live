//! Test hooks for the evaluators' simulator. Off unless `ENABLE_EVAL_HOOKS` is set.

use axum::{Json, extract::State};
use rand::random_range;
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    auth::{Role, routes::add_slots},
    error::{ApiError, ApiResult, ErrorBody},
    geo::{DEFAULT_CENTER, Point},
    input::{self, JsonBody},
    state::AppState,
};

#[derive(ToSchema)]
#[allow(dead_code)] // Documents the body.
pub struct ActorsRequest {
    #[schema(example = 10)]
    riders: i64,
    #[schema(example = 1)]
    restaurants: i64,
    #[schema(example = 5)]
    customers: i64,
    /// The middle of the neighbourhood. The first restaurant is exactly here.
    near: Point,
    /// Orders a rider can carry at once.
    #[schema(example = 2)]
    rider_capacity: i64,
}

#[derive(Serialize, ToSchema)]
pub struct Actors {
    pub riders: Vec<RiderActor>,
    pub restaurants: Vec<Actor>,
    pub customers: Vec<Actor>,
}

#[derive(Serialize, ToSchema)]
pub struct RiderActor {
    pub id: Uuid,
    pub token: String,
    pub capacity: i16,
}

#[derive(Serialize, ToSchema)]
pub struct Actor {
    pub id: Uuid,
    pub token: String,
}

/// Create test riders, restaurants and customers
///
/// Each call makes a fleet of its own. Its orders go to its own riders first, so two test runs
/// at the same time don't take each other's riders.
#[utoipa::path(post, path = "/api/eval/actors", tag = "Eval", request_body = ActorsRequest,
    responses(
        (status = 200, body = Actors),
        (status = 404, description = "The hooks are off", body = ErrorBody),
        (status = 422, body = ErrorBody)))]
pub async fn actors(State(state): State<AppState>, JsonBody(body): JsonBody) -> ApiResult<Json<Actors>> {
    if !state.config.eval_hooks {
        return Err(ApiError::new(axum::http::StatusCode::NOT_FOUND, "not_found", "No such endpoint"));
    }
    let count = |name: &str| input::integer(&body, &[name], 0..=2_000).map(Option::unwrap_or_default);
    let (riders, restaurants, customers) = (count("riders")?, count("restaurants")?, count("customers")?);
    let capacity = input::integer(&body, &["rider_capacity", "capacity"], 1..=10)?.unwrap_or(2) as i16;
    let near = match input::field(&body, &["near"]) {
        Some(near) => {
            input::point(near)?.ok_or_else(|| ApiError::invalid("near", "near needs lat and lng"))?
        }
        None => DEFAULT_CENTER,
    };

    let fleet = Uuid::now_v7();
    let riders = place(riders, near, 1_500.0);
    // The first exactly at `near`, the rest next door, so "nearest to `near`" means the same for
    // all of them.
    let mut kitchens = place(restaurants, near, 15.0);
    if let Some(first) = kitchens.first_mut() {
        first.1 = near;
    }
    let customers = place(customers, near, 2_500.0);

    let mut tx = state.db.begin().await?;
    for (role, actors) in
        [(Role::Rider, &riders), (Role::Restaurant, &kitchens), (Role::Customer, &customers)]
    {
        let (ids, points): (Vec<Uuid>, Vec<Point>) = actors.iter().copied().unzip();
        sqlx::query(
            "INSERT INTO users (id, role, name, lat, lng, fleet_id, capacity, prep_minutes)
             SELECT id, $4, 'Test ' || $4, lat, lng, $5,
                    CASE WHEN $4 = 'rider' THEN $6::smallint END,
                    CASE WHEN $4 = 'restaurant' THEN 15::smallint END
             FROM unnest($1::uuid[], $2::float8[], $3::float8[]) AS actor (id, lat, lng)",
        )
        .bind(ids)
        .bind(points.iter().map(|at| at.lat).collect::<Vec<_>>())
        .bind(points.iter().map(|at| at.lng).collect::<Vec<_>>())
        .bind(role)
        .bind(fleet)
        .bind(capacity)
        .execute(&mut *tx)
        .await?;
    }
    let rider_ids: Vec<Uuid> = riders.iter().map(|(id, _)| *id).collect();
    add_slots(&mut tx, &rider_ids, capacity).await?;
    tx.commit().await?;
    // On shift from the start, though anyone who has really pinged is asked first.
    state.locations.place(&riders).await?;

    let sign = |actors: &[(Uuid, Point)], role| {
        let sign = |(id, _): &(Uuid, Point)| Ok(Actor { id: *id, token: state.tokens.issue(*id, role)? });
        actors.iter().map(sign).collect::<ApiResult<Vec<Actor>>>()
    };
    Ok(Json(Actors {
        riders: sign(&riders, Role::Rider)?
            .into_iter()
            .map(|Actor { id, token }| RiderActor { id, token, capacity })
            .collect(),
        restaurants: sign(&kitchens, Role::Restaurant)?,
        customers: sign(&customers, Role::Customer)?,
    }))
}

/// `count` new ids, scattered up to `spread_m` from `center` each way.
fn place(count: i64, center: Point, spread_m: f64) -> Vec<(Uuid, Point)> {
    let jitter = || random_range(-spread_m..=spread_m);
    (0..count).map(|_| (Uuid::now_v7(), center.offset(jitter(), jitter()))).collect()
}
