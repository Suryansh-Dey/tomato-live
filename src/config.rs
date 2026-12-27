//! Settings, all from environment variables.

use std::{env, str::FromStr, time::Duration};

use anyhow::{Context, bail};

#[derive(Clone, Debug)]
pub struct Config {
    pub port: u16,
    pub database_url: String,
    pub redis_url: String,
    /// Put before every Redis key, so tests can share a server.
    pub redis_prefix: String,
    pub jwt_secret: String,
    pub webhook_secret: String,
    /// How far a webhook's timestamp may be from now. Older ones are replays.
    pub webhook_tolerance: Duration,
    /// Turns on `POST /api/eval/actors`.
    pub eval_hooks: bool,
    pub admin: Option<(String, String)>,

    /// How long a rider has to accept an offer.
    pub offer_ttl: Duration,
    /// A rider silent for this long is offline.
    pub rider_timeout: Duration,
    pub dispatch_workers: usize,
    /// How far a rider may be from the restaurant, before the radius widens.
    pub radius_m: f64,
    pub max_radius_m: f64,

    /// Without it, support answers `503`.
    pub openrouter_key: Option<String>,
    pub openrouter_url: String,
    pub support_model: String,
    /// The longest a support answer may take.
    pub support_timeout: Duration,

    /// A header only our CDN sends. When set, requests without it are refused.
    pub origin_secret: Option<String>,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let jwt_secret: String = required("JWT_SECRET")?;
        if jwt_secret.len() < 32 {
            bail!("JWT_SECRET must be at least 32 characters");
        }
        Ok(Self {
            port: or("PORT", 8080)?,
            database_url: required("DATABASE_URL")?,
            redis_url: required("REDIS_URL")?,
            redis_prefix: or("REDIS_PREFIX", "tomato:".to_owned())?,
            jwt_secret,
            webhook_secret: required("WEBHOOK_SECRET")?,
            webhook_tolerance: seconds("WEBHOOK_TOLERANCE_SECS", 300)?,
            eval_hooks: or("ENABLE_EVAL_HOOKS", false)?,
            admin: optional("ADMIN_EMAIL").zip(optional("ADMIN_PASSWORD")),
            offer_ttl: seconds("OFFER_TTL_SECS", 30)?,
            rider_timeout: seconds("RIDER_TIMEOUT_SECS", 60)?,
            dispatch_workers: or("DISPATCH_WORKERS", 8)?,
            radius_m: or("DISPATCH_RADIUS_M", 6_000.0)?,
            max_radius_m: or("DISPATCH_MAX_RADIUS_M", 12_000.0)?,
            openrouter_key: optional("OPENROUTER_API_KEY"),
            openrouter_url: or("OPENROUTER_URL", "https://openrouter.ai/api/v1".to_owned())?,
            support_model: or("SUPPORT_MODEL", "deepseek/deepseek-v4.1-flash-1214".to_owned())?,
            support_timeout: seconds("SUPPORT_TIMEOUT_SECS", 20)?,
            origin_secret: optional("ORIGIN_SECRET"),
        })
    }
}

/// An empty variable counts as unset, as compose files pass unset ones on as empty.
fn optional(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn required(name: &str) -> anyhow::Result<String> {
    optional(name).with_context(|| format!("{name} is not set"))
}

fn or<T: FromStr>(name: &str, default: T) -> anyhow::Result<T> {
    match optional(name) {
        None => Ok(default),
        Some(value) => match value.parse() {
            Ok(value) => Ok(value),
            Err(_) => bail!("{name} has an invalid value: {value}"),
        },
    }
}

fn seconds(name: &str, default: u64) -> anyhow::Result<Duration> {
    Ok(Duration::from_secs(or(name, default)?))
}
