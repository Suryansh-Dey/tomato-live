//! The router, and what every request passes through on its way in.

use std::{net::SocketAddr, time::Duration};

use axum::{
    Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderName, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use tower_http::{catch_panic::CatchPanicLayer, compression::CompressionLayer, cors::CorsLayer};
use tracing::Instrument;
use utoipa::{
    Modify, OpenApi,
    openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme},
};
use utoipa_axum::{router::OpenApiRouter, routes};
use utoipa_swagger_ui::SwaggerUi;
use uuid::Uuid;

use crate::{
    auth, dispatch, error::ApiError, eval, ops, orders, payments, riders, state::AppState, support, tracking,
};

const REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
/// Sent by our CDN on every request it forwards.
const ORIGIN_SECRET: HeaderName = HeaderName::from_static("x-origin-secret");
const MAX_BODY: usize = 256 * 1024;
/// Until the response starts. A stream may go on for as long as its order does.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);

tokio::task_local! {
    static CURRENT_REQUEST: String;
}

/// The id of the request being answered, for error bodies.
pub fn current_request_id() -> Option<String> {
    CURRENT_REQUEST.try_with(Clone::clone).ok()
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Tomato Live",
        version = "1.0.0",
        description = "Order dispatch and live tracking for food delivery.\n\n\
            **Try it here:** call `POST /api/eval/actors` to get riders, restaurants and customers with \
            tokens, press *Authorize* and paste one.\n\n\
            Every error has the same shape: `{\"error\": {\"code\", \"message\", \"details\"}, \"request_id\"}`. \
            Match on `code`; `message` is for people."
    ),
    modifiers(&BearerToken),
    tags(
        (name = "Orders", description = "Placing an order and moving it through its states"),
        (name = "Tracking", description = "The live stream"),
        (name = "Riders", description = "Locations and offers"),
        (name = "Payments", description = "The provider's webhook"),
        (name = "Dispatch", description = "Why a rider was chosen"),
        (name = "Support", description = "Answers about orders, from their real state"),
        (name = "Ops", description = "Delays, surge, and the audit"),
        (name = "Auth", description = "Accounts and tokens"),
        (name = "Eval", description = "Test hooks, on only with `ENABLE_EVAL_HOOKS`")
    )
)]
struct ApiDoc;

struct BearerToken;

impl Modify for BearerToken {
    fn modify(&self, api: &mut utoipa::openapi::OpenApi) {
        let scheme = HttpBuilder::new().scheme(HttpAuthScheme::Bearer).bearer_format("JWT").build();
        let components = api.components.get_or_insert_default();
        components.add_security_scheme("token", SecurityScheme::Http(scheme));
    }
}

pub fn router(state: AppState) -> Router {
    let (api, openapi) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(orders::routes::place, orders::routes::list))
        .routes(routes!(orders::routes::read))
        .routes(routes!(orders::routes::set_status))
        .routes(routes!(orders::routes::history))
        .routes(routes!(tracking::routes::track))
        .routes(routes!(dispatch::routes::explain))
        .routes(routes!(riders::routes::read))
        .routes(routes!(riders::routes::ping))
        .routes(routes!(riders::routes::list_offers))
        .routes(routes!(riders::routes::accept))
        .routes(routes!(riders::routes::decline))
        .routes(routes!(payments::webhook))
        .routes(routes!(support::ask))
        .routes(routes!(ops::delays))
        .routes(routes!(ops::audit))
        .routes(routes!(ops::surge))
        .routes(routes!(ops::stats))
        .routes(routes!(auth::routes::register))
        .routes(routes!(auth::routes::login))
        .routes(routes!(auth::routes::me))
        .routes(routes!(eval::actors))
        .split_for_parts();

    api.merge(SwaggerUi::new("/docs").url("/openapi.json", openapi))
        .route("/", get(|| async { Html(include_str!("../web/index.html")) }))
        .route("/fonts/{name}", get(font))
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready))
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "not_found", "No such endpoint") })
        .method_not_allowed_fallback(|| async {
            let message = "This endpoint doesn't take that method";
            ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", message)
        })
        // The last layer added is the first to see a request.
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn_with_state(state.clone(), crate::limits::enforce))
        .layer(middleware::from_fn(time_out))
        .layer(CatchPanicLayer::custom(|_| {
            ApiError::from(anyhow::anyhow!("a handler panicked")).into_response()
        }))
        .layer(CompressionLayer::new())
        .layer(middleware::from_fn_with_state(state.clone(), only_through_cdn))
        .layer(CorsLayer::permissive().expose_headers([
            REQUEST_ID,
            header::RETRY_AFTER,
            HeaderName::from_static("idempotency-replayed"),
        ]))
        .layer(middleware::from_fn(identify))
        .with_state(state)
}

