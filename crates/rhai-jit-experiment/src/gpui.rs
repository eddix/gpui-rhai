//! Opt-in Grain execution for gpui-rhai named entry points.

use std::rc::Rc;

use gpui_rhai::{ExperimentalCompiledScript, ExperimentalScriptBackend};
use rhai::grain::{Compiler, FunctionExecutor, Program, Vm};
use rhai::{AST, Dynamic, Engine, EvalAltResult, Scope, Shared};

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
        Rc::new(CompiledGrainScript(Compiler::new().compile(ast)))
    }
}

struct CompiledGrainScript(Program<'static>);

impl ExperimentalCompiledScript for CompiledGrainScript {
    fn call_fn(
        &self,
        engine: &Engine,
        name: &str,
        args: Vec<Dynamic>,
    ) -> Result<Dynamic, Box<EvalAltResult>> {
        Vm::new(engine).call_fn(&mut Scope::new(), &self.0, name, args)
    }
}
