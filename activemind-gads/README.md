# activemind-gads

Google Ads REST client and tools (API `v25`).

Part of the `activemind-*` family: blocking REST clients and [MCP](https://modelcontextprotocol.io) tools for Google Ads, Google Analytics 4, Search Console, Tag Manager and Merchant Center. The clients are synchronous (no async runtime needed).

## Client

```rust,no_run
use activemind_gads::auth::load_auth;
use activemind_gads::transport::{AdsTransport, GadsRest};

fn main() -> Result<(), activemind_utils::Error> {
    let ads = GadsRest::new(load_auth("google_ads.yaml")?)?;
    let rows = ads.search_stream(
        "1234567890",
        "SELECT campaign.id, campaign.name FROM campaign LIMIT 10",
    )?;
    println!("{rows}");
    Ok(())
}
```

The credentials file:

```yaml
developer_token: "…"
client_id: "….apps.googleusercontent.com"
client_secret: "…"
refresh_token: "…"
login_customer_id: "1234567890"   # the manager account
```

`AdsTransport` has three calls: `search_stream` (GAQL), `post` and `get` for the other services. Google's failures are mapped to an error shape with Google's own error code in `Error::detail`.

## Tools

`tools::all::<C>()` returns the 59 tools of this crate (`gads_get_campaign_performance`, `gads_get_search_terms`, `gads_gaql_query`, …) for any context `C` that implements `AdsContext`; `Context` is a ready-made one. Today the tools read and analyse; none of them changes an account.

Also here: `dates` (period presets), `gaql` (query vocabulary), `metrics` (derived metrics).

Every failure is an `activemind_utils::Error`: a stable `ErrorCode` (`invalid_argument`, `not_connected`, `permission_denied`, `rate_limited`, …) next to the message. Decide on the code; the wording of a message may change.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
