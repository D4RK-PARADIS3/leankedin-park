use leankedin_park::{ClientConfig, LinkedInError, Linkedin};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
struct RecordedRequest {
    path: String,
    headers: HashMap<String, String>,
}

struct MockResponse {
    status_line: &'static str,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockResponse {
    fn json_ok(body: impl Into<String>) -> Self {
        Self {
            status_line: "200 OK",
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.into(),
        }
    }

    fn status(status_line: &'static str) -> Self {
        Self {
            status_line,
            headers: Vec::new(),
            body: String::new(),
        }
    }

    fn redirect(location: impl Into<String>) -> Self {
        Self {
            status_line: "302 Found",
            headers: vec![("Location".to_string(), location.into())],
            body: String::new(),
        }
    }
}

struct MockServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, usize) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let requests_clone = Arc::clone(&requests);
        let shutdown_clone = Arc::clone(&shutdown);
        let handler = Arc::new(handler);

        let handle = std::thread::spawn(move || {
            let mut request_index = 0usize;
            while let Ok((mut stream, _)) = listener.accept() {
                if shutdown_clone.load(Ordering::SeqCst) {
                    break;
                }

                let Some(recorded) = read_http_request(&mut stream) else {
                    continue;
                };

                let path = recorded.path.clone();
                requests_clone.lock().unwrap().push(recorded);

                let resp = handler(&path, request_index);
                request_index += 1;

                let mut raw = format!(
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp.status_line,
                    resp.body.len()
                );
                for (name, value) in resp.headers {
                    raw.push_str(&format!("{name}: {value}\r\n"));
                }
                raw.push_str("\r\n");
                raw.push_str(&resp.body);

                let _ = stream.write_all(raw.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            addr,
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn api_base_url(&self) -> String {
        format!("http://{}/voyager/api", self.addr)
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }

    let path = request_line.split_whitespace().nth(1)?.to_string();
    let mut headers = HashMap::new();
    let mut content_length = 0usize;

    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let val = value.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    if content_length > 0 {
        let mut discard = vec![0u8; content_length];
        let _ = reader.read_exact(&mut discard);
    }

    Some(RecordedRequest { path, headers })
}

fn valid_me_profile_json() -> &'static str {
    r#"{
        "premiumSubscriber": true,
        "miniProfile": {
            "firstName": "Ada",
            "lastName": "Lovelace",
            "occupation": "Mathematician",
            "entityUrn": "urn:li:fs_miniProfile:ACoAAA123456",
            "publicIdentifier": "ada-lovelace"
        }
    }"#
}

#[test]
fn config_debug_redacts_proxy_and_cookies_and_accepts_proxy_schemes() {
    let config =
        ClientConfig::from_manual_cookies("secret_li_at_token", "\"ajax:secret_jsessionid\"")
            .with_proxy("http://alice:secret@127.0.0.1:8080")
            .with_user_agent("MyUA/1.0")
            .with_api_base_url("http://127.0.0.1:9999/voyager/api/");

    let dbg = format!("{config:?}");
    assert!(dbg.contains("<REDACTED>"));
    for sensitive in [
        "secret",
        "alice",
        "secret_li_at_token",
        "secret_jsessionid",
        "127.0.0.1:8080",
    ] {
        assert!(
            !dbg.contains(sensitive),
            "sensitive value '{sensitive}' leaked into Debug: {dbg}"
        );
    }
    assert_eq!(
        config.api_base_url.as_deref(),
        Some("http://127.0.0.1:9999/voyager/api")
    );

    assert!(Linkedin::with_config(config).is_ok());

    let socks_config = ClientConfig::from_manual_cookies("li_at_val", "\"ajax:123\"")
        .with_proxy("socks5://127.0.0.1:1080");
    assert!(Linkedin::with_config(socks_config).is_ok());
}

#[test]
fn custom_user_agent_and_unquoted_csrf_token_are_sent_to_server() {
    let server = MockServer::start(|_, _| MockResponse::json_ok(valid_me_profile_json()));

    let config = ClientConfig::from_manual_cookies("li_at_val", "\"ajax:123456\"")
        .without_evasion_delay()
        .with_user_agent("MyUA/1.0")
        .with_api_base_url(server.api_base_url());

    let client = Linkedin::with_config(config).unwrap();
    let profile = client.account().get_my_profile().unwrap();

    assert_eq!(profile.first_name, "Ada");
    assert_eq!(profile.vanity_name.as_str(), "ada-lovelace");

    let recorded = server.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].path, "/voyager/api/me");
    assert_eq!(
        recorded[0].headers.get("user-agent").map(String::as_str),
        Some("MyUA/1.0")
    );
    assert_eq!(
        recorded[0].headers.get("csrf-token").map(String::as_str),
        Some("ajax:123456")
    );
}

#[test]
fn http_401_and_403_return_session_expired() {
    for (status_line, expected_code) in [("401 Unauthorized", 401), ("403 Forbidden", 403)] {
        let server = MockServer::start(move |_, _| MockResponse::status(status_line));
        let config = ClientConfig::from_manual_cookies("li_at_val", "\"ajax:123\"")
            .without_evasion_delay()
            .with_api_base_url(server.api_base_url());
        let client = Linkedin::with_config(config).unwrap();

        let err = client.account().get_my_profile().unwrap_err();
        match err {
            LinkedInError::SessionExpired { status, .. } => {
                assert_eq!(status.as_u16(), expected_code);
            }
            other => panic!("Expected SessionExpired ({expected_code}), got: {other:?}"),
        }
    }
}