/// The page's fonts, built in so that it needs nothing from anywhere else.
async fn font(Path(name): Path<String>) -> Result<impl IntoResponse, ApiError> {
    let font: &[u8] = match name.as_str() {
        "fraunces-latin-400-normal.woff2" => include_bytes!("../web/fonts/fraunces-latin-400-normal.woff2"),
        "fraunces-latin-400-italic.woff2" => include_bytes!("../web/fonts/fraunces-latin-400-italic.woff2"),
        "inter-latin-400-normal.woff2" => include_bytes!("../web/fonts/inter-latin-400-normal.woff2"),
        "inter-latin-600-normal.woff2" => include_bytes!("../web/fonts/inter-latin-600-normal.woff2"),
        _ => return Err(ApiError::not_found("font")),
    };
    let headers = [
        (header::CONTENT_TYPE, "font/woff2"),
        (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
    ];
    Ok((headers, font))
}

/// Serves until told to stop, then lets open requests finish.
pub async fn serve(state: AppState, listener: tokio::net::TcpListener) -> std::io::Result<()> {
    let service = router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, service).with_graceful_shutdown(async move { state.stopping().await }).await
}

/// Whether this server can do its job: a load balancer sends it traffic only while it can.
async fn ready(State(state): State<AppState>) -> Result<&'static str, ApiError> {
    let ready = async {
        sqlx::query("SELECT 1").execute(&state.db).await?;
        redis::cmd("PING").query_async::<()>(&mut state.redis.clone()).await?;
        Ok::<_, ApiError>("ready")
    };
    let unready = || ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "not_ready", "A database is unreachable");
    tokio::time::timeout(Duration::from_secs(3), ready).await.map_err(|_| unready())?.map_err(|_| unready())
}

/// Names the request, and logs how it went.
async fn identify(request: Request, next: Next) -> Response {
    let theirs = request.headers().get(&REQUEST_ID).and_then(|id| id.to_str().ok());
    let id = theirs
        .filter(|id| {
            (8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .map_or_else(|| Uuid::now_v7().to_string(), str::to_owned);
    // Never the query: a stream's token can be in it.
    let (method, path) = (request.method().clone(), request.uri().path().to_owned());
    let span = tracing::info_span!("request", %id);
    let started = std::time::Instant::now();

    let answer = async {
        let response = next.run(request).await;
        let (status, ms) = (response.status().as_u16(), started.elapsed().as_millis() as u64);
        // Pings and polls would drown everything else.
        if status < 400 && (path.ends_with("/location") || method == "GET") {
            tracing::debug!(%method, path, status, ms);
        } else {
            tracing::info!(%method, path, status, ms);
        }
        response
    };
    let mut response = CURRENT_REQUEST.scope(id.clone(), answer.instrument(span)).await;
    if let Ok(value) = HeaderValue::from_str(&id) {
        response.headers_mut().insert(REQUEST_ID, value);
    }
    response
}

/// With an origin secret set, only our CDN may call. Then the address it reports for a client
/// can be believed, as nobody can reach us around it and claim another.
async fn only_through_cdn(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if let Some(secret) = &state.config.origin_secret
        && request.uri().path() != "/healthz"
        && request.headers().get(&ORIGIN_SECRET).is_none_or(|sent| sent.as_bytes() != secret.as_bytes())
    {
        return ApiError::forbidden("Use the public address").into_response();
    }
    next.run(request).await
}

async fn time_out(request: Request, next: Next) -> Response {
    // Dropping a handler also drops its transaction, which undoes what it had done so far.
    tokio::time::timeout(REQUEST_TIMEOUT, next.run(request)).await.unwrap_or_else(|_| {
        ApiError::new(StatusCode::GATEWAY_TIMEOUT, "timeout", "This took too long. Try again").into_response()
    })
}
