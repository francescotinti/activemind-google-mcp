# activemind-merchant

Google Merchant API v1 REST client and tools.

Part of the `activemind-*` family: blocking REST clients and [MCP](https://modelcontextprotocol.io) tools for Google Ads, Google Analytics 4, Search Console, Tag Manager and Merchant Center. The clients are synchronous (no async runtime needed).

## Client

Authentication is a service-account key (the JSON file downloaded from Google Cloud), with the scope `https://www.googleapis.com/auth/content`. `check_auth_ready(path)` validates the file and returns the key; `MerchantRest::new(key)` signs a JWT bearer grant (RS256) and caches the token. `MerchantTransport` has two calls: `post` and `get`.

## Tools

`tools::tools::<C>()` returns 2 tools for any context `C` that implements `MerchantContext`: `merchant_get_report` and `merchant_get_account_issues`.

Every failure is an `activemind_utils::Error`: a stable `ErrorCode` (`invalid_argument`, `not_connected`, `permission_denied`, `rate_limited`, …) next to the message. Decide on the code; the wording of a message may change.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
