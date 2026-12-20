# activemind-gauth

Google OAuth shared by the `activemind-*` crates.

Part of the `activemind-*` family: blocking REST clients and [MCP](https://modelcontextprotocol.io) tools for Google Ads, Google Analytics 4, Search Console, Tag Manager and Merchant Center. The clients are synchronous (no async runtime needed).

## What is inside

- `load_google_auth` reads user credentials from a YAML file:

```yaml
client_id: "….apps.googleusercontent.com"
client_secret: "…"
refresh_token: "…"
```

- `GoogleRest` — a REST client that mints an access token from the refresh token, caches it and retries once on HTTP 401. Each client asks for ONE scope: a client created read-only cannot write, even when the refresh token carries wider scopes.
- `authorize_url_for`, `OAuthCodeExchange`, `OAuthTokenRefresh` — the consent URL, the authorization-code exchange and a check of a refresh token, for an application that connects its users' accounts.

Every failure is an `activemind_utils::Error`: a stable `ErrorCode` (`invalid_argument`, `not_connected`, `permission_denied`, `rate_limited`, …) next to the message. Decide on the code; the wording of a message may change.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
