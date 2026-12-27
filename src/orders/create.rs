//! Creating an order, exactly once per `Idempotency-Key`.

use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{Actor, Item, Order, paise, record};
use crate::{
    auth::User,
    error::{ApiError, ApiResult},
    geo::Point,
    input,
    state::AppState,
};

/// What an item costs when the client leaves its price out.
const DEFAULT_PRICE: f64 = 199.0;
/// Farther than this isn't food delivery.
const MAX_TRIP_M: f64 = 100_000.0;

pub struct NewOrder {
    restaurant_id: Uuid,
    items: Vec<Item>,
    total_paise: i64,
    drop: Option<Point>,
    address: Option<String>,
}

pub enum Created {
    New(Order),
    /// This key already made this order.
    Before(Order),
}

impl NewOrder {
    pub fn parse(body: &Value) -> ApiResult<Self> {
        let restaurant = input::required_text(body, &["restaurant_id", "restaurantId", "restaurant"], 64)?;
        let restaurant_id = Uuid::parse_str(restaurant)
            .map_err(|_| ApiError::invalid("restaurant_id", "restaurant_id must be a UUID"))?;
        let items = items(body)?;
        let mut total_paise = 0;
        for item in &items {
            let price = paise(item.price)
                .ok_or_else(|| ApiError::invalid("items.price", "A price has at most two decimals"))?;
            total_paise += price * item.quantity;
        }
        Ok(Self { restaurant_id, items, total_paise, drop: drop_point(body)?, address: address(body)? })
    }
}

fn items(body: &Value) -> ApiResult<Vec<Item>> {
    let list = match input::field(body, &["items", "order_items", "orderItems", "lines"]) {
        Some(Value::Array(list)) => list,
        Some(_) => return Err(ApiError::invalid("items", "items must be a list")),
        None => return Err(ApiError::invalid("items", "items is required")),
    };
    if list.is_empty() || list.len() > 50 {
        return Err(ApiError::invalid("items", "An order has 1 to 50 items"));
    }
    list.iter().map(item).collect()
}

fn item(value: &Value) -> ApiResult<Item> {
    if let Value::String(name) = value {
        return Ok(Item { name: name.clone(), quantity: 1, price: DEFAULT_PRICE });
    }
    if !value.is_object() {
        return Err(ApiError::invalid("items", "Each item must be an object"));
    }
    let name = ["name", "title", "item", "item_id", "itemId", "menu_item_id", "sku", "id"]
        .iter()
        .find_map(|name| match value.get(name) {
            Some(Value::String(text)) if !text.trim().is_empty() => Some(text.trim().to_owned()),
            Some(Value::Number(number)) => Some(number.to_string()),
            _ => None,
        })
        .ok_or_else(|| ApiError::invalid("items.name", "Each item needs a name"))?;
    let quantity = input::integer(value, &["quantity", "qty", "count"], 1..=100)?.unwrap_or(1);
    let price =
        input::number(value, &["price", "unit_price", "unitPrice", "amount"])?.unwrap_or(DEFAULT_PRICE);
    if !(0.0..=100_000.0).contains(&price) {
        return Err(ApiError::invalid("items.price", "A price is from 0 to 100000"));
    }
    Ok(Item { name: name.chars().take(200).collect(), quantity, price })
}

fn drop_point(body: &Value) -> ApiResult<Option<Point>> {
    const NAMES: &[&str] = &[
        "drop",
        "dropoff",
        "drop_location",
        "dropLocation",
        "delivery_location",
        "deliveryLocation",
        "customer_location",
        "destination",
        "location",
        "delivery_address",
        "deliveryAddress",
        "address",
    ];
    for name in NAMES {
        if let Some(value @ Value::Object(_)) = body.get(name)
            && let Some(point) = input::point(value)?
        {
            return Ok(Some(point));
        }
    }
    for prefix in ["drop", "delivery"] {
        let (lat, lng) = (format!("{prefix}_lat"), format!("{prefix}_lng"));
        if let (Some(lat), Some(lng)) = (input::number(body, &[&lat])?, input::number(body, &[&lng])?) {
            return Point::new(lat, lng)
                .map(Some)
                .ok_or_else(|| ApiError::invalid("drop", "The drop isn't a place on the map"));
        }
    }
    input::point(body)
}

fn address(body: &Value) -> ApiResult<Option<String>> {
    let address = ["address", "delivery_address", "deliveryAddress"]
        .iter()
        .find_map(|name| body.get(name).and_then(Value::as_str))
        .map(str::trim)
        .filter(|address| !address.is_empty());
    if address.is_some_and(|address| address.chars().count() > 500) {
        return Err(ApiError::invalid("address", "address can be at most 500 characters"));
    }
    Ok(address.map(str::to_owned))
}

