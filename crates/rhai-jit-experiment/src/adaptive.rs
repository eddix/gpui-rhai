use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use rhai::grain::{CompiledFunction, FunctionCall, FunctionExecutor, OperationBudget};
use rhai::{Dynamic, Engine, EvalAltResult, Position, Shared};

use crate::jit_aarch64::{CompiledChunk, compile};
use crate::typed::{Instruction, ValueKind, instructions, specialize};

const MAX_ARGUMENTS: usize = 64;
const MAX_OPERANDS: u16 = 64;
const MAX_BYTECODE_BYTES: usize = 4 * 1024;

/// Promotion threshold and cache bounds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdaptiveTierConfig {
    /// Number of eligible calls to leave to Grain before compiling.
    pub min_calls: u64,
    /// Maximum executable buffer capacity owned by cached entries.
    pub max_code_bytes: usize,
    /// Maximum cached signatures, including cold and rejected entries.
    pub max_specializations: usize,
}

impl Default for AdaptiveTierConfig {
    fn default() -> Self {
        Self {
            min_calls: 32,
            max_code_bytes: 16 * 1024 * 1024,
            max_specializations: 256,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct FunctionKey {
    name: String,
    arguments: Vec<ValueKind>,
    // Contains resolved constant values and operators instead of pool indices.
    // Positions belong in the key because cached bodies report errors and ticks.
    body: Vec<(Instruction, Position)>,
}

struct Body {
    code: CompiledChunk,
    positions: BTreeMap<u32, Position>,
    jit_calls: AtomicU64,
}

impl CompiledFunction for Body {
    fn execute(
        &self,
        arguments: &[Dynamic],
        budget: &mut OperationBudget<'_>,
    ) -> Result<Dynamic, Box<EvalAltResult>> {
        self.jit_calls.fetch_add(1, Ordering::Relaxed);
        self.code.run(arguments, budget, &self.positions)
    }
}

#[derive(Default)]
struct Entry {
    visits: u64,
    last_used: u64,
    attempted: bool,
    body: Option<Shared<Body>>,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<FunctionKey, Entry>,
    sequence: u64,
    compile_attempts: u64,
    evictions: u64,
    allocated_code_bytes: usize,
}

impl Cache {
    fn evict(&mut self, keep: &FunctionKey) -> bool {
        let victim = self
            .entries
            .iter()
            .filter(|(key, _)| *key != keep)
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone());
        let Some(victim) = victim else { return false };
        if let Some(body) = self.entries.remove(&victim).and_then(|entry| entry.body) {
            self.allocated_code_bytes -= body.code.allocation_size();
        }
        self.evictions += 1;
        true
    }
}

/// Counts for one retained specialization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdaptiveFunctionStats {
    pub name: String,
    pub argument_types: Vec<&'static str>,
    pub jit_calls: u64,
    pub compile_attempted: bool,
    pub compiled: bool,
}

/// Current cache usage and lifetime compile/eviction counts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdaptiveTierSummary {
    pub specializations: usize,
    pub allocated_code_bytes: usize,
    pub compile_attempts: u64,
    pub evictions: u64,
}

/// Promote hot scalar Grain functions to native code and leave other calls to Grain.
#[derive(Clone)]
pub struct AdaptiveFunctionTier {
    config: AdaptiveTierConfig,
    cache: Shared<Mutex<Cache>>,
}

impl AdaptiveFunctionTier {
    pub fn new(config: AdaptiveTierConfig) -> Self {
        Self {
            config,
            cache: Shared::new(Mutex::new(Cache::default())),
        }
    }

    /// An owned selector for the gpui-rhai adapter or another Rhai host.
    pub fn executor(&self) -> Shared<dyn FunctionExecutor> {
        Shared::new(self.clone())
    }

    pub fn stats(&self) -> Vec<AdaptiveFunctionStats> {
        let cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stats: Vec<_> = cache
            .entries
            .iter()
            .map(|(key, entry)| AdaptiveFunctionStats {
                name: key.name.clone(),
                argument_types: key.arguments.iter().map(|kind| kind.name()).collect(),
                jit_calls: entry
                    .body
                    .as_ref()
                    .map_or(0, |body| body.jit_calls.load(Ordering::Relaxed)),
                compile_attempted: entry.attempted,
                compiled: entry.body.is_some(),
            })
            .collect();
        stats.sort_by(|left, right| {
            right
                .jit_calls
                .cmp(&left.jit_calls)
                .then_with(|| left.name.cmp(&right.name))
        });
        stats
    }

    pub fn summary(&self) -> AdaptiveTierSummary {
        let cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        AdaptiveTierSummary {
            specializations: cache.entries.len(),
            allocated_code_bytes: cache.allocated_code_bytes,
            compile_attempts: cache.compile_attempts,
            evictions: cache.evictions,
        }
    }
}

impl FunctionExecutor for AdaptiveFunctionTier {
    fn select(
        &self,
        engine: &Engine,
        call: &FunctionCall<'_, '_>,
    ) -> Option<Shared<dyn CompiledFunction>> {
        if self.config.max_specializations == 0
            || self.config.max_code_bytes == 0
            || !engine.fast_operators()
            || !engine.allow_shadowing()
            || call.arguments.len() > MAX_ARGUMENTS
            || call.chunk.max_stack() > MAX_OPERANDS
            || call.chunk.body(call.program.code()).len() > MAX_BYTECODE_BYTES
        {
            return None;
        }

        let arguments = call
            .arguments
            .iter()
            .map(ValueKind::of)
            .collect::<Option<Vec<_>>>()?;
        let body = instructions(call.program, call.chunk)
            .ok()?
            .into_iter()
            .map(|instruction| {
                let position = call.program.position(instruction.pc as usize);
                (instruction, position)
            })
            .collect();
        let key = FunctionKey {
            name: call.name.to_owned(),
            arguments,
            body,
        };
        let mut cache = self.cache.lock().ok()?;
        if !cache.entries.contains_key(&key) {
            if cache.entries.len() >= self.config.max_specializations {
                cache.evict(&key);
            }
            cache.entries.insert(key.clone(), Entry::default());
        }
        cache.sequence = cache.sequence.saturating_add(1);
        let sequence = cache.sequence;
        let entry = cache.entries.get_mut(&key)?;
        entry.last_used = sequence;
        if entry.attempted {
            let body = entry
                .body
                .as_ref()
                .filter(|body| body.code.fits_scope(engine.max_variables()))?;
            let body = Shared::clone(body);
            return Some(body);
        }
        entry.visits = entry.visits.saturating_add(1);
        if entry.visits <= self.config.min_calls {
            return None;
        }
        entry.attempted = true;
        cache.compile_attempts += 1;
        let ir = specialize(
            key.body.iter().map(|(op, _)| op.clone()).collect(),
            &key.arguments,
        )
        .ok()?;
        let code = compile(&ir).ok()?;
        let bytes = code.allocation_size();
        let available = self.config.max_code_bytes.checked_sub(bytes)?;
        while cache.allocated_code_bytes > available {
            if !cache.evict(&key) {
                return None;
            }
        }
        let body = Shared::new(Body {
            code,
            positions: key
                .body
                .iter()
                .map(|(op, position)| (op.pc, *position))
                .collect(),
            jit_calls: AtomicU64::new(0),
        });
        cache.allocated_code_bytes += bytes;
        cache.entries.get_mut(&key)?.body = Some(Shared::clone(&body));
        body.code
            .fits_scope(engine.max_variables())
            .then_some(body as Shared<dyn CompiledFunction>)
    }
}
