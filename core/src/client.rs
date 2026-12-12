use crate::api::ClientConfig;
use crate::cookies;
use crate::errors::LinkedInError;
use crate::headers::create_headers;
use log::{debug, info};
use reqwest::blocking::Client;
use std::sync::Arc;

/// Builds a synchronous `reqwest` client configured with extracted cookies and default headers.
///
/// Note: `config.browser` is now used solely to locate local browser cookies; TLS/HTTP
/// browser impersonation and User-Agent emulation have been removed.
pub(crate) fn new_client(config: &ClientConfig) -> Result<Client, LinkedInError> {
    info!(
        "Initializing new synchronous LinkedIn client (cookie profile: '{}')",
        config.browser
    );

    debug!("Loading cookies for browser '{}'...", config.browser);

    let (jar, csrf_token) = cookies::new(config.browser, &config.cookie_source)?;

    debug!("Generating HTTP headers...");

    let headers = create_headers(&csrf_token)?;

    debug!("HTTP headers generated.");

    // Use a plain synchronous reqwest::blocking::Client without browser impersonation.
    let client = Client::builder()
        .default_headers(headers)
        .cookie_provider(Arc::new(jar))
        .timeout(std::time::Duration::from_secs(20))
        .build()?;

    info!("LinkedIn client created successfully.");

    Ok(client)
}
