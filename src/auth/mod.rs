//! Who is calling. Tokens are signed JWTs, so checking one touches no database.

pub mod routes;

use axum::{
    extract::FromRequestParts,
    http::{header, request::Parts},
};
use chrono::Utc;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    error::{ApiError, ApiResult},
    state::AppState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type, ToSchema)]
#[serde(rename_all = "lowercase")]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum Role {
    Customer,
    Restaurant,
    Rider,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Customer => "customer",
            Self::Restaurant => "restaurant",
            Self::Rider => "rider",
            Self::Admin => "admin",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Claims {
    sub: Uuid,
    role: Role,
    iat: i64,
    exp: i64,
}

/// Signs and checks tokens.
#[derive(Clone)]
pub struct Tokens {
    encoding: EncodingKey,
    decoding: DecodingKey,
}

const TOKEN_LIFETIME_SECS: i64 = 7 * 24 * 3600;

impl Tokens {
    pub fn new(secret: &str) -> anyhow::Result<Self> {
        Ok(Self {
            encoding: EncodingKey::from_secret(secret.as_bytes())?,
            decoding: DecodingKey::from_secret(secret.as_bytes())?,
        })
    }

    pub fn issue(&self, id: Uuid, role: Role) -> ApiResult<String> {
        let now = Utc::now().timestamp();
        let claims = Claims { sub: id, role, iat: now, exp: now + TOKEN_LIFETIME_SECS };
        jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &self.encoding)
            .map_err(|e| anyhow::Error::new(e).context("signing a token").into())
    }

    pub fn verify(&self, token: &str) -> ApiResult<User> {
        // Only HS256: a token can't pick its own algorithm, such as `none`.
        let validation = Validation::new(Algorithm::HS256);
        jsonwebtoken::decode::<Claims>(token, &self.decoding, &validation)
            .map(|token| User { id: token.claims.sub, role: token.claims.role })
            .map_err(|_| ApiError::unauthorized("The token is invalid or has expired"))
    }
}

/// The caller, from `Authorization: Bearer <token>`. As a handler argument, it refuses anyone
/// without a valid token.
#[derive(Clone, Copy, Debug)]
pub struct User {
    pub id: Uuid,
    pub role: Role,
}

impl User {
    pub fn require(self, role: Role) -> ApiResult<()> {
        if self.role == role {
            return Ok(());
        }
        Err(ApiError::forbidden(format!("Only a {} can do this", role.as_str())))
    }

    /// Riders act for themselves only.
    pub fn require_rider(self, id: Uuid) -> ApiResult<()> {
        self.require(Role::Rider)?;
        if self.id != id {
            return Err(ApiError::forbidden("This is another rider"));
        }
        Ok(())
    }
}

pub fn bearer(parts: &Parts) -> Option<&str> {
    let value = parts.headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

impl FromRequestParts<AppState> for User {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let token = bearer(parts)
            .ok_or_else(|| ApiError::unauthorized("Send a token as `Authorization: Bearer <token>`"))?;
        state.tokens.verify(token)
    }
}

/// Like [`User`], but also takes the token as `?token=`: a browser's `EventSource` can't send
/// headers. Only for streams.
pub struct StreamUser(pub User);

impl FromRequestParts<AppState> for StreamUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let query = parts.uri.query().unwrap_or_default().split('&');
        let from_query = query
            .filter_map(|pair| pair.split_once('='))
            .find(|(name, _)| matches!(*name, "token" | "access_token"))
            .map(|(_, token)| token);
        match bearer(parts).or(from_query) {
            Some(token) => state.tokens.verify(token).map(Self),
            None => Err(ApiError::unauthorized(
                "Send a token as `Authorization: Bearer <token>` or `?token=<token>`",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_names_its_owner_and_only_its_signer_can_make_it() {
        let (ours, theirs) = (Tokens::new(&"a".repeat(32)).unwrap(), Tokens::new(&"b".repeat(32)).unwrap());
        let id = Uuid::now_v7();
        let token = ours.issue(id, Role::Rider).unwrap();
        let user = ours.verify(&token).unwrap();
        assert_eq!((user.id, user.role), (id, Role::Rider));
        assert!(theirs.verify(&token).is_err());
    }

    #[test]
    fn an_unsigned_token_is_refused() {
        // {"alg":"none"} with an admin's claims and no signature.
        let forged = "eyJhbGciOiJub25lIn0.eyJzdWIiOiIwMTk5ZjBjMi03YTVlLTdjMTEtOWE1MS0zZjFmMGMwYTdiNTIiLCJyb2xlIjoiYWRtaW4iLCJpYXQiOjAsImV4cCI6OTk5OTk5OTk5OX0.";
        assert!(Tokens::new(&"a".repeat(32)).unwrap().verify(forged).is_err());
    }
}
