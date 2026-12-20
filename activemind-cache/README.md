# activemind-cache

Database adapters for the entity cache of `activemind-utils` (`activemind_utils::cache::EntityCache`).

Part of the `activemind-*` family: blocking REST clients and [MCP](https://modelcontextprotocol.io) tools for Google Ads, Google Analytics 4, Search Console, Tag Manager and Merchant Center. The clients are synchronous (no async runtime needed).

Each driver sits behind a Cargo feature, off by default:

| feature | type | notes |
|---|---|---|
| `sqlite` | `sqlite::SqliteEntityCache` | one file, created on first use |
| `postgres` | `postgres::PgEntityCache` | `connect(url)` opens its own connection; `with_executor` runs on a connection or a transaction the host provides, on a table and a scope column the host names (`PgLayout`) |

```toml
[dependencies]
activemind-cache = { version = "0.1", features = ["sqlite"] }
```

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
