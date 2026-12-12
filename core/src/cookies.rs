use crate::api::{Browser, CookieSource};
use crate::errors::{ClientConfigError, CookieError, LinkedInError};
use log::{debug, info, trace};
use reqwest::Url;
use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::HeaderValue;
use std::fmt;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(all(feature = "browser-cookies", target_os = "macos"))]
use rookie::safari;
#[cfg(feature = "browser-cookies")]
use rookie::{brave, chrome, chromium, edge, firefox};

#[cfg(feature = "browser-cookies")]
const LINKEDIN_DOMAIN: &str = "linkedin.com";
const LINKEDIN_DOMAIN_FOR_MANDATORY_COOKIES: &str = ".www.linkedin.com"; // "li_at" and "JSESSIONID" cookies, this domain is only used for manually loaded cookies
const COOKIE_LI_AT: &str = "li_at";
const COOKIE_JSESSIONID: &str = "JSESSIONID";

const ESSENTIAL_COOKIES: &[&str] = &[COOKIE_LI_AT, COOKIE_JSESSIONID];
const HTTP_ONLY_PREFIX: &str = "#HttpOnly_";
const ALLOWED_LINKEDIN_DOMAINS: &[&str] = &[
    ".linkedin.com",
    "linkedin.com",
    "www.linkedin.com",
    ".www.linkedin.com",
];

#[derive(Clone)]
pub(crate) struct RawCookie {
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub expires: Option<u64>,
    pub name: String,
    pub value: String,
    pub http_only: bool,
}

impl fmt::Debug for RawCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawCookie")
            .field("domain", &self.domain)
            .field("path", &self.path)
            .field("secure", &self.secure)
            .field("expires", &self.expires)
            .field("name", &self.name)
            .field("value", &"<REDACTED>")
            .field("http_only", &self.http_only)
            .finish()
    }
}

#[cfg(feature = "browser-cookies")]
impl From<rookie::enums::Cookie> for RawCookie {
    fn from(c: rookie::enums::Cookie) -> Self {
        Self {
            domain: c.domain,
            path: c.path,
            secure: c.secure,
            expires: c.expires,
            name: c.name,
            value: c.value,
            http_only: c.http_only,
        }
    }
}

pub(crate) fn new(browser: Browser, source: &CookieSource) -> Result<(Jar, String), LinkedInError> {
    let cookies = match source {
        CookieSource::Auto => {
            info!("Trying to import cookies from browser profile: '{browser}'...");
            get_linkedin_cookies_from_browser(browser)?
        }
        CookieSource::Manual { li_at, jsessionid } => {
            info!("Using manually provided li_at and JSESSIONID cookies.");
            vec![
                RawCookie {
                    domain: LINKEDIN_DOMAIN_FOR_MANDATORY_COOKIES.to_string(),
                    path: "/".to_string(),
                    secure: true,
                    expires: None,
                    name: COOKIE_LI_AT.to_string(),
                    value: li_at.clone(),
                    http_only: true,
                },
                RawCookie {
                    domain: LINKEDIN_DOMAIN_FOR_MANDATORY_COOKIES.to_string(),
                    path: "/".to_string(),
                    secure: true,
                    expires: None,
                    name: COOKIE_JSESSIONID.to_string(),
                    value: jsessionid.clone(),
                    http_only: true,
                },
            ]
        }
        CookieSource::NetscapeFile(path) => {
            info!("Loading cookies from Netscape file: {:?}", path);
            let content = fs::read_to_string(path)?;
            parse_netscape_cookies(&content)
        }
    };

    debug!(
        "Found {} raw cookies matching '{LINKEDIN_DOMAIN_FOR_MANDATORY_COOKIES}'",
        cookies.len()
    );

    if cookies.is_empty() {
        return Err(CookieError::ZeroCookieFound.into());
    }

    validate_essential_cookies(&cookies)?;

    let csrf_token: &str =
        get_csrf_token_from_cookies_vec(&cookies).ok_or(CookieError::CantCreateCsrfToken)?;

    let jar = import_cookie_jar(&cookies)?;

    info!("Successfully loaded the cookies");

    Ok((jar, csrf_token.to_string()))
}

