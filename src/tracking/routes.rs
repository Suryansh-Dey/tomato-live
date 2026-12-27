use std::{convert::Infallible, sync::Arc, time::Duration};

use axum::{
    extract::State,
    http::{HeaderName, HeaderValue, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{Live, RiderView, hub::Subscription, order_channel, reload};
use crate::{
    auth::StreamUser,
    error::{ApiResult, ErrorBody},
    geo::Point,
    input::Id,
    orders::{self, status::Status},
    riders::location::Last,
    state::AppState,
};

/// The order is read again this often, whatever else happens: time passes even when nobody moves,
/// and an announcement can get lost.
const TICK: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// The first event: everything as it is now.
    Snapshot,
    /// The status changed.
    Status,
    /// A rider accepted the order.
    RiderAssigned,
    /// The rider moved.
    Location,
    /// Nothing happened but time, or the rider's route or signal changed.
    Eta,
}

/// One message of the stream. Every event carries the whole picture, so a client can draw any
/// one of them without having seen the others.
#[derive(Serialize, ToSchema)]
pub struct TrackEvent {
    pub r#type: EventKind,
    pub order_id: Uuid,
    pub status: Status,
    pub rider: Option<RiderView>,
    /// The rider's position, `null` until there is one.
    pub location: Option<Point>,
    #[schema(example = 312)]
    pub eta_seconds: Option<i64>,
    #[schema(example = 6)]
    pub eta_minutes: Option<i64>,
    pub eta_at: Option<DateTime<Utc>>,
    /// What the order is waiting on now.
    pub stage: Option<super::eta::Stage>,
    pub at: DateTime<Utc>,
    /// Whether this is the last event, after which the stream closes.
    pub r#final: bool,
}

impl TrackEvent {
    fn of(kind: EventKind, live: &Live) -> Self {
        let eta = live.eta();
        Self {
            r#type: kind,
            order_id: live.order.id,
            status: live.order.status,
            rider: live.rider(),
            location: live.last.map(|last| last.at),
            eta_seconds: eta.map(|eta| eta.seconds),
            eta_minutes: eta.map(|eta| eta.minutes),
            eta_at: eta.map(|eta| eta.at),
            stage: eta.map(|eta| eta.stage),
            at: Utc::now(),
            r#final: live.order.status.is_final(),
        }
    }

    /// Unnamed, so a browser's `EventSource.onmessage` gets them all. The kind is in `type`.
    fn into_sse(self) -> Event {
        Event::default().json_data(self).unwrap_or_default()
    }
}

/// What a message on a rider's channel says. Anything else means "look again".
#[derive(Deserialize)]
struct Moved {
    moved: Point,
    at: DateTime<Utc>,
}

/// Track an order live
///
/// Server-Sent Events. The first event is a `snapshot`, and each later one follows a change of
/// status, a move of the rider, or five quiet seconds. Every event has the same shape and the
/// whole picture. The stream closes after the event with `final: true`.
///
/// Browsers' `EventSource` can't send headers, so the token may also be `?token=<token>`.
#[utoipa::path(get, path = "/api/orders/{id}/track", tag = "Tracking", security(("token" = [])),
    params(("id" = Uuid, Path), ("token" = Option<String>, Query, description = "Instead of the Authorization header")),
    responses(
        (status = 200, description = "One `data:` line per event", body = TrackEvent, content_type = "text/event-stream"),
        (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)))]
pub async fn track(
    State(state): State<AppState>,
    StreamUser(user): StreamUser,
    Id(id): Id,
) -> ApiResult<Response> {
    orders::load(&state, id).await?.require_part(user)?;
    // Listening starts before the first look, so no change falls between the two.
    let changes = state.hub.join(order_channel(&state, id)).await?;
    let live = reload(&state, id).await?;
    let rider = join_rider(&state, &live).await?;

    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + TICK, TICK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let watch = Watch { state, id, live, changes, rider, ticks };
    let headers = [
        // Proxies must neither store the stream nor hold it back to compress it.
        (header::CACHE_CONTROL, HeaderValue::from_static("no-cache, no-transform")),
        (HeaderName::from_static("x-accel-buffering"), HeaderValue::from_static("no")),
    ];
    let keep_alive = KeepAlive::new().interval(Duration::from_secs(10)).text("keep-alive");
    Ok((headers, Sse::new(watch.stream()).keep_alive(keep_alive)).into_response())
}

async fn join_rider(state: &AppState, live: &Live) -> ApiResult<Option<Subscription>> {
    let moving = !live.order.status.is_final();
    match live.order.rider_id.filter(|_| moving) {
        Some(rider_id) => Ok(Some(state.hub.join(state.locations.channel(rider_id)).await?)),
        None => Ok(None),
    }
}

struct Watch {
    state: AppState,
    id: Uuid,
    live: Live,
    changes: Subscription,
    rider: Option<Subscription>,
    ticks: tokio::time::Interval,
}

enum News {
    /// Read the order again.
    Changed,
    Moved(Moved),
    Tick,
    Stopping,
}

impl Watch {
    fn stream(mut self) -> impl futures::Stream<Item = Result<Event, Infallible>> {
        async_stream::stream! {
            // If the connection drops, a browser comes back after two seconds, to a new snapshot.
            let first = TrackEvent::of(EventKind::Snapshot, &self.live).into_sse();
            yield Ok(first.retry(Duration::from_secs(2)));
            while !self.live.order.status.is_final() {
                let kind = match self.news().await {
                    News::Stopping => return,
                    News::Moved(moved) => {
                        self.move_to(moved);
                        EventKind::Location
                    }
                    News::Changed | News::Tick => match self.refresh().await {
                        Ok(kind) => kind,
                        Err(error) => {
                            tracing::warn!(order_id = %self.id, %error, "couldn't refresh a stream");
                            continue;
                        }
                    },
                };
                yield Ok(TrackEvent::of(kind, &self.live).into_sse());
            }
        }
    }

    async fn news(&mut self) -> News {
        let from_rider = async {
            match &mut self.rider {
                Some(rider) => rider.next().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.changes.next() => News::Changed,
            message = from_rider => read(message),
            () = self.state.stopping() => News::Stopping,
            _ = self.ticks.tick() => News::Tick,
        }
    }

    fn move_to(&mut self, moved: Moved) {
        let still_since = self.live.last.map_or(moved.at, |last| last.still_since);
        self.live.last = Some(Last { at: moved.moved, seen: moved.at, still_since });
    }

    async fn refresh(&mut self) -> ApiResult<EventKind> {
        let live = reload(&self.state, self.id).await?;
        let before = std::mem::replace(&mut self.live, live);
        let now = &self.live.order;
        if before.order.rider_id != now.rider_id {
            self.rider = join_rider(&self.state, &self.live).await?;
        }
        Ok(if before.order.status != now.status {
            EventKind::Status
        } else if before.order.rider_id != now.rider_id {
            EventKind::RiderAssigned
        } else {
            EventKind::Eta
        })
    }
}

fn read(message: Option<Arc<str>>) -> News {
    match message.and_then(|message| serde_json::from_str(&message).ok()) {
        Some(moved) => News::Moved(moved),
        None => News::Changed,
    }
}
