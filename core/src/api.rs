//! Core LinkedIn API client and configuration definitions.
//!
//! Provides [`Linkedin`] as the root entry point, [`ClientConfig`] to configure
//! browsers and evasions, and sub-clients in dedicated namespace modules.

use crate::errors::{ClientConfigError, HttpApiError, LinkedInError, UrlError};
use crate::models::identifiers::ProfileId;
use log::debug;
use rand::Rng;
use reqwest::blocking::Client;
use serde::Serialize;
use std::fmt;
use std::ops::{Bound, RangeBounds, RangeInclusive};
use std::path::PathBuf;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use url::Url;

pub mod account;
pub mod connections;
pub mod messaging;
pub mod people;
pub mod posts;
pub mod search;

const DEFAULT_EVASION_RANGE_IN_SECONDS: RangeInclusive<f64> = 1.0..=3.0;

/// Handles request spacing and concurrency to avoid LinkedIn anti-bot detection.
///
/// Guarantees that requests execute synchronously with a randomized delay within
/// `delay_range` and that at most one request is in-flight on the network at any time.
pub struct EvasionThrottler {
    /// Ensures that only one HTTP request travels on the wire at a time
    transport_lock: Mutex<()>,
    /// Shared clock to reserve the next slot (ultra-short critical section)
    timeline_cursor: Mutex<Instant>,
    delay_range: Option<RangeInclusive<f64>>,
    #[cfg(test)]
    closed: AtomicBool,
}

impl EvasionThrottler {
    /// Creates a new throttler with the optional evasion delay range in seconds.
    pub fn new(delay_range: Option<RangeInclusive<f64>>) -> Self {
        Self {
            transport_lock: Mutex::new(()),
            timeline_cursor: Mutex::new(Instant::now()),
            delay_range,
            #[cfg(test)]
            closed: AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// Waits for the next start slot. Call this only while holding the transport lock.
    ///
    /// The clock is advanced when the request can actually start, not when it joins
    /// the queue. Otherwise a slow response consumes the queued requests' delays.
    pub fn wait_evasion_delay(&self) -> Result<(), LinkedInError> {
        if let Some(range) = &self.delay_range {
            let scheduled_time = {
                // Safe poisoning handling: retrieve data even in case of poison
                let mut cursor = self
                    .timeline_cursor
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());

                let now = Instant::now();
                // If inactive, restart from "now", otherwise continue from cursor
                let base_time = (*cursor).max(now);

                // EvasionThrottler is public, so callers may bypass ClientConfig's
                // setter. Validate before sampling or converting to avoid a panic.
                validate_delay_range(range)?;
                let random_secs = rand::rng().random_range(range.clone());
                let delay =
                    Duration::try_from_secs_f64(random_secs).map_err(|_| invalid_delay(range))?;

                // checked_add also protects platforms whose Instant range is narrower
                // than Duration's. Invalid input must remain a recoverable error.
                *cursor = base_time
                    .checked_add(delay)
                    .ok_or_else(|| invalid_delay(range))?;
                base_time
            }; // Release the clock mutex before sleeping; the transport lock
            // still prevents another queued request from reserving an early slot.

            // Synchronous sleep replaces tokio::time::sleep_until; in PyO3 bindings,
            // callers detach from the GIL before entering network/throttled code.
            let remaining = scheduled_time.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                std::thread::sleep(remaining);
            }
        }

        Ok(())
    }

    /// Acquires mutual exclusion on synchronous HTTP transport before waiting for a start slot.
    pub fn acquire_transport(&self) -> Result<MutexGuard<'_, ()>, LinkedInError> {
        #[cfg(test)]
        if self.closed.load(Ordering::SeqCst) {
            return Err(LinkedInError::Api(
                "Throttler transport lock was closed".into(),
            ));
        }
        Ok(self
            .transport_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    /// Acquires and spaces one request, returning a guard to keep until its body is read.
    pub fn acquire_request(&self) -> Result<MutexGuard<'_, ()>, LinkedInError> {
        // Keeping the mutex guard across the wait couples scheduling to real transport
        // availability. Dropping the guard on error or completion releases the lock.
        let permit = self.acquire_transport()?;
        self.wait_evasion_delay()?;
        Ok(permit)
    }
}

