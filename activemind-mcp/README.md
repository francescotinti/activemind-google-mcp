# activemind-mcp

An [MCP](https://modelcontextprotocol.io) server over stdio for Google Ads, Google Analytics 4, Search Console, Tag Manager and Merchant Center: 83 tools an AI assistant can call. Today the tools read and analyse; none of them changes an account.

| service | tools | credentials |
|---|---|---|
| Google Ads | 59 (`gads_…`) | OAuth YAML with `developer_token` and `login_customer_id` |
| Google Analytics 4 | 7 (`ga4_…`) | OAuth YAML |
| Search Console | 4 (`gsc_…`) | OAuth YAML |
| Tag Manager | 11 (`gtm_…`) | OAuth YAML |
| Merchant Center | 2 (`merchant_…`) | service-account JSON key |

A service is served only when its credential file is configured.

## Build

```sh
cargo build --release -p activemind-mcp
```

## Credentials

The OAuth YAML (one file can serve GA4, Search Console and Tag Manager when its refresh token carries the three scopes):

```yaml
client_id: "….apps.googleusercontent.com"
client_secret: "…"
refresh_token: "…"
```

The Google Ads file adds `developer_token` and `login_customer_id` (the manager account). Merchant Center takes the service-account JSON key as downloaded from Google Cloud.

## Configuration

Each setting can be given as an option, as an environment variable or in a YAML configuration file; an option wins over the environment, the environment over the file.

| option | environment | config key |
|---|---|---|
| `--config <file>` | `ACTIVEMIND_MCP_CONFIG` | |
| `--google-ads-auth <file>` | `ACTIVEMIND_GOOGLE_ADS_AUTH` | `google_ads_auth` |
| `--ga4-auth <file>` | `ACTIVEMIND_GA4_AUTH` | `ga4_auth` |
| `--gsc-auth <file>` | `ACTIVEMIND_GSC_AUTH` | `gsc_auth` |
| `--gtm-auth <file>` | `ACTIVEMIND_GTM_AUTH` | `gtm_auth` |
| `--merchant-key <file>` | `ACTIVEMIND_MERCHANT_KEY` | `merchant_key` |
| `--max-rows <n>` | `ACTIVEMIND_MAX_ROWS` | `max_rows` |
| `--persist-dir <dir>` | `ACTIVEMIND_PERSIST_DIR` | `persist_dir` |
| `--row-sink-threshold <n>` | `ACTIVEMIND_ROW_SINK_THRESHOLD` | `row_sink_threshold` |
| | | `row_limits: {tool: n}` |

A configuration file:

```yaml
google_ads_auth: /path/to/google_ads.yaml
ga4_auth: /path/to/google_oauth.yaml
gsc_auth: /path/to/google_oauth.yaml
gtm_auth: /path/to/google_oauth.yaml
merchant_key: /path/to/merchant-service-account.json
```

In an MCP client:

```json
{
  "mcpServers": {
    "activemind": {
      "command": "/path/to/activemind-mcp",
      "args": ["--config", "/path/to/activemind-mcp.yaml"]
    }
  }
}
```

## Rows

No row limit by default. `max_rows` caps every tool when the caller gives no limit; `row_limits` (configuration file only) sets it per tool and wins over `max_rows`. `row_sink_threshold` (default 0 = off) moves longer row lists to a CSV file. `persist_dir` is where exports and persisted payloads are written (default: `activemind-output` under the current directory).

Some tools carry their own defaults and ceilings, whatever `max_rows` says; `activemind-mcp --help` lists them. A result cut by one of these says so in its own fields (`truncated`, `has_more`, `hard_cap_hit`).

## Errors

A failed call ends its text with a stable code, as in `[code: not_connected]`, and carries the same code alone in `_meta.error_code`: `invalid_argument`, `not_connected`, `consent_required`, `token_rejected`, `unauthenticated`, `permission_denied`, `not_found`, `rate_limited`, `timeout`, `upstream_error`, `io_error`, `unclassified`. Decide on the code: the wording of a message may change.

## As a library

`protocol` holds the JSON-RPC protocol and the dispatch of one tool call (row cap, handler, CSV export). It is generic over the tool context and over the `protocol::Host` that embeds the tools, so another application can serve its own `Tool<C>` list with the same code.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
