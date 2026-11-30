//! Opt-in Grain execution for gpui-rhai named entry points.

use std::rc::Rc;

use gpui_rhai::{ExperimentalCompiledScript, ExperimentalScriptBackend};
use rhai::grain::{Compiler, FunctionExecutor, Program, Vm};
use rhai::{AST, Dynamic, Engine, EvalAltResult, Module, Scope, Shared};

/// Compile named script entries to Grain and optionally install a function executor.
#[derive(Clone, Default)]
pub struct GrainScriptBackend {
    executor: Option<Shared<dyn FunctionExecutor>>,
}

impl GrainScriptBackend {
    /// Construct the adapter. `None` runs Grain without external execution.
    pub const fn new(executor: Option<Shared<dyn FunctionExecutor>>) -> Self {
        Self { executor }
    }
}

struct SharedExecutor(Shared<dyn FunctionExecutor>);

impl FunctionExecutor for SharedExecutor {
    fn select(
        &self,
        engine: &Engine,
        call: &rhai::grain::FunctionCall<'_, '_>,
    ) -> Option<rhai::Shared<dyn rhai::grain::CompiledFunction>> {
        self.0.select(engine, call)
    }
}

impl ExperimentalScriptBackend for GrainScriptBackend {
    fn configure_engine(&self, engine: &mut Engine, enabled: bool) {
        let executor = if enabled {
            self.executor
                .clone()
                .map(|executor| Box::new(SharedExecutor(executor)) as Box<dyn FunctionExecutor>)
        } else {
            None
        };
        engine.set_grain_function_executor(executor);
    }

    fn compile(&self, ast: &AST) -> Rc<dyn ExperimentalCompiledScript> {
        Rc::new(CompiledGrainScript {
            program: Compiler::new().compile(ast),
            lib: ast.shared_lib().clone(),
        })
    }
}

struct CompiledGrainScript {
    program: Program<'static>,
    lib: Shared<Module>,
}

impl ExperimentalCompiledScript for CompiledGrainScript {
    fn call_fn(
        &self,
        engine: &Engine,
        name: &str,
        args: Vec<Dynamic>,
    ) -> Result<Dynamic, Box<EvalAltResult>> {
        let mut global = engine.new_global_runtime_state();
        // `Vm::call_fn` does not stack the entry AST library unless the Grain
        // compiler fell back to AST walking. Seed `global.lib[0]` with the
        // entry library so lexical `Fn("...")` callbacks, array `.sort`/`.map`
        // closures, and `capture_entry_retained` resolve entry functions.
        if !self.lib.is_empty() {
            global.lib.push(self.lib.clone());
        }
        Vm::with_global_state(engine, global).call_fn(&mut Scope::new(), &self.program, name, args)
    }
}