fn invalid_delay(range: &RangeInclusive<f64>) -> LinkedInError {
    ClientConfigError::InvalidEvasionDelay {
        min: *range.start(),
        max: *range.end(),
    }
    .into()
}

fn validate_delay_range(range: &RangeInclusive<f64>) -> Result<(), LinkedInError> {
    let (min, max) = (*range.start(), *range.end());
    if !min.is_finite() || !max.is_finite() || min < 0.0 || min > max {
        return Err(invalid_delay(range));
    }
    let duration = Duration::try_from_secs_f64(max).map_err(|_| invalid_delay(range))?;
    if Instant::now().checked_add(duration).is_none() {
        return Err(invalid_delay(range));
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) enum RequestType {
    ApiRequest,
}

/// Origin of authentication cookies for the LinkedIn session.
#[derive(Clone)]
pub enum CookieSource {
    /// Automatically extracts cookies from the local desktop browser.
    Auto,
    /// Manually specifies the `li_at` and `JSESSIONID` cookie strings.
    Manual { li_at: String, jsessionid: String },
    /// Loads cookies from a text file formatted in the Netscape standard format.
    NetscapeFile(PathBuf),
}

impl fmt::Debug for CookieSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CookieSource::Auto => {
                write!(f, "Auto")
            }
            CookieSource::Manual { .. } => f
                .debug_struct("Manual")
                .field("li_at", &"<REDACTED>")
                .field("jsessionid", &"<REDACTED>")
                .finish(),
            CookieSource::NetscapeFile(path) => f.debug_tuple("NetscapeFile").field(path).finish(),
        }
    }
}

/// Supported desktop web browsers for local session cookie extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Browser {
    /// Google Chrome
    Chrome,
    /// Mozilla Firefox
    Firefox,
    /// Microsoft Edge
    Edge,
    /// Apple Safari (macOS only)
    Safari,
    /// Brave Browser
    Brave,
    /// Chromium
    Chromium,
}

impl std::fmt::Display for Browser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Browser::Chrome => "chrome",
            Browser::Firefox => "firefox",
            Browser::Edge => "edge",
            Browser::Safari => "safari",
            Browser::Brave => "brave",
            Browser::Chromium => "chromium",
        };
        write!(f, "{}", s)
    }
}

/// Configuration options for initializing a [`Linkedin`] client instance.
#[derive(Clone)]
pub struct ClientConfig {
    /// Target browser for automatic cookie extraction.
    pub browser: Browser,
    /// Origin of authentication cookies.
    pub cookie_source: CookieSource,
    /// Optional randomized delay range (in seconds) between outgoing HTTP requests.
    pub evasion_delay: Option<RangeInclusive<f64>>,
    /// Optional HTTP or SOCKS5 proxy URL (may contain credentials; redacted in `Debug`).
    pub proxy_url: Option<String>,
    /// Optional custom `User-Agent` header sent on all requests.
    pub user_agent: Option<String>,
    /// Optional base URL overriding `https://www.linkedin.com/voyager/api` (without trailing `/`).
    pub api_base_url: Option<String>,
}

impl fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientConfig")
            .field("browser", &self.browser)
            .field("cookie_source", &self.cookie_source)
            .field("evasion_delay", &self.evasion_delay)
            .field("proxy_url", &self.proxy_url.as_ref().map(|_| "<REDACTED>"))
            .field("user_agent", &self.user_agent)
            .field("api_base_url", &self.api_base_url)
            .finish()
    }
}

impl ClientConfig {
    /// Creates a new configuration with default settings for the specified browser.
    ///
    /// Defaults to [`CookieSource::Auto`] and a randomized evasion delay between 1.0 and 3.0 seconds.
    pub fn new(browser: Browser) -> Self {
        Self {
            browser,
            cookie_source: CookieSource::Auto,
            evasion_delay: Some(DEFAULT_EVASION_RANGE_IN_SECONDS),
            proxy_url: None,
            user_agent: None,
            api_base_url: None,
        }
    }

    /// Creates a new configuration using manually provided `li_at` and `JSESSIONID` cookies.
    ///
    /// No local browser profile is read.
    pub fn from_manual_cookies(li_at: impl Into<String>, jsessionid: impl Into<String>) -> Self {
        Self::new(Browser::Firefox).with_manual_cookies(li_at, jsessionid)
    }