/// Creates the order, or finds the one this key made before.
///
/// `UNIQUE (customer_id, idempotency_key)` decides, not a look-up first: of many requests with
/// one key at the same moment, one inserts, and the others wait for it and read its order.
pub async fn create(state: &AppState, user: User, key: &str, body: &Value) -> ApiResult<Created> {
    let new = NewOrder::parse(body)?;
    // Object keys are sorted, so the same body hashes the same however it was written.
    let request_hash = hex::encode(Sha256::digest(body.to_string()));

    #[derive(sqlx::FromRow)]
    struct Kitchen {
        lat: f64,
        lng: f64,
        prep_minutes: i16,
        fleet_id: Option<Uuid>,
    }
    let kitchen: Kitchen = sqlx::query_as(
        "SELECT lat, lng, prep_minutes, fleet_id FROM users WHERE id = $1 AND role = 'restaurant'",
    )
    .bind(new.restaurant_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("restaurant"))?;
    let pickup = Point { lat: kitchen.lat, lng: kitchen.lng };

    let home: Option<(Option<f64>, Option<f64>)> = sqlx::query_as("SELECT lat, lng FROM users WHERE id = $1")
        .bind(user.id)
        .fetch_optional(&state.db)
        .await?;
    let (home_lat, home_lng) = home.ok_or_else(|| ApiError::unauthorized("This account no longer exists"))?;
    let drop = new
        .drop
        .or_else(|| home_lat.zip(home_lng).and_then(|(lat, lng)| Point::new(lat, lng)))
        .ok_or_else(|| ApiError::invalid("drop", "drop is required: where should it be delivered?"))?;
    if pickup.distance_m(drop) > MAX_TRIP_M {
        return Err(ApiError::invalid("drop", "The restaurant doesn't deliver that far"));
    }

    let mut tx = state.db.begin().await?;
    let inserted: Option<Order> = sqlx::query_as(
        "INSERT INTO orders (id, customer_id, restaurant_id, fleet_id, items, total_paise, address,
                             pickup_lat, pickup_lng, drop_lat, drop_lng, prep_minutes,
                             idempotency_key, request_hash)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         ON CONFLICT (customer_id, idempotency_key) DO NOTHING
         RETURNING *",
    )
    .bind(Uuid::now_v7())
    .bind(user.id)
    .bind(new.restaurant_id)
    .bind(kitchen.fleet_id)
    .bind(sqlx::types::Json(&new.items))
    .bind(new.total_paise)
    .bind(&new.address)
    .bind(pickup.lat)
    .bind(pickup.lng)
    .bind(drop.lat)
    .bind(drop.lng)
    .bind(kitchen.prep_minutes)
    .bind(key)
    .bind(&request_hash)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(order) = inserted {
        record(&mut tx, order.id, "PLACED", Actor::from(user), serde_json::json!({})).await?;
        tx.commit().await?;
        return Ok(Created::New(order));
    }

    let before: Order =
        sqlx::query_as("SELECT * FROM orders WHERE customer_id = $1 AND idempotency_key = $2")
            .bind(user.id)
            .bind(key)
            .fetch_one(&mut *tx)
            .await?;
    if before.request_hash != request_hash {
        return Err(ApiError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "idempotency_key_reused",
            "This Idempotency-Key was used for a different order",
        )
        .details(serde_json::json!({ "order_id": before.id })));
    }
    Ok(Created::Before(before))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(body: Value) -> ApiResult<NewOrder> {
        NewOrder::parse(&body)
    }

    #[test]
    fn the_total_is_the_sum_of_the_items() {
        let order = parse(json!({
            "restaurant_id": Uuid::now_v7(),
            "items": [{"name": "Pizza", "quantity": 2, "price": 249.5}, {"name": "Coke", "price": 40}],
        }))
        .unwrap();
        assert_eq!(order.total_paise, 53_900);
    }

    #[test]
    fn common_spellings_are_understood() {
        let order = parse(json!({
            "restaurantId": Uuid::now_v7(),
            "items": [{"item_id": "m1", "qty": 3, "quantity": 3, "unit_price": 10}],
            "delivery_location": {"latitude": 12.9, "longitude": 77.6},
            "address": "12 MG Road",
        }))
        .unwrap();
        assert_eq!((order.items[0].name.as_str(), order.items[0].quantity), ("m1", 3));
        assert_eq!(order.drop, Point::new(12.9, 77.6));
        assert_eq!(order.address.as_deref(), Some("12 MG Road"));
    }

    /// What the check for a reused key relies on.
    #[test]
    fn the_same_body_hashes_the_same_in_any_key_order() {
        let text = |body: &str| serde_json::from_str::<Value>(body).unwrap().to_string();
        assert_eq!(text(r#"{"b": 1, "a": {"d": 2, "c": 3}}"#), text(r#"{"a": {"c": 3, "d": 2}, "b": 1}"#));
    }

    #[test]
    fn bad_orders_are_refused() {
        let id = Uuid::now_v7();
        for body in [
            json!({}),
            json!({"restaurant_id": id}),
            json!({"restaurant_id": id, "items": []}),
            json!({"restaurant_id": "nope", "items": [{"name": "Pizza"}]}),
            json!({"restaurant_id": id, "items": [{"name": "Pizza", "quantity": 0}]}),
            json!({"restaurant_id": id, "items": [{"name": "Pizza", "quantity": -1}]}),
            json!({"restaurant_id": id, "items": [{"name": "Pizza", "price": -5}]}),
            json!({"restaurant_id": id, "items": [{"price": 5}]}),
            json!({"restaurant_id": id, "items": [{"name": "Pizza"}], "drop": {"lat": 200, "lng": 0}}),
        ] {
            assert!(parse(body.clone()).is_err(), "{body}");
        }
    }
}
