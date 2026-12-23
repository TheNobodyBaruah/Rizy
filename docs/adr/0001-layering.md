# 1. Layering is enforced by build scripts

**Decision.** The allowed dependencies between crates are the table in `crates/harness-layering/src/lib.rs`, copied from the architecture section of the product requirements. Every crate's build script checks its own manifest and sources against it and fails the build with the reason.

**Why not Cargo alone.** Cargo rejects cycles, and an undeclared import doesn't compile, but neither error says why. Cargo also accepts sideways dependencies, such as `harness-ext` on `harness-sandbox`.

**Limits.** If `harness-core/Cargo.toml` itself lists an upper crate, Cargo reports a dependency cycle before any build script runs; the comment above `[dependencies]` points here. `harness-layering` (build scripts) and `harness-testkit` (tests only) are tooling that any crate may use.

**`harness-ext` and the sandbox.** Shell and forged tools must run sandboxed (FR-8.1, FR-8.7), but `harness-ext` may depend only on `harness-types`. `harness-ext` will define the trait it needs for running a command, and `harness-core` will supply the implementation from `harness-sandbox`.
