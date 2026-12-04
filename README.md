# EZF-Plugin-SDK

[English](README.md) · [Deutsch](README_DE.md)

**EZF-Plugin-SDK** is the shared Rust contract layer for the EZF backend's dynamically loaded plugins. It collects the database data contracts, the low-level plugin ABI, and the Rust-side plugin SDK in one repository while keeping them as separate crates.

The repository is intended to be consumed by the EZF backend and its plugins, including plugins built independently from the backend checkout.

## Crates

| Crate | Responsibility |
| --- | --- |
| [`DatabaseContracts`](DatabaseContracts/) | Database-neutral request, response, parameter, result, value, and error types. The crate defines the data exchanged for database operations; it does not implement a database driver or connection. |
| [`PluginAbi`](PluginAbi/) | C-compatible ABI V2 primitives for the dynamic-library boundary, including function-table types, byte slices and buffers, host capabilities, status codes, and cooperative cancellation. |
| [`PluginContracts`](PluginContracts/) | Rust-side plugin SDK and logical contracts: the `IPlugin` trait, plugin manifests and endpoint descriptions, catalog validation, lifecycle context, endpoint request/response types, logging, and access to host-provided database execution. |

The crates have separate responsibilities and are not merged into a single crate. `PluginContracts` depends on `DatabaseContracts` and `PluginAbi` and publicly re-exports both, so plugin implementations can use the types from the same resolved contract dependency.

## Architecture

```text
EZF backend / PluginHost
          │
          │ host capabilities and lifecycle calls
          ▼
   Plugin ABI V2 boundary
   (C-compatible function table + byte buffers)
          │
          ▼
   PluginContracts ───────► DatabaseContracts
          │
          └───────────────► PluginAbi
```

The dynamic-library boundary deliberately avoids passing Rust-specific data types such as `String`, `Vec`, trait objects, or Rust enums directly across the ABI. Calls use C-compatible structures and explicitly managed byte buffers; contract payloads are serialized. Buffers must be released by the side that allocated them through the corresponding ABI callback.

### Key design points

- **Separate logical and binary contracts.** `PluginContracts` describes the Rust-side plugin API; `PluginAbi` defines the lower-level boundary used by the host and plugin library.
- **Cooperative cancellation.** ABI V2 passes a per-call cancellation signal to potentially long-running plugin operations. Plugin code must check the signal at appropriate safe interruption points; the signal itself does not interrupt execution. Any process-level timeout or worker-termination policy belongs to the host runtime and is outside this SDK contract.
- **Database capability, not a database implementation.** Database requests and results are defined in `DatabaseContracts`. Actual execution is provided by the host when the database capability is available.
- **Explicit endpoint metadata.** Plugin manifests describe endpoint names, routes, HTTP methods, request/response media types, and optional query/body metadata. `PluginCatalog` validates manifests and detects conflicting routes and identifiers. These are values supplied by each plugin manifest; the SDK defines only the generic descriptor schema and validation, not application-owned API paths or plugin-specific endpoint identifiers.
- **Lifecycle contracts.** `IPlugin` describes plugin operations and lifecycle hooks, including load, unload, destroy, and session-close callbacks.
- **Optional raw endpoint fast path.** ABI V2 retains the original JSON endpoint callback and adds an append-only optional callback that can return response-body bytes separately from the JSON metadata envelope. Older V2 function tables remain compatible because the extension is exposed only when the advertised table size includes it.
- **Explicit logging boundary.** The `log` facade is global per loaded plugin image and binds to the callback from the first host initialization. Additional instances are accepted only when they provide that same callback. ABI V2 does not support separate logger sinks per host instance.

## Current contract versions

The repository contains several independent version identifiers. They serve different purposes and must not be treated as interchangeable.

| Identifier | Current value | Meaning |
| --- | ---: | --- |
| Workspace/package version | `1.0.8` | Cargo package version declared by the standalone Plugin-SDK workspace. |
| `PLUGIN_CONTRACT_VERSION` | `12` | Current logical plugin manifest/API contract. `PluginCatalog` validates manifest versions `8` through `12`; `authenticated_only` requires contract version `10`, process/template-scoped authorization requires `11`, and endpoint error display handling is introduced in `12`. |
| `PLUGIN_ABI_VERSION_V2` | `2` | Version of the binary plugin ABI. |

The source code is the authority for these values. When changing the ABI layout, function signatures, buffer ownership rules, or cancellation semantics, assess compatibility with both the host and all affected plugins. Changes to serialized plugin contracts should likewise be validated against the host and plugin versions that will exchange them.

Plugin manifests may include an optional `description` (up to 500 characters) for a concise, plain-text explanation of the plugin's functional responsibility. The field is omitted from serialized JSON when unset. Contract-v8 manifests must not contain this field; plugins that provide it must use contract version 9 or later.