    /// Creates a new configuration loading cookies from a Netscape-format cookies file.
    ///
    /// No local browser profile is read.
    pub fn from_cookies_file(path: impl Into<PathBuf>) -> Self {
        Self::new(Browser::Firefox).with_cookies_file(path)
    }

    /// Configures a randomized delay range in seconds applied before each outgoing request.
    ///
    /// Bounds must be finite, non-negative, and satisfy `start <= end`.
    ///
    /// # Errors
    ///
    /// Returns [`LinkedInError::Config`] if bounds are negative, non-finite, or reversed.
    pub fn with_evasion_delay_in_seconds<T>(
        mut self,
        delay: impl RangeBounds<T>,
    ) -> Result<Self, LinkedInError>
    where
        T: Into<f64> + Copy,
    {
        let start = match delay.start_bound() {
            Bound::Included(&value) | Bound::Excluded(&value) => value.into(),
            Bound::Unbounded => 0.0,
        };

        let end = match delay.end_bound() {
            Bound::Included(&value) | Bound::Excluded(&value) => value.into(),
            Bound::Unbounded => 60.0,
        };

        if !start.is_finite() || !end.is_finite() {
            return Err(LinkedInError::Config(
                ClientConfigError::InvalidEvasionDelay {
                    min: start,
                    max: end,
                },
            ));
        }

        if start < 0.0 || end < 0.0 {
            return Err(LinkedInError::Config(
                ClientConfigError::InvalidEvasionDelay {
                    min: start,
                    max: end,
                },
            ));
        }

        if start > end {
            return Err(LinkedInError::Config(
                ClientConfigError::InvalidEvasionDelay {
                    min: start,
                    max: end,
                },
            ));
        }

        // A finite f64 is not necessarily representable as a Duration or Instant.
        validate_delay_range(&(start..=end))?;
        self.evasion_delay = Some(start..=end);

        Ok(self)
    }

    /// Disables the evasion delay between requests.
    pub fn without_evasion_delay(mut self) -> Self {
        self.evasion_delay = None;
        self
    }

    /// Manually provides the `li_at` and `JSESSIONID` cookies instead of extracting from a browser.
    pub fn with_manual_cookies(
        mut self,
        li_at: impl Into<String>,
        jsessionid: impl Into<String>,
    ) -> Self {
        self.cookie_source = CookieSource::Manual {
            li_at: li_at.into(),
            jsessionid: jsessionid.into(),
        };
        self
    }

    /// Configures loading cookies from an exported text file in Netscape standard format.
    pub fn with_cookies_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.cookie_source = CookieSource::NetscapeFile(path.into());
        self
    }

    /// Configures an HTTP or SOCKS5 proxy URL for all requests (empty/blank values clear it).
    pub fn with_proxy(mut self, proxy_url: impl Into<String>) -> Self {
        let raw = proxy_url.into();
        let trimmed = raw.trim();
        self.proxy_url = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        };
        self
    }

    /// Configures a custom `User-Agent` header for all requests (empty/blank values clear it).
    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        let raw = user_agent.into();
        let trimmed = raw.trim();
        self.user_agent = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        };
        self
    }

    /// Overrides the Voyager API base URL (trailing slashes are stripped; empty values reset to default).
    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        let raw = base_url.into();
        let normalized = raw.trim().trim_end_matches('/');
        self.api_base_url = if normalized.is_empty() {
            None
        } else {
            Some(normalized.to_owned())
        };
        self
    }
}

/// Primary client for interacting with the LinkedIn Voyager API.
///
/// Provides a modular namespace architecture with sub-clients for
/// account details, connections, messaging, people, posts, and search.
pub struct Linkedin {
    pub(crate) client: Client,
    pub(crate) config: ClientConfig,
    // Standard OnceLock paired with a Mutex ensures single-flight lazy URN lookup
    // while keeping failed initialization retryable on stable Rust.
    pub(crate) profile_urn: OnceLock<ProfileId>,
    pub(crate) profile_urn_lock: Mutex<()>,
    pub(crate) throttler: EvasionThrottler,
}

impl Linkedin {
    pub(crate) const MAX_REPEATED_REQUESTS: usize = 200;
    pub(crate) const LINKEDIN_API_URL: &str = "https://www.linkedin.com/voyager/api";

