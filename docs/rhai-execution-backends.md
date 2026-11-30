# Rhai execution backends

The AST interpreter is the production backend and the semantic oracle.
Named entry, lifecycle, and root-render calls pass through a shared dispatch
point. Stored callbacks and incremental component recipes retain their
existing Rhai invocation contexts.

`grain-backend` enables the characterization suite. It compares registered
native calls, imports, named functions, curried function pointers, structured
values, and diagnostics. It also records the known difference in the division
error's function-call frame.

```sh
cargo test -p gpui-rhai --features grain-backend backend::tests
```

The optional `experimental-backend` feature lets a host install an executor
before compiling a script generation. The interface uses only official Rhai
types. The unpublished [Grain JIT adapter](../crates/rhai-jit-experiment/README.md)
implements it against the experiment workspace's fixed Rhai Git patch. Hosts
that opt in can also evaluate modules through Grain using
`RestrictedModuleResolver::with_grain()` before compiling literal imports.

Promotion and machine code generation live in the experimental crate. Rhai
supplies the resolved function boundary and the normal invocation operation
counter. The [September dogfooding report](jit-dogfooding-2026-09-03.md)
records the previous hook and should be read as historical performance data.
