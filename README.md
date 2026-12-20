# activemind-google-mcp

Blocking Rust clients and [MCP](https://modelcontextprotocol.io) tools for the Google marketing APIs: Google Ads, Google Analytics 4, Search Console, Tag Manager and Merchant Center.

Two ways to use it:

- **as an MCP server** — `activemind-mcp` is one executable that serves 83 tools over stdio to an AI assistant. See [activemind-mcp](activemind-mcp/README.md).
- **as libraries** — each service is a crate with a REST client behind a small transport trait and a list of tools you can host in your own application.

## Crates

| crate | what it is |
|---|---|
| [activemind-mcp](activemind-mcp/README.md) | MCP server (stdio) and the protocol, reusable by another host |
| [activemind-gads](activemind-gads/README.md) | Google Ads: REST client, GAQL vocabulary, 59 tools |
| [activemind-ga4](activemind-ga4/README.md) | Google Analytics 4: Admin and Data API, 7 tools |
| [activemind-gsc](activemind-gsc/README.md) | Search Console: sites, sitemaps, search analytics, URL inspection, 4 tools |
| [activemind-gtm](activemind-gtm/README.md) | Tag Manager API v2, 11 tools |
| [activemind-merchant](activemind-merchant/README.md) | Merchant API v1 (service account), 2 tools |
| [activemind-gauth](activemind-gauth/README.md) | Google OAuth shared by the clients |
| [activemind-cache](activemind-cache/README.md) | SQLite and PostgreSQL adapters for the entity cache |
| [activemind-utils](activemind-utils/README.md) | the tool contract, the error type, shared helpers |

## Design

- **Synchronous.** The clients are blocking: no async runtime is needed.
- **One contract for every tool.** A tool is a `Tool<C>`: a name, a description, a JSON schema and a handler over a context `C`. Each service asks for one small trait on that context, so the same tools run in the stand-alone server and inside another application.
- **Errors carry a code.** Every failure has a stable code (`invalid_argument`, `not_connected`, `permission_denied`, `rate_limited`, …) next to its message; over MCP the code is also in `_meta.error_code`. Decide on the code, not on the wording.
- **Narrow scopes.** A read client asks Google for a read-only token, whatever the refresh token allows.
- **Read tools.** Today the tools read and analyse; none of them changes an account. The transports can also write.

## Requirements

Rust 1.98 or later.

## License

Licensed under either of the Apache License, Version 2.0 ([LICENSE-APACHE](activemind-mcp/LICENSE-APACHE)) or the MIT license ([LICENSE-MIT](activemind-mcp/LICENSE-MIT)), at your option.

Copyright (c) 2026 Francesco Tinti & Active Mind S.r.l.