    /// Creates a new LinkedIn client using default configuration for the specified browser.
    ///
    /// # Errors
    ///
    /// Returns [`LinkedInError`] if cookie extraction or HTTP client initialization fails.
    pub fn new(browser: Browser) -> Result<Self, LinkedInError> {
        Self::with_config(ClientConfig::new(browser))
    }

    /// Creates a new LinkedIn client with custom configuration.
    ///
    /// # Errors
    ///
    /// Returns [`LinkedInError`] if cookie extraction or HTTP client initialization fails.
    pub fn with_config(config: ClientConfig) -> Result<Self, LinkedInError> {
        // Public configuration fields can be assigned directly. Validate again at
        // this boundary, before loading cookies or building any network resources.
        if let Some(range) = &config.evasion_delay {
            validate_delay_range(range)?;
        }
        Ok(Self {
            client: crate::client::new_client(&config)?,
            throttler: EvasionThrottler::new(config.evasion_delay.clone()),
            config,
            profile_urn: OnceLock::new(),
            profile_urn_lock: Mutex::new(()),
        })
    }

    /// Returns a reference to the client configuration.
    #[inline]
    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    /// Retrieves the authenticated user's profile URN, fetching it lazily from the API if not already cached.
    ///
    /// # Errors
    ///
    /// Returns [`LinkedInError`] if the profile request fails or cannot be parsed.
    pub fn get_or_fetch_urn(&self) -> Result<&ProfileId, LinkedInError> {
        if let Some(urn) = self.profile_urn.get() {
            return Ok(urn);
        }

        let _guard = self
            .profile_urn_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(urn) = self.profile_urn.get() {
            return Ok(urn);
        }

        debug!("Your own URN is not present. Fetching it.");
        let profile = self.account().get_my_profile()?;
        let _ = self.profile_urn.set(profile.profile_urn);
        Ok(self
            .profile_urn
            .get()
            .expect("profile_urn must be initialized right after set"))
    }

