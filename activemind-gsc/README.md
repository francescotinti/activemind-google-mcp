# activemind-gsc

Google Search Console REST client and tools (Webmasters API v3 and URL Inspection API v1).

Part of the `activemind-*` family: blocking REST clients and [MCP](https://modelcontextprotocol.io) tools for Google Ads, Google Analytics 4, Search Console, Tag Manager and Merchant Center. The clients are synchronous (no async runtime needed).

## Client

`GscRest::new(auth)` takes the OAuth credentials of `activemind-gauth` and asks for the scope `webmasters.readonly`: it cannot change a site. `GscTransport` has three calls: `api_get`, `api_post` (search analytics) and `inspect` (URL inspection).

## Tools

`tools::tools::<C>()` returns 4 tools for any context `C` that implements `GscContext`: `gsc_list_sites`, `gsc_query_search_analytics`, `gsc_list_sitemaps`, `gsc_inspect_url`.

Every failure is an `activemind_utils::Error`: a stable `ErrorCode` (`invalid_argument`, `not_connected`, `permission_denied`, `rate_limited`, …) next to the message. Decide on the code; the wording of a message may change.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
