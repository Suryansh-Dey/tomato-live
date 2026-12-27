//! Where riders are.
//!
//! A ping is one Redis script and never touches Postgres: positions are worth nothing a minute
//! later, and at a city's size they are most of the writes. Three keys hold them:
//!
//! - `riders:geo`, a GEO set of riders on shift, for "who is near this kitchen"
//! - `riders:seen`, a sorted set by last ping, for "who has gone quiet"
//! - `riders:last`, a hash of each rider's last ping, and since when they have stood still

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use redis::{AsyncCommands, Script, aio::ConnectionManager, geo::RadiusSearchResult};
use uuid::Uuid;

use crate::{error::ApiResult, geo::Point, state::AppState};

/// How far a rider must go to count as moving. GPS drifts by less.
const MOVED_M: f64 = 75.0;

/// A rider's last ping.
#[derive(Clone, Copy, Debug)]
pub struct Last {
    pub at: Point,
    pub seen: DateTime<Utc>,
    /// Since when they haven't moved.
    pub still_since: DateTime<Utc>,
}

impl Last {
    /// Reads `lat,lng,seen,anchor_lat,anchor_lng,still_since`, with times in milliseconds.
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split(',').map(|part| part.parse::<f64>().ok());
        let (lat, lng, seen) = (parts.next()??, parts.next()??, parts.next()??);
        let still_since = parts.nth(2)??;
        Some(Self {
            at: Point { lat, lng },
            seen: DateTime::from_timestamp_millis(seen as i64)?,
            still_since: DateTime::from_timestamp_millis(still_since as i64)?,
        })
    }
}

/// A rider found near a point.
#[derive(Clone, Copy, Debug)]
pub struct Nearby {
    pub rider_id: Uuid,
    pub at: Point,
    pub distance_m: f64,
    pub seen: DateTime<Utc>,
    /// `false` for a rider placed on the map by the eval hook who hasn't pinged yet.
    pub pinged: bool,
}

/// The keys and scripts. Cheap to clone.
#[derive(Clone)]
pub struct Locations {
    redis: ConnectionManager,
    geo: String,
    seen: String,
    last: String,
    prefix: String,
    ping: Script,
    sweep: Script,
}

impl Locations {
    pub fn new(redis: ConnectionManager, prefix: &str) -> Self {
        // One round trip, and atomic: no reader sees a new position with an old time.
        let ping = Script::new(
            r"
            local id, lat, lng, now = ARGV[1], ARGV[2], ARGV[3], ARGV[4]
            redis.call('GEOADD', KEYS[1], lng, lat, id)
            redis.call('ZADD', KEYS[2], now, id)
            local alat, alng, since = lat, lng, now
            local last = redis.call('HGET', KEYS[3], id)
            if last then
                local plat, plng, psince = string.match(last, '^[^,]+,[^,]+,[^,]+,([^,]+),([^,]+),([^,]+)$')
                if plat then
                    local dy = (lat - plat) * 111195
                    local dx = (lng - plng) * 111195 * math.cos(math.rad(lat))
                    if dx * dx + dy * dy < ARGV[5] * ARGV[5] then
                        alat, alng, since = plat, plng, psince
                    end
                end
            end
            redis.call('HSET', KEYS[3], id, table.concat({lat, lng, now, alat, alng, since}, ','))
            redis.call('PUBLISH', ARGV[6], ARGV[7])
            ",
        );
        // Taking the quiet riders off the map is atomic too, so with many servers sweeping, each
        // rider is reported offline once.
        let sweep = Script::new(
            r"
            local quiet = redis.call('ZRANGEBYSCORE', KEYS[2], '-inf', '(' .. ARGV[1], 'LIMIT', 0, 500)
            for _, id in ipairs(quiet) do
                redis.call('ZREM', KEYS[1], id)
                redis.call('ZREM', KEYS[2], id)
            end
            return quiet
            ",
        );
        Self {
            redis,
            geo: format!("{prefix}riders:geo"),
            seen: format!("{prefix}riders:seen"),
            last: format!("{prefix}riders:last"),
            prefix: prefix.to_owned(),
            ping,
            sweep,
        }
    }

    /// The channel a rider's moves are announced on.
    pub fn channel(&self, rider_id: Uuid) -> String {
        format!("{}rider:{rider_id}", self.prefix)
    }

    pub async fn ping(&self, rider_id: Uuid, at: Point) -> ApiResult<DateTime<Utc>> {
        let now = Utc::now();
        let message = serde_json::json!({ "moved": at, "at": now }).to_string();
        self.ping
            .key(&self.geo)
            .key(&self.seen)
            .key(&self.last)
            .arg(rider_id.to_string())
            .arg(at.lat)
            .arg(at.lng)
            .arg(now.timestamp_millis())
            .arg(MOVED_M)
            .arg(self.channel(rider_id))
            .arg(message)
            .invoke_async::<()>(&mut self.redis.clone())
            .await?;
        Ok(now)
    }