    /// Returns a sub-client for account-related operations (profile info, view stats).
    pub fn account(&self) -> account::AccountClient<'_> {
        account::AccountClient(self)
    }

    /// Returns a sub-client for connection operations (invitations, requests, removals).
    pub fn connections(&self) -> connections::ConnectionsClient<'_> {
        connections::ConnectionsClient(self)
    }

    /// Returns a sub-client for messaging operations (conversations, direct & group messages).
    pub fn messaging(&self) -> messaging::MessagingClient<'_> {
        messaging::MessagingClient(self)
    }

    /// Returns a sub-client for people operations (public profiles, network info, follow).
    pub fn people(&self) -> people::PeopleClient<'_> {
        people::PeopleClient(self)
    }

    /// Returns a sub-client for post operations (publishing, reactions).
    pub fn posts(&self) -> posts::PostsClient<'_> {
        posts::PostsClient(self)
    }

    /// Returns a sub-client for search operations (people search by criteria or URL).
    pub fn search(&self) -> search::SearchClient<'_> {
        search::SearchClient(self)
    }

    pub(crate) fn build_url(&self, uri: &str, request_type: RequestType) -> String {
        let base = self
            .config
            .api_base_url
            .as_deref()
            .map(|s| s.trim().trim_end_matches('/'))
            .filter(|s| !s.is_empty())
            .unwrap_or(Self::LINKEDIN_API_URL);
        match request_type {
            RequestType::ApiRequest => format!("{base}{uri}"),
        }
    }

    fn execute_request(
        &self,
        request: reqwest::blocking::RequestBuilder,
    ) -> Result<ApiResponse, LinkedInError> {
        // The guard covers both spacing and response reading. Reserving a slot
        // before taking the lock would allow queued requests to depart in a burst.
        let _transport_permit = self.throttler.acquire_request()?;
        let started = Instant::now();

        let response = request.send()?;
        let status = response.status();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let bytes = response.bytes()?;

        // Status, duration and byte counts are useful diagnostics without exposing
        // cookies, query filters, invitation secrets, or message contents.
        debug!(
            "HTTP response: status={}, elapsed={:?}, bytes={}",
            status,
            started.elapsed(),
            bytes.len()
        );
        Ok(ApiResponse {
            status,
            location,
            bytes,
        })
    }

    /// Merges serializable parameters into a URL without overwriting existing query strings.
    fn append_query_params<P: Serialize + ?Sized>(
        url: &mut Url,
        params: Option<&P>,
    ) -> Result<(), LinkedInError> {
        let Some(p) = params else {
            return Ok(());
        };

        let query_string = serde_urlencoded::to_string(p).map_err(UrlError::from)?;
        if query_string.is_empty() {
            return Ok(());
        }

        match url.query() {
            Some(existing) if !existing.is_empty() => {
                let mut combined = String::with_capacity(existing.len() + 1 + query_string.len());
                combined.push_str(existing);
                combined.push('&');
                combined.push_str(&query_string);
                url.set_query(Some(&combined));
            }
            _ => {
                url.set_query(Some(&query_string));
            }
        }

        Ok(())
    }

    pub(crate) fn _fetch<T: Serialize + ?Sized>(
        &self,
        uri: &str,
        params: Option<&T>,
        request_type: RequestType,
    ) -> Result<ApiResponse, LinkedInError> {
        let mut parsed_url =
            Url::parse(&self.build_url(uri, request_type)).map_err(UrlError::from)?;

        Self::append_query_params(&mut parsed_url, params)?;
        let url_str = parsed_url.as_str();
        log_request("GET", 0);

        let request = self.client.get(url_str);
        self.execute_request(request)
    }

    pub(crate) fn _post<B: Serialize + ?Sized, P: Serialize + ?Sized>(
        &self,
        uri: &str,
        body: Option<&B>,
        params: Option<&P>,
        request_type: RequestType,
    ) -> Result<ApiResponse, LinkedInError> {
        let mut parsed_url =
            Url::parse(&self.build_url(uri, request_type)).map_err(UrlError::from)?;

        Self::append_query_params(&mut parsed_url, params)?;

        let url_str = parsed_url.as_str();
        let mut request = self.client.post(url_str);

        if let Some(b) = body {
            let json_bytes = serde_json::to_vec(b)?;

            // Payloads may contain invitation secrets and private text. Logging
            // only their size makes the default safe even when DEBUG is enabled.
            log_request("POST", json_bytes.len());

            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(json_bytes);
        } else {
            log_request("POST", 0);
        }

        self.execute_request(request)
    }

    pub(crate) fn _post_raw<P: Serialize + ?Sized>(
        &self,
        uri: &str,
        raw_body: String,
        params: Option<&P>,
        request_type: RequestType,
    ) -> Result<ApiResponse, LinkedInError> {
        let mut parsed_url =
            Url::parse(&self.build_url(uri, request_type)).map_err(UrlError::from)?;

        Self::append_query_params(&mut parsed_url, params)?;
        let url_str = parsed_url.as_str();
        // Raw payloads follow the same policy as serialized JSON. Do not log the
        // URL either: its query may contain personal search criteria or identifiers.
        log_request("POST", raw_body.len());

        let request = self
            .client
            .post(url_str)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(raw_body);

        self.execute_request(request)
    }
}

// This deliberately accepts no URL or body text: future callers cannot accidentally
// leak sensitive values while adding transport diagnostics.
fn log_request(method: &'static str, body_bytes: usize) {
    debug!("HTTP {} request: body_bytes={}", method, body_bytes);
}

pub(crate) struct ApiResponse {
    pub status: reqwest::StatusCode,
    pub location: Option<String>,
    pub bytes: bytes::Bytes,
}

impl ApiResponse {
    pub fn json<'a, T: serde::Deserialize<'a>>(&'a self) -> Result<T, LinkedInError> {
        serde_json::from_slice(&self.bytes).map_err(LinkedInError::from)
    }
}

pub(crate) trait ResponseExt {
    fn verify_success<D>(self, error_context: D) -> Result<Self, LinkedInError>
    where
        Self: Sized,
        D: std::fmt::Display;
}

impl ResponseExt for ApiResponse {
    fn verify_success<D: std::fmt::Display>(self, error_context: D) -> Result<Self, LinkedInError> {
        if self.status == reqwest::StatusCode::UNAUTHORIZED
            || self.status == reqwest::StatusCode::FORBIDDEN
        {
            return Err(LinkedInError::SessionExpired {
                status: self.status,
                location: self.location,
            });
        }

        if self.status.is_redirection() {
            if self
                .location
                .as_deref()
                .is_some_and(crate::client::is_auth_redirect_location)
            {
                return Err(LinkedInError::SessionExpired {
                    status: self.status,
                    location: self.location,
                });
            }
            return Err(HttpApiError {
                status: self.status,
                context: error_context.to_string(),
            }
            .into());
        }

        if self.status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(LinkedInError::RateLimited {
                context: error_context.to_string(),
            });
        }

