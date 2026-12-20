# activemind-utils

Shared building blocks of the `activemind-*` crates.

Part of the `activemind-*` family: blocking REST clients and [MCP](https://modelcontextprotocol.io) tools for Google Ads, Google Analytics 4, Search Console, Tag Manager and Merchant Center. The clients are synchronous (no async runtime needed).

## What is inside

- `tool` — the contract of a tool: `Tool<C>` (name, description, JSON input schema, handler `fn(&C, &Value) -> Result<Value, Error>`), with the descriptors of the row cap (`CapSpec`) and of the CSV export (`RowSink`). `C` is the context of whoever hosts the tool: each service crate asks for a small trait on it.
- `Error` and `ErrorCode` — one closed list of error codes for all the crates.
- `cache` — the `EntityCache` trait (names and ids of remote entities), an in-memory implementation and a contract test any implementation can run. Database adapters live in `activemind-cache`.
- `persist` — writing long row lists and payloads to files.
- `keys`, `pyish` — JSON key conversion (camelCase to snake_case) and number formatting helpers.

## Feature

- `text-errors` (off by default): `From<String>` and `From<&str>` for `Error`, with the code `unclassified`. For a host whose own code still carries errors as text.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
