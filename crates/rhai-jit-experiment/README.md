# Grain JIT experiment

This unpublished crate attaches an AArch64 function tier to Rhai Grain. It
compiles supported scalar bodies after a call-count threshold and uses a
bounded cache. A call that does not qualify continues through Grain.

## Build and test

The repository workspace patches Rhai 1.27.0 to a fixed revision of
`eddix/rhai`. The `gpui-rhai` crate uses official Rhai types and its default
runtime remains the AST interpreter.

```sh
cargo test --locked -p rhai-jit-experiment --features gpui-adapter
```

Use `gpui-adapter-fast` in place of `gpui-adapter` for a gpui-fast build.
The Grain adapter can run on other architectures. Native code generation and
its tests require AArch64.

## Enable it in a host

Use the experiment branch of this repository for both `gpui-rhai` and
`rhai-jit-experiment`. Add the following to the final application's workspace
root. Cargo applies this override transitively, including to gpui-rhai.

```toml
[patch.crates-io]
rhai = { git = "https://github.com/eddix/rhai", rev = "303f21405bfae4546178ecddb2e9c77452f9c4d4" }
```

Enable `gpui-adapter` or `gpui-adapter-fast` on `rhai-jit-experiment`.
In the host's optional experiment setup, before compiling the first script:

```rust,ignore
use std::rc::Rc;

use gpui_rhai::RestrictedModuleResolver;
use rhai_jit_experiment::adaptive::{AdaptiveFunctionTier, AdaptiveTierConfig};
use rhai_jit_experiment::gpui::GrainScriptBackend;

let tier = AdaptiveFunctionTier::new(AdaptiveTierConfig::default());
runtime.set_experimental_script_backend(Some(Rc::new(
    GrainScriptBackend::new(Some(tier.executor())),
)));

// Optional: opt the restricted module resolver into Grain as well.
let resolver = RestrictedModuleResolver::from_source(&script_source)?;
runtime.set_module_resolver(resolver.with_grain());
```

Keep `tier` to inspect `stats()` or `summary()`. A positive `jit_calls`
count records entry into machine code. Use `GrainScriptBackend::default()`
to run the same named entry path without native execution.

## Current scope

The hook selects resolved Grain functions and can charge the active Rhai
operation counter. Native code supports verified scalar operands (`i64`,
`f64`, `bool`, and unit), comparisons, branches, and supported local
operations. Loops call through the Rhai budget on every Grain operation site
and backward edge. Bodies that require Dynamic containers, host calls, caller
scope, or other unsupported semantics stay in Grain.

This revision promotes by call count. The earlier managed lane, time-based
profitability, and benchmark results in the [dogfooding report](../../docs/jit-dogfooding-2026-09-03.md)
belong to the previous hook. The current meter and selector have different
costs and require fresh end-to-end measurements.