// Keep each cookie's original scope instead of flattening all cookies onto
// www.linkedin.com. In particular, .linkedin.com cookies also apply to uploads
// on another LinkedIn subdomain, while /voyager cookies stay on that path.
fn import_cookie_jar(cookies: &[RawCookie]) -> Result<Jar, LinkedInError> {
    let jar = Jar::default();
    let now = current_unix_timestamp();
    for cookie in cookies {
        if is_cookie_expired(cookie, now) {
            continue;
        }
        trace!(
            "Processing cookie: '{}' (Domain: {}, Path: {})",
            cookie.name, cookie.domain, cookie.path
        );
        let host = cookie.domain.trim_start_matches('.');
        let origin = Url::parse(&format!("https://{host}/"))
            .map_err(|_| LinkedInError::Api("Invalid imported cookie domain".into()))?;
        let path = if cookie.path.is_empty() {
            "/"
        } else {
            &cookie.path
        };
        let mut cookie_str = format!("{}={}; Path={}", cookie.name, cookie.value, path);
        if cookie.domain.starts_with('.') {
            cookie_str.push_str("; Domain=");
            cookie_str.push_str(&cookie.domain);
        }
        if cookie.secure {
            cookie_str.push_str("; Secure");
        }
        if cookie.http_only {
            cookie_str.push_str("; HttpOnly");
        }
        let header = HeaderValue::from_str(&cookie_str)?;
        jar.set_cookies(&mut std::iter::once(&header), &origin);
    }
    Ok(jar)
}

#[cfg(feature = "browser-cookies")]
pub(crate) fn get_linkedin_cookies_from_browser(
    browser: Browser,
) -> Result<Vec<RawCookie>, LinkedInError> {
    let domains = Some(vec![LINKEDIN_DOMAIN.to_string()]);

    debug!("Querying system keychain/database for browser: '{browser}'");

    let result = match browser {
        Browser::Brave => brave(domains),
        Browser::Chrome => chrome(domains),
        Browser::Chromium => chromium(domains),
        Browser::Edge => edge(domains),
        Browser::Firefox => firefox(domains),
        #[cfg(target_os = "macos")]
        Browser::Safari => safari(domains),
        #[cfg(not(target_os = "macos"))]
        Browser::Safari => return Err(ClientConfigError::SafariCanOnlyBeUsedOnMacOS.into()),
    }
    .map_err(|e| ClientConfigError::RookieCrate(e.to_string()))?;

    Ok(result.into_iter().map(RawCookie::from).collect())
}

#[cfg(not(feature = "browser-cookies"))]
pub(crate) fn get_linkedin_cookies_from_browser(
    _browser: Browser,
) -> Result<Vec<RawCookie>, LinkedInError> {
    Err(ClientConfigError::BrowserCookiesDisabled.into())
}

fn current_unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn is_cookie_expired(cookie: &RawCookie, now: u64) -> bool {
    matches!(cookie.expires, Some(exp) if exp > 0 && exp < now)
}

pub(crate) fn validate_essential_cookies(cookies: &[RawCookie]) -> Result<(), LinkedInError> {
    let missing_cookies: Vec<&'static str> = ESSENTIAL_COOKIES
        .iter()
        .copied()
        .filter(|&req_cookie| !cookies.has_cookie(req_cookie))
        .collect();

    if missing_cookies.len() == ESSENTIAL_COOKIES.len() {
        return Err(CookieError::MissingAllEssential(ESSENTIAL_COOKIES).into());
    } else if !missing_cookies.is_empty() {
        return Err(CookieError::MissingSomeEssential {
            cookies: missing_cookies,
        }
        .into());
    }

    let now = current_unix_timestamp();

    for &essential_name in ESSENTIAL_COOKIES {
        let has_valid = cookies
            .iter()
            .any(|c| c.name == essential_name && !is_cookie_expired(c, now));
        if !has_valid {
            return Err(CookieError::Expired(essential_name.to_string()).into());
        }
    }

    Ok(())
}

pub(crate) trait CookieSliceExt {
    /// Checks if a cookie with this exact name exists in the list
    fn has_cookie(&self, name: &str) -> bool;
}

