//! Session tokens: an HS256 JWT signed with the secret this server shares with the app that signs
//! people in (Arqiflow's API), short-lived. Its claims name the deck, the person (`sub`), the name
//! others see and what they may do. Only HS256 is taken.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use deckcraft_collab::Access;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// What a token says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    /// The deck's id (letters, digits, `-` and `_`).
    pub deck: String,
    /// The person's id.
    pub sub: String,
    /// The name others see.
    pub name: String,
    /// `edit`, `comment` or `view`.
    pub role: String,
    /// Expiry, seconds since 1970.
    pub exp: u64,
    /// A person's agent working in the deck for them (Arqiflow's): a version is saved as soon as
    /// it leaves, so what it did is a version of its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent: bool,
}

impl Claims {
    /// What the role lets them do (`None`: no such role).
    pub fn access(&self) -> Option<Access> {
        match self.role.as_str() {
            "edit" => Some(Access::Edit),
            "comment" => Some(Access::Comment),
            "view" => Some(Access::View),
            _ => None,
        }
    }
}

/// Whether `s` may be a deck id (it becomes a folder and a URL part).
pub fn is_deck_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Seconds since 1970.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn mac(secret: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    let mut m = Hmac::<Sha256>::new_from_slice(secret).map_err(|e| e.to_string())?;
    m.update(data);
    Ok(m.finalize().into_bytes().to_vec())
}

/// A token for `claims` signed with `secret`.
pub fn sign(claims: &Claims, secret: &[u8]) -> Result<String, String> {
    let head = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).map_err(|e| e.to_string())?);
    let signed = format!("{head}.{body}");
    let sig = URL_SAFE_NO_PAD.encode(mac(secret, signed.as_bytes())?);
    Ok(format!("{signed}.{sig}"))
}

/// The claims of `token` if `secret` signed it with HS256, it hasn't expired at `now` and they
/// make sense (a deck id, a role); otherwise why not.
pub fn verify(token: &str, secret: &[u8], now: u64) -> Result<Claims, String> {
    if token.len() > 8192 {
        return Err("the sign-in token is too long".into());
    }
    let mut parts = token.split('.');
    let (Some(head), Some(body), Some(sig), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("the sign-in token isn't a token".into());
    };
    let header: serde_json::Value =
        URL_SAFE_NO_PAD.decode(head).ok().and_then(|b| serde_json::from_slice(&b).ok()).ok_or("the sign-in token isn't a token")?;
    if header.get("alg").and_then(|a| a.as_str()) != Some("HS256") {
        return Err("the sign-in token isn't signed as this server expects".into());
    }
    let sig = URL_SAFE_NO_PAD.decode(sig).map_err(|_| "the sign-in token isn't a token")?;
    let mut m = Hmac::<Sha256>::new_from_slice(secret).map_err(|e| e.to_string())?;
    m.update(format!("{head}.{body}").as_bytes());
    m.verify_slice(&sig).map_err(|_| "the sign-in token isn't valid here")?;
    let claims: Claims =
        URL_SAFE_NO_PAD.decode(body).ok().and_then(|b| serde_json::from_slice(&b).ok()).ok_or("the sign-in token doesn't say who and which deck")?;
    if claims.exp <= now {
        return Err("the sign-in token has expired: open the deck again".into());
    }
    if !is_deck_id(&claims.deck) {
        return Err("the sign-in token names no deck".into());
    }
    if claims.access().is_none() {
        return Err(format!("the sign-in token gives an unknown role {:?}", claims.role));
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(exp: u64) -> Claims {
        Claims { deck: "deck-1".into(), sub: "p1".into(), name: "Ada".into(), role: "edit".into(), exp, agent: false }
    }

    #[test]
    fn a_token_is_taken_only_signed_with_the_secret_unexpired_and_hs256() {
        let t = sign(&claims(2000), b"s3cret").unwrap();
        assert_eq!(verify(&t, b"s3cret", 1000).unwrap(), claims(2000));
        assert!(verify(&t, b"other", 1000).is_err());
        assert!(verify(&t, b"s3cret", 2000).is_err(), "expired");
        // A changed claim breaks the signature.
        let mut parts: Vec<String> = t.split('.').map(String::from).collect();
        let mut c = claims(2000);
        c.role = "edit".into();
        c.deck = "deck-2".into();
        parts[1] = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&c).unwrap());
        assert!(verify(&parts.join("."), b"s3cret", 1000).is_err());
        // "none" and other algorithms are refused.
        let none =
            format!("{}.{}.", URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#), URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims(2000)).unwrap()));
        assert!(verify(&none, b"s3cret", 1000).is_err());
        // A deck id that would be a path is refused.
        let mut bad = claims(2000);
        bad.deck = "../x".into();
        assert!(verify(&sign(&bad, b"s3cret").unwrap(), b"s3cret", 1000).is_err());
    }
}
