//! Rate limits: a budget per caller for each kind of request, shared by every server.
//!
//! GCRA in one atomic Redis call. It stores a single time per caller, the moment their budget
//! will be full again, so there are no windows to reset and no bursts at a window's edge.

use std::{net::SocketAddr, sync::LazyLock};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderName, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use redis::Script;

use crate::{auth, error::ApiError, state::AppState};

/// `burst` requests at once, then `per_second`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Budget {
    name: &'static str,
    burst: u32,
    per_second: f64,
}

/// Generous where phones and kitchens work all day, tight where a request is costly or where
/// trying many times is an attack.
fn budget(method: &Method, path: &str) -> Option<Budget> {
    let post = method == Method::POST;
    let (name, burst, per_second) = match path {
        "/api/support/ask" => ("support", 20, 0.5),
        "/api/auth/login" => ("login", 20, 0.5),
        "/api/auth/register" => ("register", 60, 1.0),
        "/api/eval/actors" => ("eval", 30, 1.0),
        "/api/orders" if post => ("orders", 400, 10.0),
        // Phones ping every 5 seconds, and catch up after a tunnel.
        _ if post && path.ends_with("/location") => ("pings", 60, 20.0),
        // Payment webhooks for the whole city come from a few addresses.
        "/api/payments/webhook" => ("webhook", 2_000, 200.0),
        _ if path.starts_with("/api/") => ("api", 600, 100.0),
        _ => return None,
    };
    Some(Budget { name, burst, per_second })
}

static GCRA: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"
        local t = redis.call('TIME')
        local now = t[1] * 1000 + math.floor(t[2] / 1000)
        local gap, burst = tonumber(ARGV[1]), tonumber(ARGV[2])
        local full_at = math.max(tonumber(redis.call('GET', KEYS[1]) or now), now)
        local ahead = full_at + gap - now
        if ahead > gap * burst then
            return {0, 0, math.ceil(ahead - gap * burst)}
        end
        redis.call('SET', KEYS[1], full_at + gap, 'PX', math.ceil(ahead) + 1000)
        return {1, math.floor((gap * burst - ahead) / gap), 0}
        ",
    )
});

pub async fn enforce(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let Some(budget) = budget(request.method(), request.uri().path()) else {
        return next.run(request).await;
    };
    let (parts, body) = request.into_parts();
    // A signed-in caller has their own budget wherever they are. Others share their address's.
    let caller = auth::bearer(&parts)
        .and_then(|token| state.tokens.verify(token).ok())
        .map(|user| user.id.to_string())
        .unwrap_or_else(|| address(&state, &parts));
    let request = Request::from_parts(parts, body);

    let checked: redis::RedisResult<(bool, u32, u64)> = GCRA
        .key(format!("{}limit:{}:{caller}", state.config.redis_prefix, budget.name))
        .arg(1000.0 / budget.per_second)
        .arg(budget.burst)
        .invoke_async(&mut state.redis.clone())
        .await;
    let (allowed, remaining, retry_ms) = checked.unwrap_or_else(|error| {
        // Better to serve without limits than not at all.
        tracing::warn!(%error, "couldn't check a rate limit");
        (true, budget.burst, 0)
    });

    let mut response = if allowed {
        next.run(request).await
    } else {
        let mut error =
            ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "Too many requests, slow down");
        error.retry_after = Some(retry_ms.div_ceil(1000).max(1));
        error.into_response()
    };
    let headers = response.headers_mut();
    headers.insert(HeaderName::from_static("ratelimit-limit"), HeaderValue::from(budget.burst));
    headers.insert(HeaderName::from_static("ratelimit-remaining"), HeaderValue::from(remaining));
    response
}

/// The caller's address. Behind our CDN, it is the last one in `X-Forwarded-For`, which the CDN
/// adds itself. Anything before that is only what the client claims.
fn address(state: &AppState, parts: &axum::http::request::Parts) -> String {
    let forwarded = parts.headers.get("x-forwarded-for").and_then(|value| value.to_str().ok());
    let from_cdn = forwarded
        .filter(|_| state.config.origin_secret.is_some())
        .and_then(|list| list.rsplit(',').next())
        .map(|address| address.trim().to_owned());
    from_cdn.unwrap_or_else(|| {
        let socket = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        socket.map_or_else(|| "unknown".to_owned(), |ConnectInfo(address)| address.ip().to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_request_has_its_budget() {
        let name = |method, path| budget(&method, path).map(|budget| budget.name);
        assert_eq!(name(Method::POST, "/api/orders"), Some("orders"));
        assert_eq!(name(Method::GET, "/api/orders"), Some("api"));
        assert_eq!(name(Method::POST, "/api/riders/x/location"), Some("pings"));
        assert_eq!(name(Method::POST, "/api/support/ask"), Some("support"));
        assert_eq!(name(Method::GET, "/docs/"), None);
    }
}
