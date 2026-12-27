//! `X-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256(secret, "<t>.<raw body>")>`

use std::time::Duration;

use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use thiserror::Error;

#[derive(Debug, Error, PartialEq)]
pub enum Refusal {
    #[error("Send the X-Signature header")]
    Missing,
    #[error("X-Signature must look like t=<unix seconds>,v1=<hex>")]
    Malformed,
    #[error("The signature's timestamp is too far from now")]
    Stale,
    #[error("The signature doesn't match the body")]
    Mismatch,
}

pub fn verify(
    secret: &str,
    header: Option<&str>,
    body: &[u8],
    now: DateTime<Utc>,
    tolerance: Duration,
) -> Result<(), Refusal> {
    let header = header.ok_or(Refusal::Missing)?;
    let (mut timestamp, mut signatures) = (None, vec![]);
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", value)) => timestamp = Some(value),
            // While a secret is rotated, a provider signs with both the old and the new one.
            Some(("v1", value)) => signatures.push(value),
            _ => {}
        }
    }
    let timestamp = timestamp.ok_or(Refusal::Malformed)?;
    let seconds: i64 = timestamp.parse().map_err(|_| Refusal::Malformed)?;
    if signatures.is_empty() {
        return Err(Refusal::Malformed);
    }

    let signed = mac(secret, timestamp, body);
    // `verify_slice` takes the same time wherever the first wrong byte is, so a forger can't
    // find the signature one byte at a time.
    let genuine = signatures.iter().any(|signature| {
        hex::decode(signature).is_ok_and(|bytes| signed.clone().verify_slice(&bytes).is_ok())
    });
    if !genuine {
        return Err(Refusal::Mismatch);
    }
    // The timestamp is under the signature, so a captured request can't be given a fresh one.
    if now.timestamp().abs_diff(seconds) > tolerance.as_secs() {
        return Err(Refusal::Stale);
    }
    Ok(())
}

/// The header a provider would send. Used by the simulator and the tests.
pub fn sign(secret: &str, body: &[u8], at: DateTime<Utc>) -> String {
    let timestamp = at.timestamp().to_string();
    let signature = hex::encode(mac(secret, &timestamp, body).finalize().into_bytes());
    format!("t={timestamp},v1={signature}")
}

fn mac(secret: &str, timestamp: &str, body: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    mac
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    const SECRET: &str = "whsec_test";
    const BODY: &[u8] = br#"{"id":"evt_1"}"#;
    const TOLERANCE: Duration = Duration::from_secs(300);

    fn check(header: Option<&str>, body: &[u8]) -> Result<(), Refusal> {
        verify(SECRET, header, body, Utc::now(), TOLERANCE)
    }

    #[test]
    fn a_known_signature_is_reproduced() {
        // printf '1700000000.{"id":"evt_1"}' | openssl dgst -sha256 -hmac whsec_test
        let known = "c89214b5b5da833daed6f0b8c5bb6bd58cea9022bd80ccc78230f3942d632925";
        let at = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        assert_eq!(sign(SECRET, BODY, at), format!("t=1700000000,v1={known}"));
    }

    #[test]
    fn a_genuine_event_passes() {
        assert_eq!(check(Some(&sign(SECRET, BODY, Utc::now())), BODY), Ok(()));
    }

    #[test]
    fn a_forged_or_altered_event_is_refused() {
        let theirs = sign("another secret", BODY, Utc::now());
        assert_eq!(check(Some(&theirs), BODY), Err(Refusal::Mismatch));
        let ours = sign(SECRET, BODY, Utc::now());
        assert_eq!(check(Some(&ours), br#"{"id":"evt_2"}"#), Err(Refusal::Mismatch));
    }

    #[test]
    fn a_replay_is_refused_even_with_its_timestamp_changed() {
        let old = sign(SECRET, BODY, Utc::now() - TimeDelta::minutes(10));
        assert_eq!(check(Some(&old), BODY), Err(Refusal::Stale));
        let signature = old.split_once(",").unwrap().1;
        let refreshed = format!("t={},{signature}", Utc::now().timestamp());
        assert_eq!(check(Some(&refreshed), BODY), Err(Refusal::Mismatch));
        let future = sign(SECRET, BODY, Utc::now() + TimeDelta::minutes(10));
        assert_eq!(check(Some(&future), BODY), Err(Refusal::Stale));
    }

    #[test]
    fn a_missing_or_odd_header_is_refused() {
        assert_eq!(check(None, BODY), Err(Refusal::Missing));
        for odd in ["", "nonsense", "t=abc,v1=00", "t=1700000000", "v1=00"] {
            assert_eq!(check(Some(odd), BODY), Err(Refusal::Malformed), "{odd}");
        }
    }

    #[test]
    fn either_secret_works_during_a_rotation() {
        let good = sign(SECRET, BODY, Utc::now());
        let (timestamp, signature) = good.split_once(',').unwrap();
        assert_eq!(check(Some(&format!("{timestamp},v1=deadbeef,{signature}")), BODY), Ok(()));
    }
}