Each `PluginEndpointDescriptor` also declares an authorization policy. `permission_checked` (the default) describes the normal resource/scope-based UMA check without an additional process claim. `authenticated_only` means that a valid backend session is sufficient and the additional UMA check is skipped (contract v10). `process_scoped` marks the endpoint for a process claim derived from the `pid` query parameter, while `template_scoped` marks it for template/process-aware claim handling (contract v11). The SDK serializes and validates this metadata; its enforcement and any process/template resolution are responsibilities of the host runtime. Legacy endpoints without the field default to `permission_checked`.

For successful mutation endpoints that have no response representation, use `PluginEndpointResponse::no_content()`. It creates an HTTP `204` response with an empty body and no `Content-Type` header; it is intended to replace successful `200` responses containing a JSON `null` sentinel.

Plugin endpoint failures are returned as `Result::Err(PluginEndpointError)`, so the dynamic API layer can preserve the error's HTTP status and serialize the common error envelope. Contract v12 introduces the optional `display_handling` object with `severity` (`info`, `warning`, or `error`) and `behavior` (`transient`, `dismissable`, or `permanent`). These are presentation hints. The frontend owns the popup implementation, visual treatment, interaction behavior, and any timeout duration. If the field is absent, the frontend applies its default error presentation policy. Existing error payloads without this field remain deserializable, and the SDK omits the field when it is unset. This is a serialized contract extension; the binary ABI V2 layout is unchanged. A handler can attach the hint without changing its existing error constructor:

```rust
PluginEndpointError::bad_request(
    "process_already_completed",
    "The process is already completed.",
    "The process has already reached its final state."
)
.with_display_handling(PluginEndpointDisplayHandling {
    severity: PluginEndpointDisplaySeverity::Warning,
    behavior: PluginEndpointDisplayBehavior::Transient,
})
```

## Build and test

A Rust toolchain supporting **Edition 2024** is required.

From the repository root, run:

```bash
# Compile all crates in the workspace
cargo build --workspace

# Run the workspace tests
cargo test --workspace

# Check formatting
cargo fmt --all -- --check
```

To inspect the resolved workspace dependencies:

```bash
cargo tree --workspace
```

## Consuming EZF-Plugin-SDK

### As a Git dependency

For a plugin repository that is built independently of the EZF backend checkout, depend on `PluginContracts` from this repository. Prefer pinning a reviewed, immutable commit (or a release tag once the project adopts tags) rather than following a moving branch:

```toml
[dependencies]
PluginContracts = { git = "https://github.com/ukf-kohnke/EZF-Plugin-SDK.git", rev = "<full-commit-sha>" }
```

`PluginContracts` resolves its sibling crates from the same repository checkout. Because it re-exports `DatabaseContracts` and `PluginAbi`, plugin code can import these types through the same dependency, for example:

```rust
use PluginContracts::DatabaseContracts::{
    DatabaseError,
    DatabaseRequest,
    DatabaseResponse,
};
use PluginContracts::PluginAbi;
use PluginContracts::ApiContract::{PluginManifest, PluginKind};
```

Avoid adding a second, independently resolved copy of `DatabaseContracts` or `PluginAbi` unless there is a deliberate reason to do so. Using types from a single resolved contract source helps prevent duplicate crate identities and version drift.

### As a submodule in EZF-Backend

The backend includes this repository as the nested Git submodule `Plugin-Platform/Plugin-SDK/`. Integrated backend crates use local path dependencies. In the backend root workspace, a root-level `[patch]` redirects an independently built plugin’s pinned SDK Git dependency to this same checked-out `PluginContracts` crate; its sibling path dependencies then resolve `DatabaseContracts` and `PluginAbi` from the same SDK checkout. Keep the nested submodule and each affected plugin pin aligned when changing shared contracts.

## Compatibility guidance

- Pin the contract commit used by each plugin build and record the corresponding submodule commit in the backend repository.
- Test `EZF-Plugin-SDK` on its own and then build/test the integrated backend and affected plugins.
- Treat changes to the ABI and serialized contract types as compatibility-sensitive; do not assume that matching Cargo package versions alone prove compatibility.
- Cancellation is cooperative, not a mechanism for forcibly stopping arbitrary plugin code.
- This repository contains contracts and SDK code, not the plugin host runtime, database drivers, or application-specific plugin implementations.

## License

The Cargo manifests declare dual licensing under either the [MIT License](https://opensource.org/license/mit) or the [Apache License, Version 2.0](https://www.apache.org/licenses/LICENSE-2.0), at your option. Include the corresponding license text files in the repository when publishing the project.