    /// Puts riders on the map before their first ping.
    pub async fn place(&self, riders: &[(Uuid, Point)]) -> ApiResult<()> {
        if riders.is_empty() {
            return Ok(());
        }
        let now = Utc::now().timestamp_millis();
        let mut pipe = redis::pipe();
        for (id, at) in riders {
            pipe.geo_add(&self.geo, (at.lng, at.lat, id.to_string())).ignore();
            pipe.zadd(&self.seen, id.to_string(), now).ignore();
        }
        pipe.query_async::<()>(&mut self.redis.clone()).await?;
        Ok(())
    }

    /// Riders on shift within `radius_m`, nearest first.
    pub async fn nearby(
        &self,
        center: Point,
        radius_m: f64,
        quiet_after: std::time::Duration,
    ) -> ApiResult<Vec<Nearby>> {
        let mut redis = self.redis.clone();
        let found: Vec<RadiusSearchResult> = redis::cmd("GEOSEARCH")
            .arg(&self.geo)
            .arg("FROMLONLAT")
            .arg(center.lng)
            .arg(center.lat)
            .arg("BYRADIUS")
            .arg(radius_m)
            .arg("m")
            .arg("ASC")
            .arg("COUNT")
            .arg(500)
            .arg("WITHCOORD")
            .arg("WITHDIST")
            .query_async(&mut redis)
            .await?;
        if found.is_empty() {
            return Ok(vec![]);
        }
        let ids: Vec<&str> = found.iter().map(|rider| rider.name.as_str()).collect();
        let (seen, last): (Vec<Option<f64>>, Vec<Option<String>>) = redis::pipe()
            .cmd("ZMSCORE")
            .arg(&self.seen)
            .arg(&ids)
            .cmd("HMGET")
            .arg(&self.last)
            .arg(&ids)
            .query_async(&mut redis)
            .await?;

        // The sweep runs every few seconds. Between two, a quiet rider is still in the set.
        let cutoff = Utc::now() - quiet_after;
        let riders = found.iter().zip(seen).zip(last).filter_map(|((rider, seen), last)| {
            let seen = DateTime::from_timestamp_millis(seen? as i64)?;
            let coord = rider.coord.as_ref()?;
            (seen >= cutoff).then_some(Nearby {
                rider_id: Uuid::parse_str(&rider.name).ok()?,
                at: Point { lat: coord.latitude, lng: coord.longitude },
                distance_m: rider.dist?,
                seen,
                pinged: last.is_some(),
            })
        });
        Ok(riders.collect())
    }

    pub async fn last(&self, rider_id: Uuid) -> ApiResult<Option<Last>> {
        let last: Option<String> = self.redis.clone().hget(&self.last, rider_id.to_string()).await?;
        Ok(last.as_deref().and_then(Last::parse))
    }

    /// Everyone on shift, with where they are.
    pub async fn on_shift(&self) -> ApiResult<HashMap<Uuid, Point>> {
        let mut redis = self.redis.clone();
        let ids: Vec<String> = redis.zrange(&self.seen, 0, 9_999).await?;
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let positions: Vec<Option<(f64, f64)>> =
            redis::cmd("GEOPOS").arg(&self.geo).arg(&ids).query_async(&mut redis).await?;
        let riders = ids.iter().zip(positions).filter_map(|(id, position)| {
            let (lng, lat) = position?;
            Some((Uuid::parse_str(id).ok()?, Point { lat, lng }))
        });
        Ok(riders.collect())
    }

    /// Takes riders silent since `cutoff` off the map, and returns them.
    pub async fn sweep(&self, cutoff: DateTime<Utc>) -> ApiResult<Vec<Uuid>> {
        let quiet: Vec<String> = self
            .sweep
            .key(&self.geo)
            .key(&self.seen)
            .arg(cutoff.timestamp_millis())
            .invoke_async(&mut self.redis.clone())
            .await?;
        Ok(quiet.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect())
    }
}

/// Marks riders offline as they fall silent, for as long as the server runs.
pub async fn run_sweeper(state: AppState) {
    let mut ticks = tokio::time::interval(std::time::Duration::from_secs(2));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    while state.running(ticks.tick()).await.is_some() {
        match state.locations.sweep(Utc::now() - state.config.rider_timeout).await {
            Ok(quiet) => {
                for rider_id in quiet {
                    tracing::info!(%rider_id, "rider went offline");
                    crate::tracking::announce_rider(&state, rider_id).await;
                }
            }
            Err(error) => tracing::warn!(%error, "couldn't sweep quiet riders"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_last_ping_is_read_back() {
        let last = Last::parse("12.97,77.59,1700000060000,12.96,77.58,1700000000000").unwrap();
        assert_eq!(last.at, Point { lat: 12.97, lng: 77.59 });
        assert_eq!((last.seen - last.still_since).num_seconds(), 60);
        assert!(Last::parse("12.97,77.59").is_none());
        assert!(Last::parse("").is_none());
    }
}
