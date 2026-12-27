//! Sign up and log in.

use argon2::{
    Argon2,
    password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash},
};
use axum::{Json, extract::State, http::StatusCode};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{Role, User};
use crate::{
    error::{ApiError, ApiResult, ErrorBody},
    geo::{DEFAULT_CENTER, Point},
    input::{self, JsonBody},
    state::AppState,
};

/// A new account.
#[derive(ToSchema)]
#[allow(dead_code)] // Documents the body, which `register` reads field by field.
pub struct RegisterRequest {
    #[schema(example = "Asha")]
    name: String,
    #[schema(example = "asha@example.com")]
    email: String,
    /// At least 8 characters.
    #[schema(example = "correct horse battery")]
    password: String,
    /// `customer`, `restaurant` or `rider`. Admins can't sign up.
    role: Role,
    /// Where a restaurant is, or a customer usually orders to.
    #[schema(example = 12.9716)]
    lat: Option<f64>,
    #[schema(example = 77.5946)]
    lng: Option<f64>,
    /// Riders: how many orders they can carry at once. 2 if left out.
    #[schema(example = 2, minimum = 1, maximum = 10)]
    capacity: Option<i64>,
    /// Restaurants: how long food usually takes. 15 if left out.
    #[schema(example = 15, minimum = 1, maximum = 120)]
    prep_minutes: Option<i64>,
}

#[derive(ToSchema)]
#[allow(dead_code)]
pub struct LoginRequest {
    #[schema(example = "asha@example.com")]
    email: String,
    #[schema(example = "correct horse battery")]
    password: String,
}

#[derive(Serialize, ToSchema)]
pub struct Session {
    /// Send as `Authorization: Bearer <token>`. Lasts 7 days.
    pub token: String,
    pub user: Profile,
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Profile {
    pub id: Uuid,
    pub role: Role,
    pub name: String,
    pub email: Option<String>,
    /// Riders only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<i16>,
}

/// Sign up
#[utoipa::path(post, path = "/api/auth/register", tag = "Auth", request_body = RegisterRequest,
    responses(
        (status = 201, body = Session),
        (status = 409, description = "The email is taken", body = ErrorBody),
        (status = 422, description = "A field is wrong", body = ErrorBody)))]
pub async fn register(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<(StatusCode, Json<Session>)> {
    let name = input::required_text(&body, &["name"], 100)?;
    let email = email(&body)?;
    let password = password(&body)?;
    if password.len() < 8 {
        return Err(ApiError::invalid("password", "password must be at least 8 characters"));
    }
    let role = match input::required_text(&body, &["role"], 20)?.to_ascii_lowercase().as_str() {
        "customer" => Role::Customer,
        "restaurant" => Role::Restaurant,
        "rider" => Role::Rider,
        _ => return Err(ApiError::invalid("role", "role must be customer, restaurant or rider")),
    };
    let at = input::point(&body)?;
    if role == Role::Restaurant && at.is_none() {
        return Err(ApiError::invalid("lat", "A restaurant needs lat and lng"));
    }
    let capacity = input::integer(&body, &["capacity"], 1..=10)?.unwrap_or(2) as i16;
    let prep = input::integer(&body, &["prep_minutes", "prepMinutes"], 1..=120)?.unwrap_or(15) as i16;

    let hash = hash_password(password.to_owned()).await?;
    let id = Uuid::now_v7();
    let mut tx = state.db.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO users (id, role, name, email, password_hash, lat, lng, capacity, prep_minutes)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (email) DO NOTHING",
    )
    .bind(id)
    .bind(role)
    .bind(name)
    .bind(&email)
    .bind(hash)
    .bind(at.map(|at| at.lat))
    .bind(at.map(|at| at.lng))
    .bind((role == Role::Rider).then_some(capacity))
    .bind((role == Role::Restaurant).then_some(prep))
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(ApiError::conflict("email_taken", "This email already has an account"));
    }
    if role == Role::Rider {
        add_slots(&mut tx, &[id], capacity).await?;
    }
    tx.commit().await?;

    let user = Profile {
        id,
        role,
        name: name.to_owned(),
        email: Some(email),
        capacity: (role == Role::Rider).then_some(capacity),
    };
    Ok((StatusCode::CREATED, Json(Session { token: state.tokens.issue(id, role)?, user })))
}

