//! Distances on the ground.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Point {
    #[schema(example = 12.9716, minimum = -90, maximum = 90)]
    pub lat: f64,
    #[schema(example = 77.5946, minimum = -180, maximum = 180)]
    pub lng: f64,
}

/// Where actors go when nobody says: central Bengaluru.
pub const DEFAULT_CENTER: Point = Point { lat: 12.9716, lng: 77.5946 };

const EARTH_RADIUS_M: f64 = 6_371_000.0;

impl Point {
    /// `None` if it isn't on the globe. Redis GEO also has no room for the last few degrees
    /// around the poles, where Tomato doesn't deliver.
    pub fn new(lat: f64, lng: f64) -> Option<Self> {
        let valid = lat.is_finite() && lng.is_finite() && lat.abs() <= 85.0 && lng.abs() <= 180.0;
        valid.then_some(Self { lat, lng })
    }

    /// Straight-line metres to `other`.
    pub fn distance_m(self, other: Self) -> f64 {
        let (lat1, lat2) = (self.lat.to_radians(), other.lat.to_radians());
        let half_lat = (lat2 - lat1) / 2.0;
        let half_lng = (other.lng - self.lng).to_radians() / 2.0;
        let a = half_lat.sin().powi(2) + lat1.cos() * lat2.cos() * half_lng.sin().powi(2);
        2.0 * EARTH_RADIUS_M * a.sqrt().min(1.0).asin()
    }

    /// The point this many metres north and east.
    pub fn offset(self, north_m: f64, east_m: f64) -> Self {
        let lat = self.lat + (north_m / EARTH_RADIUS_M).to_degrees();
        let lng = self.lng + (east_m / (EARTH_RADIUS_M * self.lat.to_radians().cos())).to_degrees();
        Self { lat, lng }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances_match_the_map() {
        // MG Road to Koramangala, about 5 km in a straight line.
        let (a, b) = (Point { lat: 12.9756, lng: 77.6050 }, Point { lat: 12.9352, lng: 77.6245 });
        assert!((a.distance_m(b) - 4_970.0).abs() < 100.0, "{}", a.distance_m(b));
        assert_eq!(a.distance_m(a), 0.0);
    }

    #[test]
    fn an_offset_is_that_far_away() {
        let moved = DEFAULT_CENTER.offset(300.0, 400.0);
        assert!((DEFAULT_CENTER.distance_m(moved) - 500.0).abs() < 1.0);
    }

    #[test]
    fn points_off_the_globe_are_refused() {
        assert!(Point::new(91.0, 0.0).is_none());
        assert!(Point::new(0.0, 181.0).is_none());
        assert!(Point::new(f64::NAN, 0.0).is_none());
        assert!(Point::new(12.97, 77.59).is_some());
    }
}
