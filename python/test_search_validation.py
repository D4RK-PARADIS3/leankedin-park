"""Offline regression tests for the public extension, run with unittest.

Build/install the extension first. Dummy manual cookies avoid reading any browser
profile, and limit=0 prevents every accepted search from sending a request.
"""

import gc
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import logging
import threading
import unittest

from leankedin_park import (
    ClientConfig,
    HttpApiError,
    LinkedInAPIError,
    Linkedin,
    RateLimitedError,
    SearchError,
    SearchPeople,
    SearchPeopleBuilder,
    SessionExpiredError,
)


class SearchValidationTests(unittest.TestCase):
    def setUp(self):
        # Construction loads no real cookie or account data; no authenticated
        # method is called. Testing the extension itself also exercises PyO3.
        self.client = Linkedin.with_config(
            ClientConfig.from_cookies("dummy", "ajax:123")
        )

    def tearDown(self):
        self.client.__exit__()

    def test_unknown_keywords_raise_instead_of_silently_changing_the_search(self):
        with self.assertRaisesRegex(TypeError, "limt"):
            self.client.search_people(limit=0, limt=10)  # pyrefly: ignore[unexpected-keyword]

    def test_extra_positional_argument_is_rejected(self):
        with self.assertRaisesRegex(TypeError, "at most one"):
            self.client.search_people(SearchPeopleBuilder(limit=0), "unexpected")

    def test_mixed_call_styles_are_rejected(self):
        with self.assertRaisesRegex(TypeError, "not both"):
            self.client.search_people(SearchPeopleBuilder(limit=0), limit=0)

    def test_both_builder_types_and_keyword_style_remain_supported(self):
        for builder in (SearchPeopleBuilder(limit=0), SearchPeople(limit=0)):
            self.assertEqual(self.client.search_people(builder), [])
        self.assertEqual(self.client.search_people(limit=0), [])

    def test_empty_keyword_expansion_preserves_the_positional_builder(self):
        # If **{} replaced the builder with a default search, this would attempt
        # HTTP. limit=0 must continue to suppress the retrieval loop entirely.
        self.assertEqual(
            self.client.search_people(SearchPeopleBuilder(limit=0), **{}), []
        )

    def test_mutated_builder_pagination_is_used_by_search(self):
        builder = SearchPeopleBuilder(limit=10)
        builder.limit = 0
        builder.offset = 5
        self.assertEqual(self.client.search_people(builder), [])

    def test_invalid_filter_types_are_rejected_before_transport(self):
        with self.assertRaises(TypeError):
            self.client.search_people(limit=0, keywords=123)

    def test_argument_validation_does_not_depend_on_an_open_session(self):
        self.client.__exit__()
        with self.assertRaisesRegex(TypeError, "limt"):
            self.client.search_people(limt=10)  # pyrefly: ignore[unexpected-keyword]

    def test_search_error_is_part_of_the_public_exception_hierarchy(self):
        from leankedin_park import LinkedInAPIError

        self.assertTrue(issubclass(SearchError, LinkedInAPIError))

    def test_invalid_search_urls_raise_url_error(self):
        from leankedin_park import UrlError

        for factory in (SearchPeople, SearchPeopleBuilder):
            with self.subTest(factory=factory), self.assertRaises(UrlError):
                factory.from_url("not a URL")

    def test_invalid_identifiers_raise_specific_errors_before_transport(self):
        from leankedin_park import UrnError, VanityNameError

        for name in (
            "remove_connection",
            "get_infos_of_a_profile",
            "get_network_infos_of_a_profile",
            "get_full_infos_of_a_profile",
            "send_connection_request",
        ):
            with self.subTest(method=name), self.assertRaises(VanityNameError):
                getattr(self.client, name)("invalid/name")
        calls = (
            ("send_message", ("Example message", "")),
            ("send_group_message", ("Example message", [""])),
            ("follow_people", ("",)),
            ("unfollow_people", ("",)),
            ("send_connection_request", ("example", "")),
        )
        for name, args in calls:
            with self.subTest(method=name), self.assertRaises(UrnError):
                getattr(self.client, name)(*args)

    def test_entering_closed_client_raises_runtime_error(self):
        self.client.__exit__()
        with self.assertRaisesRegex(RuntimeError, "already closed"):
            self.client.__enter__()

    def test_gc_drop_with_logging_enabled_does_not_deadlock(self):
        root_logger = logging.getLogger()
        previous_level = root_logger.level
        root_logger.setLevel(1)
        try:
            # Construct and drop a client without __exit__() while trace-level
            # Python logging is enabled to exercise GIL detachment in Drop.
            client = Linkedin.with_config(
                ClientConfig.from_cookies("dummy", "ajax:123")
            )
            del client
            gc.collect()
        finally:
            root_logger.setLevel(previous_level)

    def test_session_and_rate_limit_errors_subclass_http_api_error(self):
        self.assertTrue(issubclass(SessionExpiredError, HttpApiError))
        self.assertTrue(issubclass(SessionExpiredError, LinkedInAPIError))
        self.assertTrue(issubclass(RateLimitedError, HttpApiError))
        self.assertTrue(issubclass(RateLimitedError, LinkedInAPIError))

    def test_client_config_proxy_user_agent_and_base_url_offline(self):
        config = (
            ClientConfig.from_cookies("secret_li_at", '"ajax:secret_js"')
            .without_evasion_delay()
            .with_proxy("http://alice:secret@127.0.0.1:8080")
            .with_user_agent("PyCustomUA/1.0")
            .with_api_base_url("http://127.0.0.1:9999/voyager/api/")
        )
        text = repr(config)
        for sensitive in ("secret", "alice", "secret_li_at", "secret_js"):
            self.assertNotIn(sensitive, text)
        # Clearing optional fields with None works fluently in-place.
        self.assertIs(config.with_proxy(None), config)
        self.assertIs(config.with_user_agent(None), config)
        self.assertIs(config.with_api_base_url(None), config)

    def test_mocked_http_headers_session_expired_and_rate_limited(self):
        received = []
        mode = {"response": "ok"}

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                received.append(
                    {
                        "path": self.path,
                        "user_agent": self.headers.get("User-Agent"),
                        "csrf_token": self.headers.get("csrf-token"),
                    }
                )
                current = mode["response"]
                if current == "ok":
                    payload = json.dumps(
                        {
                            "premiumSubscriber": False,
                            "miniProfile": {
                                "firstName": "Grace",
                                "lastName": "Hopper",
                                "entityUrn": "urn:li:fs_miniProfile:ACoAAA999",
                                "publicIdentifier": "grace-hopper",
                            },
                        }
                    ).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.send_header("Connection", "close")
                    self.end_headers()
                    self.wfile.write(payload)
                elif current == "redirect_login":
                    self.send_response(302)
                    self.send_header("Location", "/login")
                    self.send_header("Content-Length", "0")
                    self.send_header("Connection", "close")
                    self.end_headers()
                elif current == "rate_limit":
                    self.send_response(429)
                    self.send_header("Content-Length", "0")
                    self.send_header("Connection", "close")
                    self.end_headers()

            def log_message(self, format, *args):
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            config = (
                ClientConfig.from_cookies("li_at_test", '"ajax:pytoken"')
                .without_evasion_delay()
                .with_user_agent("PyMockUA/1.0")
                .with_api_base_url(f"http://127.0.0.1:{port}/voyager/api/")
            )
            with Linkedin.with_config(config) as client:
                profile = client.get_my_profile()
                self.assertEqual(profile.first_name, "Grace")
                self.assertEqual(received[-1]["user_agent"], "PyMockUA/1.0")
                self.assertEqual(received[-1]["csrf_token"], "ajax:pytoken")

                mode["response"] = "redirect_login"
                before = len(received)
                with self.assertRaises(SessionExpiredError) as ctx:
                    client.get_my_profile()
                self.assertEqual(len(received) - before, 1)
                self.assertIsInstance(ctx.exception, HttpApiError)
                self.assertEqual(ctx.exception.status, 302)
                self.assertEqual(ctx.exception.location, "/login")
                self.assertTrue(ctx.exception.context)

                mode["response"] = "rate_limit"
                with self.assertRaises(RateLimitedError) as ctx:
                    client.get_my_profile()
                self.assertIsInstance(ctx.exception, HttpApiError)
                self.assertEqual(ctx.exception.status, 429)
                self.assertTrue(ctx.exception.context)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)


if __name__ == "__main__":
    unittest.main()