        if self.status.is_success() {
            Ok(self)
        } else {
            Err(HttpApiError {
                status: self.status,
                context: error_context.to_string(),
            }
            .into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_append_query_params_preserves_existing_query() {
        let mut url = Url::parse(
            "https://www.linkedin.com/voyager/api/graphql?queryId=test&variables=(foo:bar)",
        )
        .unwrap();
        let extra_params = [("count", "10"), ("start", "0")];

        Linkedin::append_query_params(&mut url, Some(&extra_params)).unwrap();

        assert_eq!(
            url.as_str(),
            "https://www.linkedin.com/voyager/api/graphql?queryId=test&variables=(foo:bar)&count=10&start=0"
        );
    }

    #[test]
    fn test_append_query_params_on_clean_url() {
        let mut url = Url::parse("https://www.linkedin.com/voyager/api/me").unwrap();
        let params = [("action", "test")];

        Linkedin::append_query_params(&mut url, Some(&params)).unwrap();

        assert_eq!(
            url.as_str(),
            "https://www.linkedin.com/voyager/api/me?action=test"
        );
    }

    #[test]
    fn test_append_query_params_none_does_not_mutate() {
        let original = "https://www.linkedin.com/voyager/api/graphql?queryId=test";
        let mut url = Url::parse(original).unwrap();

        Linkedin::append_query_params::<()>(&mut url, None).unwrap();

        assert_eq!(url.as_str(), original);
    }

    #[test]
    fn evasion_delay_rejects_negative_values() {
        let result = ClientConfig::new(Browser::Firefox).with_evasion_delay_in_seconds(-1.0..=2.0);
        assert!(matches!(
            result,
            Err(LinkedInError::Config(
                ClientConfigError::InvalidEvasionDelay { .. }
            ))
        ));
    }

    #[test]
    fn evasion_delay_rejects_reversed_range() {
        let result = ClientConfig::new(Browser::Firefox).with_evasion_delay_in_seconds(5.0..=2.0);
        assert!(matches!(
            result,
            Err(LinkedInError::Config(
                ClientConfigError::InvalidEvasionDelay { .. }
            ))
        ));
    }

    #[test]
    fn evasion_delay_rejects_non_finite_values() {
        for (min, max) in [(f64::NAN, 2.0), (1.0, f64::NAN), (f64::INFINITY, 2.0)] {
            let result =
                ClientConfig::new(Browser::Firefox).with_evasion_delay_in_seconds(min..=max);
            assert!(matches!(
                result,
                Err(LinkedInError::Config(
                    ClientConfigError::InvalidEvasionDelay { .. }
                ))
            ));
        }
    }

    #[test]
    fn evasion_delay_accepts_valid_range() {
        let config = ClientConfig::new(Browser::Firefox)
            .with_evasion_delay_in_seconds(1.5..=3.0)
            .unwrap();
        assert_eq!(config.evasion_delay, Some(1.5..=3.0));
    }

    #[test]
    fn client_config_builders_normalize_blank_values_and_trailing_slashes() {
        let config = ClientConfig::from_manual_cookies("li", "js")
            .with_proxy("   ")
            .with_user_agent("  ")
            .with_api_base_url("http://127.0.0.1:8080/voyager/api///");
        assert_eq!(config.proxy_url, None);
        assert_eq!(config.user_agent, None);
        assert_eq!(
            config.api_base_url.as_deref(),
            Some("http://127.0.0.1:8080/voyager/api")
        );

        let cleared = config.with_api_base_url("  /  ");
        assert_eq!(cleared.api_base_url, None);
    }

    #[test]
    fn verify_success_treats_non_auth_redirect_as_http_error() {
        for location in [
            Some("https://www.linkedin.com/voyager/api/v2".to_string()),
            None,
        ] {
            let resp = ApiResponse {
                status: reqwest::StatusCode::FOUND,
                location,
                bytes: bytes::Bytes::new(),
            };
            let err = resp.verify_success("redirect test").err().unwrap();
            assert!(
                matches!(err, LinkedInError::Http(HttpApiError { status, .. }) if status == reqwest::StatusCode::FOUND)
            );
        }
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn slow_transport_does_not_consume_queued_request_spacing() {
        let throttler = Arc::new(EvasionThrottler::new(Some(0.05..=0.05)));
        let first = throttler.acquire_request().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut queued = Vec::new();
        for _ in 0..2 {
            let throttler = throttler.clone();
            let tx = tx.clone();
            queued.push(std::thread::spawn(move || {
                tx.send(()).unwrap();
                let _permit = throttler.acquire_request().unwrap();
                Instant::now()
            }));
        }
        rx.recv().unwrap();
        rx.recv().unwrap();
        // Simulate a response taking longer than both previously reserved slots.
        std::thread::sleep(Duration::from_millis(150));
        drop(first);
        let second = queued.remove(0).join().unwrap();
        let third = queued.remove(0).join().unwrap();
        let gap = if third >= second {
            third.duration_since(second)
        } else {
            second.duration_since(third)
        };
        assert!(gap >= Duration::from_millis(40), "unexpected gap: {gap:?}");
    }

    #[test]
    fn directly_constructed_invalid_throttler_returns_error_instead_of_panicking() {
        for range in [f64::NAN..=1.0, -1.0..=2.0, 2.0..=1.0, f64::MAX..=f64::MAX] {
            let throttler = EvasionThrottler::new(Some(range));
            assert!(matches!(
                throttler.acquire_request(),
                Err(LinkedInError::Config(_))
            ));
            // Returning an error must also release the transport lock.
            assert!(throttler.transport_lock.try_lock().is_ok());
        }
    }

    #[test]
    fn unrepresentable_delay_is_rejected_at_both_configuration_boundaries() {
        assert!(
            ClientConfig::new(Browser::Firefox)
                .with_evasion_delay_in_seconds(f64::MAX..=f64::MAX)
                .is_err()
        );
        let mut config = ClientConfig::new(Browser::Firefox);
        config.evasion_delay = Some(-1.0..=1.0);
        // Cookie extraction must not even run for an invalid direct assignment.
        assert!(matches!(
            Linkedin::with_config(config),
            Err(LinkedInError::Config(_))
        ));
    }

    struct CapturedLogs(Mutex<Vec<String>>);
    static LOGS: CapturedLogs = CapturedLogs(Mutex::new(Vec::new()));
    impl log::Log for CapturedLogs {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.target().starts_with("leankedin_park::api")
        }
        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                self.0.lock().unwrap().push(record.args().to_string());
            }
        }
        fn flush(&self) {}
    }