#[test]
fn auth_redirects_stop_after_one_request_and_return_session_expired() {
    for target in [
        "/login",
        "/checkpoint/challenge/123",
        "/authwall",
        "/uas/login",
        "/uas",
    ] {
        let target_owned = target.to_string();
        let server = MockServer::start(move |_, _| {
            // Reconstruct the Location using a relative-like absolute URL on the test server
            // or a distinct target path. Since handler does not own `addr`, use root-relative
            // or parse from Host? Wait: absolute path `/login` is valid RFC 7231 Location!
            // Let's also test full `http://127.0.0.1:<port>/...` in a dedicated assertion below.
            MockResponse::redirect(target_owned.clone())
        });

        let config = ClientConfig::from_manual_cookies("li_at_val", "\"ajax:123\"")
            .without_evasion_delay()
            .with_api_base_url(server.api_base_url());
        let client = Linkedin::with_config(config).unwrap();

        let err = client.account().get_my_profile().unwrap_err();
        assert_eq!(
            server.request_count(),
            1,
            "Auth redirect to {target} must not issue a second request"
        );
        match err {
            LinkedInError::SessionExpired { status, location } => {
                assert_eq!(status.as_u16(), 302);
                assert_eq!(location.as_deref(), Some(target));
            }
            other => panic!("Expected SessionExpired for {target}, got: {other:?}"),
        }
    }
}

#[test]
fn absolute_auth_redirect_url_stops_immediately() {
    let listener_holder: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    let addr_ref = Arc::clone(&listener_holder);
    let server = MockServer::start(move |_, _| {
        let addr = addr_ref.lock().unwrap().unwrap();
        MockResponse::redirect(format!("http://{addr}/login?from=voyager"))
    });
    *listener_holder.lock().unwrap() = Some(server.addr());

    let expected_location = format!("http://{}/login?from=voyager", server.addr());
    let config = ClientConfig::from_manual_cookies("li_at_val", "\"ajax:123\"")
        .without_evasion_delay()
        .with_api_base_url(server.api_base_url());
    let client = Linkedin::with_config(config).unwrap();

    let err = client.account().get_my_profile().unwrap_err();
    assert_eq!(server.request_count(), 1);
    match err {
        LinkedInError::SessionExpired { status, location } => {
            assert_eq!(status.as_u16(), 302);
            assert_eq!(location.as_deref(), Some(expected_location.as_str()));
        }
        other => panic!("Expected SessionExpired, got: {other:?}"),
    }
}

#[test]
fn legitimate_302_redirect_is_followed_to_completion() {
    let listener_holder: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    let addr_ref = Arc::clone(&listener_holder);
    let server = MockServer::start(move |path, _| {
        if path == "/voyager/api/me" {
            let addr = addr_ref.lock().unwrap().unwrap();
            MockResponse::redirect(format!("http://{addr}/voyager/api/me-v2"))
        } else {
            MockResponse::json_ok(valid_me_profile_json())
        }
    });
    *listener_holder.lock().unwrap() = Some(server.addr());

    let config = ClientConfig::from_manual_cookies("li_at_val", "\"ajax:123\"")
        .without_evasion_delay()
        .with_api_base_url(server.api_base_url());
    let client = Linkedin::with_config(config).unwrap();

    let profile = client.account().get_my_profile().unwrap();
    assert_eq!(profile.first_name, "Ada");
    assert_eq!(server.request_count(), 2);
}

#[test]
fn http_429_returns_rate_limited() {
    let server = MockServer::start(|_, _| MockResponse::status("429 Too Many Requests"));
    let config = ClientConfig::from_manual_cookies("li_at_val", "\"ajax:123\"")
        .without_evasion_delay()
        .with_api_base_url(server.api_base_url());
    let client = Linkedin::with_config(config).unwrap();

    let err = client.account().get_my_profile().unwrap_err();
    match err {
        LinkedInError::RateLimited { context } => {
            assert!(!context.is_empty());
        }
        other => panic!("Expected RateLimited, got: {other:?}"),
    }
}

#[test]
fn from_cookies_file_loads_netscape_cookies_and_executes_request() {
    let server = MockServer::start(|_, _| MockResponse::json_ok(valid_me_profile_json()));
    let future_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 86_400;

    let temp_path = std::env::temp_dir().join(format!(
        "leankedin_park_test_cookies_{}_{}.txt",
        std::process::id(),
        future_ts
    ));
    let content = format!(
        "\u{feff}# Netscape HTTP Cookie File\n\
        .linkedin.com\tTRUE\t/\tTRUE\t{future_ts}\tli_at\tNETSCAPE_LI_AT\n\
        #HttpOnly_.www.linkedin.com\tTRUE\t/\tTRUE\t{future_ts}.5\tJSESSIONID\t\"ajax:netscape\"\n"
    );
    std::fs::write(&temp_path, content).unwrap();

    let config = ClientConfig::from_cookies_file(&temp_path)
        .without_evasion_delay()
        .with_api_base_url(server.api_base_url());
    let client = Linkedin::with_config(config).unwrap();
    let profile = client.account().get_my_profile().unwrap();

    let _ = std::fs::remove_file(&temp_path);

    assert_eq!(profile.first_name, "Ada");
    let recorded = server.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].headers.get("csrf-token").map(String::as_str),
        Some("ajax:netscape")
    );
}

#[cfg(not(feature = "browser-cookies"))]
#[test]
fn browser_cookie_extraction_is_rejected_without_browser_cookies_feature() {
    use leankedin_park::Browser;
    use leankedin_park::errors::ClientConfigError;

    let err = Linkedin::new(Browser::Firefox).err().unwrap();
    assert!(matches!(
        err,
        LinkedInError::Config(ClientConfigError::BrowserCookiesDisabled)
    ));
}
