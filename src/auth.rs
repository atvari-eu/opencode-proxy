use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use hmac::{Hmac, Mac};
use hyper::header::HeaderMap;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub(crate) fn basic(secret: &str) -> String {
    format!("Basic {}", STANDARD.encode(format!("opencode:{secret}")))
}

fn session_token_valid(token: &str, password: &str) -> bool {
    (|| -> Option<bool> {
        let (expires, signature) = token.split_once('.')?;
        if !expires.bytes().all(|byte| byte.is_ascii_digit()) {
            return Some(false);
        }
        let expiry: u64 = expires.parse().ok()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        if expiry <= now {
            return Some(false);
        }
        let mut key_mac = HmacSha256::new_from_slice(password.as_bytes()).ok()?;
        key_mac.update(b"opencode-session-v1");
        let key = key_mac.finalize().into_bytes();
        let mut mac = HmacSha256::new_from_slice(&key).ok()?;
        mac.update(expires.as_bytes());
        let expected = mac.finalize().into_bytes();
        let actual = URL_SAFE_NO_PAD.decode(signature).ok()?;
        Some(expected.as_slice() == actual.as_slice())
    })()
    .unwrap_or(false)
}

pub(crate) fn authorized(headers: &HeaderMap, password: &str) -> bool {
    let Some(value) = headers.get("authorization") else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let Some(encoded) = value.strip_prefix("Basic ") else {
        return false;
    };
    let Ok(decoded) = STANDARD.decode(encoded) else {
        return false;
    };
    let Ok(text) = String::from_utf8(decoded) else {
        return false;
    };
    let Some((username, secret)) = text.split_once(':') else {
        return false;
    };
    username == "opencode" && (secret == password || session_token_valid(secret, password))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header::HeaderValue;

    #[test]
    fn basic_header_encodes_username_and_secret() {
        assert_eq!(basic("secret"), "Basic b3BlbmNvZGU6c2VjcmV0");
    }

    #[test]
    fn signed_session_tokens_validate_and_expire() {
        let password = "pw";
        let expires = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 60)
            .to_string();
        let mut key_mac = HmacSha256::new_from_slice(password.as_bytes()).unwrap();
        key_mac.update(b"opencode-session-v1");
        let key = key_mac.finalize().into_bytes();
        let mut mac = HmacSha256::new_from_slice(&key).unwrap();
        mac.update(expires.as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        let token = format!("{expires}.{signature}");

        assert!(session_token_valid(&token, password));
        assert!(!session_token_valid(&token, "other"));
        assert!(!session_token_valid(&format!("0.{signature}"), password));
        assert!(!session_token_valid("not-a-number.sig", password));
        assert!(!session_token_valid("broken", password));

        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_str(&basic(&token)).unwrap(),
        );
        assert!(authorized(&headers, password));
    }

    #[test]
    fn authorization_accepts_password_and_rejects_others() {
        let password = "pw";
        let mut headers = HeaderMap::new();
        assert!(!authorized(&headers, password));
        headers.insert(
            "authorization",
            HeaderValue::from_str(&basic(password)).unwrap(),
        );
        assert!(authorized(&headers, password));
        headers.insert(
            "authorization",
            HeaderValue::from_str(&basic("wrong")).unwrap(),
        );
        assert!(!authorized(&headers, password));
        headers.insert("authorization", HeaderValue::from_static("Bearer token"));
        assert!(!authorized(&headers, password));
    }
}
