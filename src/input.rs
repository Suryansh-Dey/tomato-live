//! Reading request bodies. Clients spell the same field several ways (`qty`, `quantity`), so
//! bodies are read by name from JSON, not into a struct that knows one spelling. What each
//! endpoint documents is the first spelling in its list.

use axum::{
    body::Bytes,
    extract::{FromRequest, Path, Request},
};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    error::{ApiError, ApiResult},
    geo::Point,
};

/// A JSON object, whatever the `Content-Type` says.
pub struct JsonBody(pub Value);

impl<S: Send + Sync> FromRequest<S> for JsonBody {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, ApiError> {
        let bytes = Bytes::from_request(request, state).await.map_err(|rejection| {
            ApiError::new(rejection.status(), "unreadable_body", rejection.body_text())
        })?;
        parse_object(&bytes).map(Self)
    }
}

pub fn parse_object(bytes: &[u8]) -> ApiResult<Value> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|e| ApiError::bad_request("invalid_json", format!("The body isn't valid JSON: {e}")))?;
    if !value.is_object() {
        return Err(ApiError::bad_request("invalid_json", "The body must be a JSON object"));
    }
    Ok(value)
}

/// The first of `names` that is present and not null.
pub fn field<'a>(object: &'a Value, names: &[&str]) -> Option<&'a Value> {
    names.iter().filter_map(|name| object.get(name)).find(|value| !value.is_null())
}

pub fn text<'a>(object: &'a Value, names: &[&str]) -> ApiResult<Option<&'a str>> {
    match field(object, names) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim())),
        Some(_) => Err(ApiError::invalid(names[0], format!("{} must be a string", names[0]))),
    }
}

pub fn required_text<'a>(object: &'a Value, names: &[&str], max: usize) -> ApiResult<&'a str> {
    let name = names[0];
    let text = text(object, names)?
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ApiError::invalid(name, format!("{name} is required")))?;
    if text.chars().count() > max {
        return Err(ApiError::invalid(name, format!("{name} can be at most {max} characters")));
    }
    Ok(text)
}

/// A number, or a string holding one.
pub fn number(object: &Value, names: &[&str]) -> ApiResult<Option<f64>> {
    let number = match field(object, names) {
        None => return Ok(None),
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse().ok(),
        Some(_) => None,
    };
    match number.filter(|number| number.is_finite()) {
        Some(number) => Ok(Some(number)),
        None => Err(ApiError::invalid(names[0], format!("{} must be a number", names[0]))),
    }
}

/// A whole number in `range`.
pub fn integer(
    object: &Value,
    names: &[&str],
    range: std::ops::RangeInclusive<i64>,
) -> ApiResult<Option<i64>> {
    let Some(number) = number(object, names)? else { return Ok(None) };
    let whole = number as i64;
    if number.fract() != 0.0 || !range.contains(&whole) {
        let (name, low, high) = (names[0], range.start(), range.end());
        return Err(ApiError::invalid(name, format!("{name} must be a whole number from {low} to {high}")));
    }
    Ok(Some(whole))
}

const LAT: &[&str] = &["lat", "latitude"];
const LNG: &[&str] = &["lng", "lon", "long", "longitude"];

/// A point from an object holding a latitude and a longitude, or `None` if it holds neither.
pub fn point(object: &Value) -> ApiResult<Option<Point>> {
    match (number(object, LAT)?, number(object, LNG)?) {
        (None, None) => Ok(None),
        (Some(lat), Some(lng)) => Point::new(lat, lng)
            .map(Some)
            .ok_or_else(|| ApiError::invalid("lat", "lat must be from -85 to 85 and lng from -180 to 180")),
        (None, _) => Err(ApiError::invalid("lat", "lat is required")),
        (_, None) => Err(ApiError::invalid("lng", "lng is required")),
    }
}

/// Ids in paths. Anything that isn't a UUID can't name one of ours, so it's a 404 like any other
/// unknown id.
pub struct Id(pub Uuid);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Id {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, state: &S) -> Result<Self, ApiError> {
        let Path(raw) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError::not_found("resource"))?;
        Uuid::parse_str(&raw).map(Self).map_err(|_| ApiError::not_found("resource"))
    }
}

/// Two ids in a path, such as a rider's and an offer's.
pub struct Ids(pub Uuid, pub Uuid);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Ids {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, state: &S) -> Result<Self, ApiError> {
        let Path((first, second)) = Path::<(String, String)>::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError::not_found("resource"))?;
        match (Uuid::parse_str(&first), Uuid::parse_str(&second)) {
            (Ok(first), Ok(second)) => Ok(Self(first, second)),
            _ => Err(ApiError::not_found("resource")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_field_is_found_under_any_of_its_names() {
        let body = json!({"qty": 2, "quantity": null, "price": "99.50"});
        assert_eq!(integer(&body, &["quantity", "qty"], 1..=100).unwrap(), Some(2));
        assert_eq!(number(&body, &["price"]).unwrap(), Some(99.5));
        assert_eq!(number(&body, &["missing"]).unwrap(), None);
    }

    #[test]
    fn half_a_point_is_an_error() {
        assert!(point(&json!({"lat": 12.9})).is_err());
        assert!(point(&json!({"lat": 91, "lng": 0})).is_err());
        assert_eq!(point(&json!({})).unwrap(), None);
        assert!(point(&json!({"latitude": 12.9, "longitude": 77.5})).unwrap().is_some());
    }

    #[test]
    fn whole_numbers_stay_in_range() {
        for bad in [json!({"n": 0}), json!({"n": 1.5}), json!({"n": 101}), json!({"n": "x"})] {
            assert!(integer(&bad, &["n"], 1..=100).is_err(), "{bad}");
        }
    }
}
