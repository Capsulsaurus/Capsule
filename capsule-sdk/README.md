# capsule-sdk

The network path every Capsule client uses: a typed client that [Spargen](https://github.com/getkono/spargen) generates
from the server's committed OpenAPI 3.2 document (`capsule-server/openapi.json`), and the workflows over it (sign-in,
resumable upload, fetch and verification, sync, peering). Its UniFFI surface reaches the Apple and Android apps.

- `AuthenticatedClient` adds tokens, the protocol version and retries to the generated client.
- Every request to a server is a generated operation; `net` is the one module that names an HTTP library.
- `cargo nextest run -p capsule-sdk` runs the tests; `mise run gen-bindings` regenerates the bindings and
  `bindings-surface.json`.

Contracts: `mise run docs-for -- capsule-sdk/src/<file>`. Reference:
[Rust SDK](https://capsule.justinchung.net/reference/sdk/rust/).