impl CookieSliceExt for [RawCookie] {
    fn has_cookie(&self, name: &str) -> bool {
        self.iter().any(|c| c.name == name)
    }
}

pub(crate) fn get_csrf_token_from_cookies_vec(cookies: &[RawCookie]) -> Option<&str> {
    let now = current_unix_timestamp();
    cookies
        .iter()
        .find(|c| c.name == COOKIE_JSESSIONID && !is_cookie_expired(c, now))
        .or_else(|| cookies.iter().find(|c| c.name == COOKIE_JSESSIONID))
        .map(|c| c.value.trim_matches('"'))
}

fn strip_http_only_prefix(line: &str) -> Option<&str> {
    let prefix = line.get(..HTTP_ONLY_PREFIX.len())?;
    if prefix.eq_ignore_ascii_case(HTTP_ONLY_PREFIX) {
        line.get(HTTP_ONLY_PREFIX.len()..)
    } else {
        None
    }
}

fn is_allowed_linkedin_domain(domain: &str) -> bool {
    ALLOWED_LINKEDIN_DOMAINS
        .iter()
        .any(|allowed| domain.eq_ignore_ascii_case(allowed))
}

fn parse_netscape_bool(value: &str) -> Option<bool> {
    if value.eq_ignore_ascii_case("true") {
        Some(true)
    } else if value.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// Helper: Parses a Netscape cookie file and returns `RawCookie`s.
/// Zero dependencies, fast, and handles format subtleties (like the #HttpOnly_ flag).
fn parse_netscape_cookies(content: &str) -> Vec<RawCookie> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            let (is_http_only, clean_line) = if let Some(rest) = strip_http_only_prefix(line) {
                (true, rest.trim_start())
            } else if line.starts_with('#') {
                return None;
            } else {
                (false, line)
            };

            // Netscape format separates 7 columns with tabs
            let mut cols = clean_line.split('\t');

            let domain_str = cols.next()?.trim();
            if !is_allowed_linkedin_domain(domain_str) {
                return None;
            }
            let domain = domain_str.to_ascii_lowercase();

            let _ = parse_netscape_bool(cols.next()?)?;
            let path = cols.next()?.to_string();
            let secure = parse_netscape_bool(cols.next()?)?;
            let expires_str = cols.next()?;
            let expires_val = expires_str.parse::<f64>().ok()?;
            if !expires_val.is_finite() || expires_val < 0.0 {
                return None;
            }
            let expires = if expires_val == 0.0 {
                None
            } else {
                Some((expires_val as u64).max(1))
            };
            let name = cols.next()?.to_string();
            if name.is_empty() {
                return None;
            }
            let value = cols.next()?.to_string();

            Some(RawCookie {
                domain,
                path,
                secure,
                expires,
                name,
                value,
                http_only: is_http_only,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Generates a Unix timestamp (in seconds) relative to today.
    /// Helps avoid "test rot" (tests that fail in 3 years).
    fn get_timestamp_offset(days: i64) -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let offset_secs = (days.abs() * 24 * 3600) as u64;

        if days >= 0 {
            now + offset_secs
        } else {
            now.saturating_sub(offset_secs)
        }
    }

    /// Existing helper to mock simple cookies (without parsing)
    fn mock_cookie(name: &str, value: &str) -> RawCookie {
        RawCookie {
            domain: LINKEDIN_DOMAIN_FOR_MANDATORY_COOKIES.to_string(),
            path: "/".to_string(),
            secure: true,
            expires: None,
            name: name.to_string(),
            value: value.to_string(),
            http_only: true,
        }
    }

    fn cookie_header(jar: &dyn CookieStore, url: &str) -> String {
        jar.cookies(&Url::parse(url).unwrap())
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default()
    }

    #[test]
    fn imported_cookies_keep_domain_path_and_secure_scope() {
        let mut shared = mock_cookie("shared", "root");
        shared.domain = ".linkedin.com".into();
        let mut web = mock_cookie("web", "www");
        web.domain = "www.linkedin.com".into();
        let mut scoped = mock_cookie("scoped", "root");
        scoped.domain = ".linkedin.com".into();
        scoped.name = "scoped".into();
        scoped.path = "/voyager".into();
        let jar = import_cookie_jar(&[shared, web, scoped]).unwrap();
        let upload = cookie_header(&jar, "https://upload.linkedin.com/media");
        assert_eq!(upload, "shared=root");
        let messaging = cookie_header(&jar, "https://www.linkedin.com/voyager/api/me");
        for expected in ["shared=root", "web=www", "scoped=root"] {
            assert!(messaging.contains(expected));
        }
        assert!(!cookie_header(&jar, "https://www.linkedin.com/voyager-other").contains("scoped="));
        assert!(cookie_header(&jar, "https://linkedin.com.example.org/media").is_empty());
        assert!(cookie_header(&jar, "https://example.org/media").is_empty());
        assert!(cookie_header(&jar, "http://upload.linkedin.com/media").is_empty());
    }

    #[test]
    fn same_name_cookies_on_distinct_paths_are_not_overwritten() {
        let mut root = mock_cookie("session", "root");
        root.domain = ".linkedin.com".into();
        let mut scoped = mock_cookie("session", "scoped");
        scoped.domain = ".linkedin.com".into();
        scoped.path = "/voyager".into();
        scoped.value = "scoped".into();
        let jar = import_cookie_jar(&[root, scoped]).unwrap();
        assert_eq!(
            cookie_header(&jar, "https://www.linkedin.com/"),
            "session=root"
        );
        let header = cookie_header(&jar, "https://www.linkedin.com/voyager/api");
        assert!(header.contains("session=root"));
        assert!(header.contains("session=scoped"));
    }

    #[test]
    fn test_parse_netscape_and_validate_future_cookie() {
        let future_ts = get_timestamp_offset(365);

        let raw_file = format!(
            "# Netscape HTTP Cookie File\n\
            # This is a generated file!  Do not edit.\n\
            \n\
            .linkedin.com\tTRUE\t/\tTRUE\t{}\tli_at\tAQEDAR_SUPER_TOKEN\n\
            #HttpOnly_.linkedin.com\tTRUE\t/\tTRUE\t{}.454\tJSESSIONID\t\"ajax:123456\"\n",
            future_ts, future_ts
        );

        let cookies = parse_netscape_cookies(&raw_file);

        assert_eq!(cookies.len(), 2, "Should parse exactly 2 cookies");

        let li_at = &cookies[0];
        assert_eq!(li_at.name, "li_at");
        assert_eq!(li_at.domain, ".linkedin.com");
        assert_eq!(li_at.expires, Some(future_ts));

        let jsessionid = &cookies[1];
        assert_eq!(jsessionid.name, "JSESSIONID");
        assert!(jsessionid.http_only, "HttpOnly flag should be true");
        assert_eq!(
            jsessionid.domain, ".linkedin.com",
            "HttpOnly prefix should be stripped from domain"
        );
        assert_eq!(
            jsessionid.expires,
            Some(future_ts),
            "Floating point timestamp should be cleanly truncated to u64"
        );

        let validation = validate_essential_cookies(&cookies);
        assert!(
            validation.is_ok(),
            "Validation should pass because li_at is in the future"
        );
    }

    #[test]
    fn test_validate_expired_li_at_cookie() {
        // Arrange: li_at expired 2 days ago, but JSESSIONID is still valid.
        let past_ts = get_timestamp_offset(-2);
        let future_ts = get_timestamp_offset(365);

        let raw_file = format!(
            ".linkedin.com\tTRUE\t/\tTRUE\t{}\tli_at\tAQEDAR_OLD_TOKEN\n\
            .linkedin.com\tTRUE\t/\tTRUE\t{}\tJSESSIONID\t\"ajax:123456\"\n",
            past_ts, future_ts
        );

        let cookies = parse_netscape_cookies(&raw_file);

        let result = validate_essential_cookies(&cookies);

        match result {
            Err(LinkedInError::Cookie(CookieError::Expired(cookie_name))) => {
                assert_eq!(cookie_name, "li_at", "Should specify that li_at expired");
            }
            other => panic!("Expected CookieExpired error, but got: {:?}", other),
        }
    }

    #[test]
    fn test_validate_essential_cookies_success() {
        let cookies = vec![
            mock_cookie("li_at", "secret_token"),
            mock_cookie("JSESSIONID", "\"ajax:123456789\""),
        ];

        assert!(validate_essential_cookies(&cookies).is_ok());
    }

    #[test]
    fn test_validate_essential_cookies_missing_some() {
        // Provide `li_at`, therefore missing `JSESSIONID`
        let cookies = vec![mock_cookie("li_at", "secret_token")];

        let result = validate_essential_cookies(&cookies);

        let err = result.expect_err("Expected an error due to missing JSESSIONID cookie");

        match err {
            LinkedInError::Cookie(CookieError::MissingSomeEssential { cookies: missing }) => {
                assert_eq!(missing.len(), 1);
                assert_eq!(missing[0], "JSESSIONID");
            }
            other_err => panic!("Expected MissingSomeEssential, but got: {:?}", other_err),
        }
    }

    #[test]
    fn test_validate_essential_cookies_missing_all() {
        let cookies = vec![mock_cookie("unrelated_cookie", "value")];

        let result = validate_essential_cookies(&cookies);
        assert!(matches!(
            result,
            Err(LinkedInError::Cookie(CookieError::MissingAllEssential(_)))
        ));
    }

    #[test]
    fn test_get_csrf_token_extraction() {
        let cookies = vec![mock_cookie("JSESSIONID", "\"ajax:98765\"")];

        let token = get_csrf_token_from_cookies_vec(&cookies);
        assert_eq!(token, Some("ajax:98765"));
    }

    #[test]
    fn manual_cookies_populate_reqwest_jar_for_api_requests() {
        let (jar, csrf_token) = new(
            Browser::Firefox,
            &CookieSource::Manual {
                li_at: "secret_li_at".into(),
                jsessionid: "\"ajax:424242\"".into(),
            },
        )
        .unwrap();

        assert_eq!(csrf_token, "ajax:424242");
        let header = cookie_header(&jar, "https://www.linkedin.com/voyager/api/me");
        assert!(header.contains("li_at=secret_li_at"));
        assert!(header.contains("JSESSIONID=\"ajax:424242\""));
    }

    #[test]
    fn netscape_parser_accepts_whitelisted_domains_bom_case_insensitive_httponly_and_zero_expiry() {
        let future_ts = get_timestamp_offset(365);
        let raw_file = format!(
            "\u{feff}# Netscape HTTP Cookie File\n\
            .LINKEDIN.COM\tTRUE\t/\tTRUE\t{future_ts}.647\tli_at\tTOKEN_1\n\
            #httponly_linkedin.com\tFALSE\t/\tTRUE\t0\tJSESSIONID\t\"ajax:session\"\n\
            www.linkedin.com\tFALSE\t/\tTRUE\t{future_ts}\tc1\tv1\n\
            #HttpOnly_.www.linkedin.com\tTRUE\t/\tFALSE\t0\tc2\tv2\n"
        );

        let cookies = parse_netscape_cookies(&raw_file);
        assert_eq!(cookies.len(), 4);
        assert_eq!(cookies[0].domain, ".linkedin.com");
        assert_eq!(cookies[0].expires, Some(future_ts));
        assert_eq!(cookies[1].domain, "linkedin.com");
        assert!(cookies[1].http_only);
        assert_eq!(cookies[1].expires, None);
        assert_eq!(cookies[2].domain, "www.linkedin.com");
        assert_eq!(cookies[3].domain, ".www.linkedin.com");
        assert!(cookies[3].http_only);
        assert!(!cookies[3].secure);
        assert!(validate_essential_cookies(&cookies).is_ok());
    }

    #[test]
    fn netscape_parser_rejects_non_whitelisted_domains_and_malformed_fields() {
        let future_ts = get_timestamp_offset(365);
        let raw_file = format!(
            ".fr.linkedin.com\tTRUE\t/\tTRUE\t{future_ts}\tli_at\tbad1\n\
            evil-linkedin.com\tTRUE\t/\tTRUE\t{future_ts}\tli_at\tbad2\n\
            linkedin.com.evil.com\tTRUE\t/\tTRUE\t{future_ts}\tli_at\tbad3\n\
            #HttpOnly_.fr.linkedin.com\tTRUE\t/\tTRUE\t{future_ts}\tJSESSIONID\tbad4\n\
            .linkedin.com\tMAYBE\t/\tTRUE\t{future_ts}\tli_at\tbad5\n\
            .linkedin.com\tTRUE\t/\tINVALID\t{future_ts}\tli_at\tbad6\n\
            .linkedin.com\tTRUE\t/\tTRUE\t-5\tli_at\tbad7\n\
            .linkedin.com\tTRUE\t/\tTRUE\tNaN\tli_at\tbad8\n\
            .linkedin.com\tTRUE\t/\tTRUE\tnot_a_number\tli_at\tbad9\n\
            .linkedin.com\tTRUE\t/\tTRUE\t{future_ts}\t\tbad10\n"
        );

        let cookies = parse_netscape_cookies(&raw_file);
        assert!(cookies.is_empty(), "Unexpected parsed cookies: {cookies:?}");
    }

    #[test]
    fn validate_essential_cookies_rejects_expired_jsessionid() {
        let past_ts = get_timestamp_offset(-2);
        let future_ts = get_timestamp_offset(365);

        let raw_file = format!(
            ".linkedin.com\tTRUE\t/\tTRUE\t{future_ts}\tli_at\tVALID_TOKEN\n\
            .linkedin.com\tTRUE\t/\tTRUE\t{past_ts}\tJSESSIONID\t\"ajax:expired\"\n"
        );

        let cookies = parse_netscape_cookies(&raw_file);
        let result = validate_essential_cookies(&cookies);
        match result {
            Err(LinkedInError::Cookie(CookieError::Expired(cookie_name))) => {
                assert_eq!(cookie_name, "JSESSIONID");
            }
            other => panic!("Expected CookieError::Expired(\"JSESSIONID\"), got: {other:?}"),
        }
    }

    #[test]
    fn duplicate_essential_cookies_prefer_non_expired_in_any_order() {
        let past_ts = get_timestamp_offset(-2);
        let future_ts = get_timestamp_offset(365);

        for expired_first in [true, false] {
            let mut li_at_expired = mock_cookie("li_at", "OLD_LI_AT");
            li_at_expired.expires = Some(past_ts);
            let mut li_at_valid = mock_cookie("li_at", "NEW_LI_AT");
            li_at_valid.expires = Some(future_ts);

            let mut jsession_expired = mock_cookie("JSESSIONID", "\"ajax:old\"");
            jsession_expired.expires = Some(past_ts);
            let mut jsession_valid = mock_cookie("JSESSIONID", "\"ajax:new\"");
            jsession_valid.expires = Some(future_ts);

            let cookies = if expired_first {
                vec![li_at_expired, li_at_valid, jsession_expired, jsession_valid]
            } else {
                vec![li_at_valid, li_at_expired, jsession_valid, jsession_expired]
            };

            assert!(validate_essential_cookies(&cookies).is_ok());
            assert_eq!(get_csrf_token_from_cookies_vec(&cookies), Some("ajax:new"));
            let jar = import_cookie_jar(&cookies).unwrap();
            let header = cookie_header(&jar, "https://www.linkedin.com/voyager/api/me");
            assert!(header.contains("li_at=NEW_LI_AT"));
            assert!(!header.contains("OLD_LI_AT"));
            assert!(header.contains("JSESSIONID=\"ajax:new\""));
            assert!(!header.contains("ajax:old"));
        }
    }

    #[test]
    fn raw_cookie_debug_redacts_value() {
        let c = mock_cookie("li_at", "TOP_SECRET_VALUE");
        let dbg = format!("{c:?}");
        assert!(dbg.contains("<REDACTED>"));
        assert!(!dbg.contains("TOP_SECRET_VALUE"));
    }

    #[cfg(not(feature = "browser-cookies"))]
    #[test]
    fn browser_cookie_auto_returns_disabled_error_when_feature_off() {
        let result = new(Browser::Firefox, &CookieSource::Auto);
        assert!(matches!(
            result,
            Err(LinkedInError::Config(
                ClientConfigError::BrowserCookiesDisabled
            ))
        ));
    }
}
