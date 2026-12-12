use crate::errors::LinkedInError;
use log::debug;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, CONNECTION, HeaderMap, HeaderValue, USER_AGENT};

/// Creates HeaderMap with static headers, dynamic CSRF token, and optional User-Agent.
pub(crate) fn create_headers(
    csrf_token: &str,
    user_agent: Option<&str>,
) -> Result<HeaderMap, LinkedInError> {
    let mut headers_map = HeaderMap::with_capacity(5);

    headers_map.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers_map.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.5"));
    headers_map.insert(CONNECTION, HeaderValue::from_static("keep-alive"));

    inject_csrf_token_into_headers(&mut headers_map, csrf_token)?;

    if let Some(ua) = user_agent.map(str::trim).filter(|s| !s.is_empty()) {
        headers_map.insert(USER_AGENT, HeaderValue::try_from(ua)?);
    }

    Ok(headers_map)
}

/// Utility function to inject dynamic CSRF token.
pub(crate) fn inject_csrf_token_into_headers(
    headers_map: &mut HeaderMap,
    csrf_token: &str,
) -> Result<(), LinkedInError> {
    debug!("Injecting dynamic csrf-token into headers.");

    // try_from is used because token comes from an external source (cookies)
    // and must be validated to ensure it contains no illegal characters.
    let mut val = HeaderValue::try_from(csrf_token)?;
    val.set_sensitive(true);
    headers_map.insert("csrf-token", val);

    debug!("csrf-token successfully injected.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_headers_contains_required_fields() {
        let token = "ajax:123456";
        let headers = create_headers(token, None).unwrap();

        assert_eq!(headers.get(ACCEPT).unwrap(), "application/json");
        assert_eq!(headers.get(ACCEPT_LANGUAGE).unwrap(), "en-US,en;q=0.5");
        assert_eq!(headers.get(CONNECTION).unwrap(), "keep-alive");
        let csrf = headers.get("csrf-token").unwrap();
        assert_eq!(csrf, token);
        assert!(csrf.is_sensitive());
        assert!(headers.get(USER_AGENT).is_none());
    }

    #[test]
    fn test_create_headers_user_agent_handling() {
        let headers = create_headers("ajax:123456", Some("  MyUA/1.0  ")).unwrap();
        assert_eq!(headers.get(USER_AGENT).unwrap(), "MyUA/1.0");

        let blank_ua_headers = create_headers("ajax:123456", Some("   ")).unwrap();
        assert!(blank_ua_headers.get(USER_AGENT).is_none());

        let invalid = create_headers("ajax:123456", Some("Bad\r\nUA"));
        assert!(matches!(invalid, Err(LinkedInError::InvalidHeaderValue(_))));
    }
}
