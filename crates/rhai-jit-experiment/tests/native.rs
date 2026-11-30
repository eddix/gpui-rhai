#![cfg(target_arch = "aarch64")]

use std::sync::{Arc, Mutex};

use rhai::grain::{Compiler, Program, Vm};
use rhai::{Dynamic, Engine, EvalAltResult, Scope};
use rhai_jit_experiment::adaptive::{AdaptiveFunctionTier, AdaptiveTierConfig};

fn tier(min_calls: u64) -> AdaptiveFunctionTier {
    AdaptiveFunctionTier::new(AdaptiveTierConfig {
        min_calls,
        ..AdaptiveTierConfig::default()
    })
}

fn program(engine: &Engine, script: &str) -> Program<'static> {
    Compiler::new().compile(&engine.compile(script).unwrap())
}

fn call(
    engine: &Engine,
    program: &Program<'_>,
    args: Vec<Dynamic>,
) -> Result<Dynamic, Box<EvalAltResult>> {
    Vm::new(engine).call_fn(&mut Scope::new(), program, "calculate", args)
}

#[test]
fn promotes_hot_scalar_bodies_and_keeps_distinct_constant_pools() {
    let mut engine = Engine::new();
    let tier = tier(1);
    engine.set_grain_function_executor(Some(Box::new(tier.clone())));
    let add_two = program(&engine, "fn calculate(x) { x + 2 }");
    let add_three = program(&engine, "fn calculate(x) { x + 3 }");
    for expected in [0, 1] {
        assert_eq!(
            call(&engine, &add_two, vec![40_i64.into()])
                .unwrap()
                .as_int(),
            Ok(42)
        );
        assert_eq!(tier.stats()[0].jit_calls, expected);
    }
    for _ in 0..2 {
        assert_eq!(
            call(&engine, &add_three, vec![40_i64.into()])
                .unwrap()
                .as_int(),
            Ok(43)
        );
    }
    let stats = tier.stats();
    assert_eq!(stats.len(), 2);
    assert!(
        stats
            .iter()
            .all(|entry| entry.compiled && entry.jit_calls == 1)
    );
}

#[test]
fn scalar_guards_preserve_fallbacks_and_operator_overrides() {
    let mut engine = Engine::new();
    let tier = tier(0);
    engine.set_grain_function_executor(Some(Box::new(tier.clone())));
    let program = program(&engine, "fn calculate(a, b) { a + b }");
    assert_eq!(
        call(&engine, &program, vec![40_i64.into(), 2.5_f64.into()])
            .unwrap()
            .as_float(),
        Ok(42.5)
    );
    assert_eq!(tier.stats()[0].argument_types, ["int", "float"]);
    assert_eq!(tier.stats()[0].jit_calls, 1);
    assert_eq!(
        call(&engine, &program, vec!["foo".into(), "bar".into()])
            .unwrap()
            .into_string()
            .unwrap(),
        "foobar"
    );
    engine.register_fn("+", |_: i64, _: i64| 17_i64);
    engine.set_fast_operators(false);
    assert_eq!(
        call(&engine, &program, vec![40_i64.into(), 2_i64.into()])
            .unwrap()
            .as_int(),
        Ok(17)
    );
    assert_eq!(tier.stats().len(), 1);
}

#[test]
fn progress_and_budget_match_grain_through_native_loop() {
    let tier = tier(0);
    let code = "fn calculate(n) { let sum = 0; let i = 0; while i < n { sum += i; i += 1; } sum }";
    let run = |accelerated, limit, stop_at| {
        let mut engine = Engine::new();
        if accelerated {
            engine.set_grain_function_executor(Some(Box::new(tier.clone())));
        }
        engine.set_max_operations(limit);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        engine.on_progress(move |count| {
            record.lock().unwrap().push(count);
            (count == stop_at).then(|| Dynamic::from("host stop"))
        });
        let program = program(&engine, code);
        let result = call(&engine, &program, vec![20_i64.into()])
            .map_err(|error| (error.to_string(), error.position()));
        let counts = seen.lock().unwrap().clone();
        (result.map(|value| value.as_int().unwrap()), counts)
    };
    for (limit, stop_at) in [(0, u64::MAX), (15, u64::MAX), (0, 12)] {
        assert_eq!(run(false, limit, stop_at), run(true, limit, stop_at));
    }
    assert_eq!(tier.stats()[0].jit_calls, 3);
    assert!(tier.stats()[0].compiled);
}

