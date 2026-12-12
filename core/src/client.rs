use crate::api::ClientConfig;
use crate::cookies;
use crate::errors::LinkedInError;
use crate::headers::create_headers;
use log::{debug, info};
use reqwest::blocking::Client;
use std::sync::Arc;

pub(crate) fn is_auth_redirect_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/login")
        || lower.contains("/checkpoint")
        || lower.contains("/authwall")
        || lower == "/uas"
        || lower.starts_with("/uas/")
}

pub(crate) fn is_auth_redirect_location(location: &str) -> bool {
    let parsed = url::Url::parse(location).or_else(|_| {
        if location.starts_with("//") {
            url::Url::parse(&format!("https:{location}"))
        } else {
            Err(url::ParseError::RelativeUrlWithoutBase)
        }
    });
    match parsed {
        Ok(url) => is_auth_redirect_path(url.path()),
        Err(_) => {
            let path = location.split(['?', '#']).next().unwrap_or(location);
            is_auth_redirect_path(path)
        }
    }
}

/// Builds a synchronous `reqwest` client configured with cookies, headers,
/// optional proxy, and a selective redirect policy that halts on auth challenges.
pub(crate) fn new_client(config: &ClientConfig) -> Result<Client, LinkedInError> {
    info!(
        "Initializing new synchronous LinkedIn client (cookie profile: '{}')",
        config.browser
    );

    debug!("Loading cookies for browser '{}'...", config.browser);

    let (jar, csrf_token) = cookies::new(config.browser, &config.cookie_source)?;

    debug!("Generating HTTP headers...");

    let headers = create_headers(&csrf_token, config.user_agent.as_deref())?;

    debug!("HTTP headers generated.");

    let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if is_auth_redirect_path(attempt.url().path()) {
            // Stop immediately: reqwest returns the 3xx response with `Location`,
            // which `verify_success` classifies as `LinkedInError::SessionExpired`.
            attempt.stop()
        } else if attempt.previous().len() >= 10 {
            attempt.error("too many redirects")
        } else {
            // Legitimate redirect (e.g., URL rename or 307/308): follow it.
            attempt.follow()
        }
    });

    // Use a plain synchronous reqwest::blocking::Client without browser impersonation.
    let mut builder = Client::builder()
        .default_headers(headers)
        .cookie_provider(Arc::new(jar))
        .redirect(redirect_policy)
        .timeout(std::time::Duration::from_secs(20));

    if let Some(raw) = config
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        builder = builder.proxy(reqwest::Proxy::all(raw)?);
    }

    let client = builder.build()?;

    info!("LinkedIn client created successfully.");

    Ok(client)
}
