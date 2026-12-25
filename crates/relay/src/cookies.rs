//! Keeps the instance's `HttpOnly` cookies out of the browser: `__Host-` and
//! `Secure` cookies cannot be stored for a plain-HTTP localhost page.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::STANDARD};
use cookie::{Cookie, Expiration};
use percent_encoding::percent_decode_str;
use serde_json::Value;

use crate::store::Store;

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

/// Stores the cookie if it is `HttpOnly`, otherwise returns it for the browser.
pub fn receive(store: &Store, host: &str, header: &str) -> anyhow::Result<Option<String>> {
    let Ok(mut cookie) = Cookie::parse(header.to_owned()) else {
        return Ok(None);
    };
    if cookie.http_only() != Some(true) {
        cookie.set_secure(None);
        cookie.unset_domain();
        return Ok(Some(cookie.to_string()));
    }
    let expires = match (cookie.max_age(), cookie.expires()) {
        (Some(age), _) => Some(now() + age.whole_seconds()),
        (None, Some(Expiration::DateTime(date))) => Some(date.unix_timestamp()),
        _ => None,
    };
    if expires.is_some_and(|expires| expires <= now()) {
        store.delete_cookie(host, cookie.name())?;
    } else {
        store.set_cookie(host, cookie.name(), cookie.value(), expires)?;
    }
    Ok(None)
}

/// The `Cookie` header for the instance: the jar plus the browser's own.
pub fn header(store: &Store, host: &str, browser: Option<&str>) -> anyhow::Result<Option<String>> {
    let jar = store.cookies(host, now())?;
    let mut pairs: Vec<String> = jar
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    for pair in browser.unwrap_or_default().split(';').map(str::trim) {
        let name = pair.split('=').next().unwrap_or_default();
        if !pair.is_empty() && !jar.iter().any(|(stored, _)| stored == name) {
            pairs.push(pair.to_owned());
        }
    }
    Ok((!pairs.is_empty()).then(|| pairs.join("; ")))
}

/// The builder derives its CSRF token from a signed, readable cookie. Reading
/// it lets the relay save changes when no builder page is open.
pub fn csrf_token(store: &Store, host: &str) -> anyhow::Result<Option<String>> {
    let jar = store.cookies(host, now())?;
    Ok(jar
        .iter()
        .find(|(name, _)| name.trim_start_matches("__Host-").starts_with("_csrf_"))
        .and_then(|(_, value)| decode_csrf(value)))
}

fn decode_csrf(value: &str) -> Option<String> {
    let value = percent_decode_str(value).decode_utf8().ok()?;
    let payload = STANDARD.decode(value.split('.').next()?).ok()?;
    let session: Value = serde_json::from_slice(&payload).ok()?;
    Some(session["token"].as_str()?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_http_only_cookies_and_passes_the_others() {
        let store = Store::in_memory().unwrap();
        let session = "__Host-_session=abc; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=60";
        assert_eq!(receive(&store, "h", session).unwrap(), None);
        let theme = receive(&store, "h", "theme=dark; Path=/; Secure; Domain=h")
            .unwrap()
            .unwrap();
        assert!(
            theme.starts_with("theme=dark")
                && !theme.contains("Secure")
                && !theme.contains("Domain")
        );
        assert_eq!(
            header(&store, "h", Some("theme=dark; __Host-_session=forged"))
                .unwrap()
                .unwrap(),
            "__Host-_session=abc; theme=dark"
        );
        assert_eq!(header(&store, "other", None).unwrap(), None);
        receive(&store, "h", "__Host-_session=; HttpOnly; Max-Age=0").unwrap();
        assert_eq!(header(&store, "h", None).unwrap(), None);
    }

    #[test]
    fn reads_the_csrf_token() {
        let store = Store::in_memory().unwrap();
        let value = "eyJoYXNoIjoiWVZaOV9JUmpmX2FNZ0NrcHVSSDNFQSIsInRva2VuIjoia2FVcDZoN0Yxbm5vdFdhUzRBOWVXdyJ9.0Btt%2Fry2";
        receive(&store, "h", &format!("__Host-_csrf_1={value}; HttpOnly")).unwrap();
        assert_eq!(
            csrf_token(&store, "h").unwrap().unwrap(),
            "kaUp6h7F1nnotWaS4A9eWw"
        );
    }
}