#[test]
fn arithmetic_errors_match_grain_at_the_original_instruction() {
    let mut engine = Engine::new();
    let tier = tier(0);
    for (script, args) in [
        ("fn calculate(a, b) { a / b }", [4_i64, 0]),
        ("fn calculate(a, b) { a += b; a }", [i64::MAX, 1]),
    ] {
        let program = program(&engine, script);
        engine.set_grain_function_executor(None);
        let error = call(&engine, &program, args.map(Dynamic::from).into()).unwrap_err();
        engine.set_grain_function_executor(Some(Box::new(tier.clone())));
        let native_error = call(&engine, &program, args.map(Dynamic::from).into()).unwrap_err();
        assert_eq!(format!("{error:?}"), format!("{native_error:?}"));
    }
    assert_eq!(
        tier.stats()
            .iter()
            .map(|entry| entry.jit_calls)
            .sum::<u64>(),
        2
    );
}

#[test]
fn code_cache_enforces_signature_and_executable_buffer_bounds() {
    let mut engine = Engine::new();
    let tier = AdaptiveFunctionTier::new(AdaptiveTierConfig {
        min_calls: 0,
        max_code_bytes: 1,
        max_specializations: 1,
    });
    engine.set_grain_function_executor(Some(Box::new(tier.clone())));
    for (source, value) in [
        ("fn calculate(x) { x + 2 }", 42),
        ("fn calculate(x) { x + 3 }", 43),
    ] {
        assert_eq!(
            call(&engine, &program(&engine, source), vec![40_i64.into()])
                .unwrap()
                .as_int(),
            Ok(value)
        );
    }
    let summary = tier.summary();
    assert_eq!(summary.specializations, 1);
    assert_eq!(summary.allocated_code_bytes, 0);
    assert_eq!(summary.compile_attempts, 2);
    assert_eq!(summary.evictions, 1);
}

#[test]
fn reentrant_native_calls_use_the_same_operation_budget() {
    use rhai::module_resolvers::StaticModuleResolver;
    use rhai::{FnPtr, Module, NativeCallContext, Shared};

    let mut engine = Engine::new();
    engine.set_max_call_levels(64);
    engine.register_fn(
        "bounce",
        |context: NativeCallContext<'_>, function: FnPtr, value: i64| {
            function.call_within_context::<i64>(&context, (value,))
        },
    );
    let library = Shared::new(program(
        &engine,
        r#"
        fn leaf(n) { let sum = 0; let i = 0; while i < n { sum += i; i += 1; } sum }
        fn middle(n) { bounce(Fn("leaf"), n) }
        fn outer(n) { bounce(Fn("middle"), n) }
    "#,
    ));
    let module = Module::eval_grain_as_new(Scope::new(), library, &engine).unwrap();
    let mut resolver = StaticModuleResolver::new();
    resolver.insert("fixture/reentry", module);
    engine.set_module_resolver(resolver);
    let entry = program(
        &engine,
        r#"
        import "fixture/reentry" as reentry;
        reentry::outer(20) + reentry::outer(20)
    "#,
    );

    engine.set_max_operations(1_000);
    let mut ordinary = Vm::new(&engine);
    assert_eq!(ordinary.eval(&entry).unwrap().as_int(), Ok(380));
    let operations = ordinary.into_global_state().num_operations();
    assert!(
        operations >= 40,
        "expected a charge for each loop iteration, got {operations}"
    );

    let tier = tier(0);
    engine.set_grain_function_executor(Some(Box::new(tier.clone())));
    engine.set_max_operations(operations);
    let mut accelerated = Vm::new(&engine);
    assert_eq!(accelerated.eval(&entry).unwrap().as_int(), Ok(380));
    assert_eq!(accelerated.into_global_state().num_operations(), operations);
    assert!(
        tier.stats()
            .iter()
            .any(|entry| entry.name == "leaf" && entry.jit_calls == 2)
    );
    engine.set_max_operations(operations - 1);
    let error = Vm::new(&engine).eval(&entry).unwrap_err();
    assert!(matches!(
        error.unwrap_inner(),
        EvalAltResult::ErrorTooManyOperations(..)
    ));
}