    #[test]
    fn request_logs_never_include_queries_or_serialized_payloads() {
        log::set_logger(&LOGS).unwrap();
        log::set_max_level(log::LevelFilter::Debug);
        let client = Linkedin {
            client: Client::builder().build().unwrap(),
            config: ClientConfig::new(Browser::Firefox),
            profile_urn: OnceLock::new(),
            profile_urn_lock: Mutex::new(()),
            throttler: EvasionThrottler::new(None),
        };
        // Close the transport before executing: real request-building and logging
        // run, but no request can ever reach the network or use browser cookies.
        client.throttler.close();
        let payload = serde_json::json!({"message": "PRIVATE_MESSAGE_SENTINEL", "invitationSharedSecret": "SECRET_SENTINEL"});
        assert!(
            client
                ._post::<_, ()>(
                    "/test?filter=QUERY_SENTINEL",
                    Some(&payload),
                    None,
                    RequestType::ApiRequest
                )
                .is_err()
        );
        assert!(
            client
                ._post_raw::<()>(
                    "/test?filter=QUERY_SENTINEL",
                    payload.to_string(),
                    None,
                    RequestType::ApiRequest
                )
                .is_err()
        );
        assert!(
            client
                ._fetch::<()>("/test?filter=QUERY_SENTINEL", None, RequestType::ApiRequest)
                .is_err()
        );
        let output = LOGS.0.lock().unwrap().join("\n");
        assert!(output.contains("HTTP POST request: body_bytes="));
        assert!(output.contains("HTTP GET request:"));
        for sensitive in [
            "PRIVATE_MESSAGE_SENTINEL",
            "SECRET_SENTINEL",
            "QUERY_SENTINEL",
        ] {
            assert!(
                !output.contains(sensitive),
                "sensitive input leaked into logs"
            );
        }
    }
}
