//! What every part of the service shares.

use std::{future::Future, ops::Deref, sync::Arc, time::Duration};

use anyhow::Context;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::sync::{Notify, watch};

use crate::{
    auth::Tokens, config::Config, dispatch::surge::Surge, riders::location::Locations, support::llm::Llm,
    tracking::hub::Hub,
};

#[derive(Clone)]
pub struct AppState(Arc<Shared>);

pub struct Shared {
    pub config: Config,
    pub db: PgPool,
    pub redis: ConnectionManager,
    pub locations: Locations,
    pub hub: Hub,
    pub tokens: Tokens,
    pub surge: Surge,
    /// `None` without an API key.
    pub llm: Option<Llm>,
    /// Wakes this server's dispatch workers.
    pub dispatch_wake: Notify,
    stop: watch::Sender<bool>,
}

impl Deref for AppState {
    type Target = Shared;

    fn deref(&self) -> &Shared {
        &self.0
    }
}

impl AppState {
    /// Connects to Postgres and Redis, and brings the schema up to date.
    pub async fn connect(config: Config) -> anyhow::Result<Self> {
        let db = PgPoolOptions::new()
            .max_connections(40)
            .acquire_timeout(Duration::from_secs(10))
            .connect(&config.database_url)
            .await
            .context("connecting to Postgres")?;
        sqlx::migrate!().run(&db).await.context("migrating the database")?;
        Self::with_db(config, db).await
    }

    pub async fn with_db(config: Config, db: PgPool) -> anyhow::Result<Self> {
        let client = redis::Client::open(config.redis_url.as_str()).context("reading REDIS_URL")?;
        // Every caller waits while the connection is retried, and orders and payments can do without
        // Redis. So give up fast: the next command tries again anyway.
        let settings = ConnectionManagerConfig::new()
            .set_number_of_retries(1)
            .set_connection_timeout(Some(Duration::from_secs(1)))
            .set_response_timeout(Some(Duration::from_secs(1)));
        let redis = ConnectionManager::new_with_config(client.clone(), settings)
            .await
            .context("connecting to Redis")?;
        let http = reqwest::Client::builder().connect_timeout(Duration::from_secs(5)).build()?;
        let llm = (config.openrouter_key.clone())
            .map(|key| Llm::new(http, &config.openrouter_url, key, config.support_model.clone()));
        Ok(Self(Arc::new(Shared {
            locations: Locations::new(redis.clone(), &config.redis_prefix),
            hub: Hub::start(client),
            tokens: Tokens::new(&config.jwt_secret).context("reading JWT_SECRET")?,
            surge: Surge::default(),
            dispatch_wake: Notify::new(),
            stop: watch::Sender::new(false),
            config,
            db,
            redis,
            llm,
        })))
    }

    /// Starts everything that runs beside the API.
    pub fn start_workers(&self) {
        crate::dispatch::queue::start(self);
        tokio::spawn(crate::dispatch::surge::run(self.clone()));
        tokio::spawn(crate::riders::location::run_sweeper(self.clone()));
    }

    /// Ends every worker and open stream.
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    /// Resolves once the server is stopping.
    pub async fn stopping(&self) {
        let _ = self.stop.subscribe().wait_for(|stopping| *stopping).await;
    }

    /// Waits for `work`, or returns `None` if the server stops first.
    pub async fn running<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            () = self.stopping() => None,
            done = work => Some(done),
        }
    }
}