/// Log in
#[utoipa::path(post, path = "/api/auth/login", tag = "Auth", request_body = LoginRequest,
    responses(
        (status = 200, body = Session),
        (status = 401, description = "Wrong email or password", body = ErrorBody),
        (status = 429, description = "Too many attempts", body = ErrorBody)))]
pub async fn login(State(state): State<AppState>, JsonBody(body): JsonBody) -> ApiResult<Json<Session>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        #[sqlx(flatten)]
        user: Profile,
        password_hash: Option<String>,
    }
    let email = email(&body)?;
    let password = password(&body)?.to_owned();
    let row: Option<Row> =
        sqlx::query_as("SELECT id, role, name, email, capacity, password_hash FROM users WHERE email = $1")
            .bind(&email)
            .fetch_optional(&state.db)
            .await?;

    // An unknown email costs as much time as a wrong password, so timing doesn't tell them apart.
    let (user, hash) = match row {
        Some(Row { user, password_hash: Some(hash) }) => (Some(user), hash),
        _ => (None, hash_password("nobody".to_owned()).await?),
    };
    let matches = tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash)
            .is_ok_and(|hash| Argon2::default().verify_password(password.as_bytes(), &hash).is_ok())
    })
    .await
    .map_err(anyhow::Error::from)?;
    match user {
        Some(user) if matches => Ok(Json(Session { token: state.tokens.issue(user.id, user.role)?, user })),
        _ => Err(ApiError::unauthorized("Wrong email or password")),
    }
}

/// Who am I
#[utoipa::path(get, path = "/api/auth/me", tag = "Auth", security(("token" = [])),
    responses((status = 200, body = Profile), (status = 401, body = ErrorBody)))]
pub async fn me(State(state): State<AppState>, user: User) -> ApiResult<Json<Profile>> {
    sqlx::query_as("SELECT id, role, name, email, capacity FROM users WHERE id = $1")
        .bind(user.id)
        .fetch_optional(&state.db)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::unauthorized("This account no longer exists"))
}

fn email(body: &serde_json::Value) -> ApiResult<String> {
    let email = input::required_text(body, &["email"], 254)?.to_ascii_lowercase();
    let valid = email
        .split_once('@')
        .is_some_and(|(user, host)| !user.is_empty() && host.contains('.') && !email.contains(' '));
    if !valid {
        return Err(ApiError::invalid("email", "email isn't an email address"));
    }
    Ok(email)
}

/// Not trimmed: spaces in a password count.
fn password(body: &serde_json::Value) -> ApiResult<&str> {
    match body.get("password").and_then(|value| value.as_str()) {
        Some(password) if !password.is_empty() && password.len() <= 200 => Ok(password),
        _ => Err(ApiError::invalid("password", "password is required, at most 200 characters")),
    }
}

/// Slow on purpose, so off the async threads.
async fn hash_password(password: String) -> ApiResult<String> {
    let hash = tokio::task::spawn_blocking(move || {
        Argon2::default().hash_password(password.as_bytes()).map(|hash| hash.to_string())
    })
    .await
    .map_err(anyhow::Error::from)?;
    hash.map_err(|e| anyhow::anyhow!("hashing a password: {e}").into())
}

/// Gives each rider `capacity` empty slots.
pub async fn add_slots(tx: &mut sqlx::PgConnection, riders: &[Uuid], capacity: i16) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO rider_slots (rider_id, slot)
         SELECT rider, slot FROM unnest($1::uuid[]) rider, generate_series(1, $2::int) slot",
    )
    .bind(riders)
    .bind(i32::from(capacity))
    .execute(tx)
    .await?;
    Ok(())
}

/// Creates the admin named in the settings, or updates their password.
pub async fn ensure_admin(state: &AppState) -> anyhow::Result<()> {
    let Some((email, password)) = state.config.admin.clone() else { return Ok(()) };
    let hash = hash_password(password).await?;
    sqlx::query(
        "INSERT INTO users (id, role, name, email, password_hash) VALUES ($1, 'admin', 'Admin', $2, $3)
         ON CONFLICT (email) DO UPDATE SET password_hash = excluded.password_hash
         WHERE users.role = 'admin'",
    )
    .bind(Uuid::now_v7())
    .bind(email.to_ascii_lowercase())
    .bind(hash)
    .execute(&state.db)
    .await?;
    Ok(())
}

/// Where an actor is, or the middle of town.
pub fn home(lat: Option<f64>, lng: Option<f64>) -> Point {
    lat.zip(lng).and_then(|(lat, lng)| Point::new(lat, lng)).unwrap_or(DEFAULT_CENTER)
}
