# activemind-gtm

Google Tag Manager REST client and tools (API v2).

Part of the `activemind-*` family: blocking REST clients and [MCP](https://modelcontextprotocol.io) tools for Google Ads, Google Analytics 4, Search Console, Tag Manager and Merchant Center. The clients are synchronous (no async runtime needed).

## Client

`GtmRest::new(auth)` takes the OAuth credentials of `activemind-gauth`. Reads (`api_get`) use the scope `tagmanager.readonly`. Writes (`api_send`) go through one client per scope (`GtmWriteScope`: edit, versions, publish, delete), which asks for its token on the first write; without that consent the error carries the code `consent_required`.

Tag Manager has tight quotas (about 25 requests per 100 seconds per project). An HTTP 429 is retried here with growing waits, then the call gives up with `rate_limited`.

## Tools

`tools::tools::<C>()` returns 11 read tools for any context `C` that implements `GtmContext`: `gtm_list_accounts`, `gtm_list_containers`, `gtm_get_live_version`, `gtm_list_workspaces`, `gtm_get_workspace_status`, `gtm_list_entities`, `gtm_get_entity`, `gtm_list_versions`, `gtm_get_version`, `gtm_export_container`, `gtm_get_snippet`.

Every failure is an `activemind_utils::Error`: a stable `ErrorCode` (`invalid_argument`, `not_connected`, `permission_denied`, `rate_limited`, …) next to the message. Decide on the code; the wording of a message may change.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
