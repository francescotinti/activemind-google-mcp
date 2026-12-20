# activemind-ga4

Google Analytics 4 REST client and tools (Admin API and Data API, v1beta).

Part of the `activemind-*` family: blocking REST clients and [MCP](https://modelcontextprotocol.io) tools for Google Ads, Google Analytics 4, Search Console, Tag Manager and Merchant Center. The clients are synchronous (no async runtime needed).

## Client

```rust,no_run
use activemind_ga4::{Ga4Rest, Ga4Transport};
use activemind_gauth::load_google_auth;
use serde_json::json;

fn main() -> Result<(), activemind_utils::Error> {
    let auth = load_google_auth(std::path::Path::new("ga4_auth.yaml"))?;
    let ga4 = Ga4Rest::new(auth)?;
    let report = ga4.data_post(
        "properties/123456789:runReport",
        &json!({
            "dateRanges": [{"startDate": "7daysAgo", "endDate": "yesterday"}],
            "metrics": [{"name": "sessions"}],
        }),
    )?;
    println!("{report}");
    Ok(())
}
```

The credentials file is the OAuth YAML of `activemind-gauth` (`client_id`, `client_secret`, `refresh_token`). The client asks for the scope `analytics.readonly`: it cannot change a property.

## Tools

`tools::tools::<C>()` returns 7 tools for any context `C` that implements `Ga4Context`: `ga4_get_account_summaries`, `ga4_get_property_details`, `ga4_list_google_ads_links`, `ga4_list_audiences`, `ga4_get_custom_definitions`, `ga4_run_report`, `ga4_run_realtime_report`.

Every failure is an `activemind_utils::Error`: a stable `ErrorCode` (`invalid_argument`, `not_connected`, `permission_denied`, `rate_limited`, …) next to the message. Decide on the code; the wording of a message may change.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
