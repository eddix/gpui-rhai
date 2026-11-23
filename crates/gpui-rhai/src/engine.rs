#[cfg(feature = "experimental-backend")]
use std::any::type_name;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rhai::{
    AST, ASTNode, Array, Dynamic, Engine, EvalAltResult, Expr, FnPtr, FuncArgs, FuncRegistration,
    ImmutableString, Map, Module, ModuleResolver, Position, Scope, Stmt,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::asset::{AssetId, ImageDecodeHandle, asset_id_from_script};
use crate::backend::{AstInterpreter, ExecutionBackend};
#[cfg(feature = "experimental-backend")]
use crate::backend::{ExperimentalCompiledScript, ExperimentalScriptBackend};
use crate::canvas::register_canvas_api;
use crate::column_resize::{
    ColumnMeasurementRegistry, ColumnResizePrimitiveHandler, IntrinsicTextMeasurePrimitiveHandler,
    column_resize_primitive_descriptor, intrinsic_text_measure_primitive_descriptor,
};
use crate::component::{ComponentExportCollector, ComponentExportError, ComponentRegistry};
use crate::context::{UiContext, register_ui_context_api};
use crate::date::register_date_api;
use crate::drag_drop::{
    DragSourcePrimitiveHandler, DropZonePrimitiveHandler, drag_source_primitive_descriptor,
    drop_zone_primitive_descriptor,
};
use crate::draggable::{DraggablePrimitiveHandler, draggable_primitive_descriptor};
use crate::motion::register_motion_api;
use crate::node::{
    asset_image_node, box_node, canvas_node, column_node, directional_asset_image_node,
    directional_image_node, error_boundary_node, fragment_node, generic_directional_image_node,
    generic_image_node, image_node, inline_prose_node, layer_node, lazy_error_boundary_node,
    motion_group_node, overlay_node, rich_text_node, row_node, span_value, stack_node, svg_node,
    text_node,
};
use crate::pan_zoom::{PanZoomPrimitiveHandler, pan_zoom_primitive_descriptor};
use crate::primitive::{PrimitiveDescriptor, PrimitiveError, PrimitiveHandler, PrimitiveRegistry};
use crate::range_input::{RangeInputPrimitiveHandler, range_input_primitive_descriptor};
use crate::range_slider::{RangeSliderPrimitiveHandler, range_slider_primitive_descriptor};
use crate::resizable::{ResizablePrimitiveHandler, resizable_primitive_descriptor};
use crate::rotatable::{RotatablePrimitiveHandler, rotatable_primitive_descriptor};
use crate::selection_area::{SelectionAreaPrimitiveHandler, selection_area_primitive_descriptor};
use crate::sortable::{SortablePrimitiveHandler, sortable_primitive_descriptor};
use crate::split_resize::{SplitResizePrimitiveHandler, split_resize_primitive_descriptor};
use crate::style::register_style_api;
use crate::text_area::{
    TextAreaPrimitiveHandler, register_text_area_api, text_area_primitive_descriptor,
};
use crate::text_input::{TextInputPrimitiveHandler, text_input_primitive_descriptor};
use crate::value::OpaqueHandle;
use crate::{
    ComponentInstancePath, ComponentStateSchema, EventSchema, ExecutionPhase, Length, ModuleId,
    RenderStateTransaction, UiNode, UiRuntimeState, UiValue,
};
use crate::{SubscriptionHandle, TaskHandle};

#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ScriptGeneration(u64);

impl ScriptGeneration {
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn initial() -> Self {
        Self(1)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl fmt::Display for ScriptGeneration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionOperation {
    Compile,
    Render,
    /// A formal-component subtree returned without executing its Rhai render.
    /// The payload is the number of retained formal component instances in the
    /// reused subtree, including its root.
    ComponentReuse(usize),
    VirtualCollection(String),
    Lifecycle(String),
    Callback(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionTiming {
    pub operation: ExecutionOperation,
    pub source: String,
    pub duration: Duration,
    pub operations: u64,
    /// The effective Host quota captured at the start of this execution.
    pub operation_limit: u64,
    /// Cumulative consumption of the enclosing execution round. `operations`
    /// remains this timing span's delta for performance attribution.
    pub round_operations: u64,
    pub operation_semantics: u32,
    pub slow: bool,
    pub succeeded: bool,
}

pub const OPERATION_SEMANTICS_VERSION: u32 = 2;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("failed to compile Rhai UI source: {0}")]
    Compile(#[source] Box<EvalAltResult>),
    #[error("failed to evaluate Rhai UI source: {0}")]
    Evaluate(#[source] Box<EvalAltResult>),
    #[error("callback `{name}` is invalid: {source}")]
    CallbackDefinition {
        name: String,
        #[source]
        source: Box<EvalAltResult>,
    },
    #[error("callback `{name}` cannot be retained: {source}")]
    RetainedCallback {
        name: String,
        source: ScriptCallbackDefinitionError,
    },
    #[error(
        "callback `{name}` belongs to script generation {callback_generation}, but current generation is {current_generation}"
    )]
    StaleCallback {
        name: String,
        callback_generation: ScriptGeneration,
        current_generation: ScriptGeneration,
    },
    #[error("callback `{name}` belongs to an unmounted incarnation of component `{component}`")]
    StaleComponentCallback {
        name: String,
        component: ComponentInstancePath,
    },
    #[error("component runtime failed: {0}")]
    ComponentRuntime(String),
    #[error("component invocation `{0}` is not retained in the active generation")]
    MissingComponentInvocation(ComponentInstancePath),
    #[error("invalid script import: {0}")]
    Import(String),
    #[error(
        "compiled Rhai source contains an assignment target that Rhai 1.26 cannot evaluate safely at {0}"
    )]
    InvalidAssignmentTarget(Position),
}

#[derive(Debug, Error)]
pub enum ScriptCallbackDefinitionError {
    #[error("anonymous or capturing functions cannot escape one synchronous Rhai evaluation")]
    Anonymous,
    #[error("curried argument {index} cannot cross the retained callback boundary: {source}")]
    InvalidCurry {
        index: usize,
        source: crate::UiValueError,
    },
}

/// Private provenance carried inside a callback prop while a formal component
/// renders. Rhai clones curried values when a callback is forwarded, so this
/// survives arbitrary component depth without adding a public constructor or
/// type. Components treat callback props as opaque; the marker is stripped
/// before the callback crosses the retained boundary.
#[derive(Clone, Debug)]
struct ComponentCallbackBinding {
    component: ComponentInstancePath,
    incarnation: crate::ComponentIncarnation,
    events: BTreeMap<String, EventSchema>,
    context: Option<crate::invocation::ScriptInvocationContext>,
    is_node_factory: bool,
}

#[derive(Clone)]
pub struct CompiledUi {
    ast: AST,
    generation: ScriptGeneration,
    /// Generation-bound implementation selected before this script compiled.
    #[cfg(feature = "experimental-backend")]
    backend: Option<Rc<dyn ExperimentalCompiledScript>>,
}

#[derive(Clone, Debug)]
pub struct ScriptCallback {
    function: FnPtr,
    curry: Vec<UiValue>,
    generation: ScriptGeneration,
    component: Option<ComponentInstancePath>,
    incarnation: Option<crate::ComponentIncarnation>,
    events: BTreeMap<String, EventSchema>,
    #[allow(deprecated)]
    native_context: Option<crate::invocation::ScriptInvocationContext>,
    is_node_factory: bool,
}

impl PartialEq for ScriptCallback {
    fn eq(&self, other: &Self) -> bool {
        self.name() == other.name()
            && self.curry == other.curry
            && self.generation == other.generation
            && self.component == other.component
            && self.incarnation == other.incarnation
            && self.is_node_factory == other.is_node_factory
            && (match (&self.native_context, &other.native_context) {
                (Some(left), Some(right)) => left.same_environment(right),
                (None, None) => true,
                _ => false,
            })
    }
}

impl Eq for ScriptCallback {}

impl ScriptCallback {
    #[must_use]
    pub fn name(&self) -> &str {
        self.function.fn_name()
    }

    #[must_use]
    pub fn generation(&self) -> ScriptGeneration {
        self.generation
    }

    pub(crate) fn try_from_fn_ptr(
        mut function: FnPtr,
        generation: ScriptGeneration,
    ) -> Result<Self, ScriptCallbackDefinitionError> {
        if function.is_anonymous() {
            return Err(ScriptCallbackDefinitionError::Anonymous);
        }
        let lexical_context = crate::invocation::take_function_environment(&mut function);
        let mut binding = None;
        let mut curry = Vec::new();
        for (index, value) in function.iter_curry().cloned().enumerate() {
            if value.is::<ComponentCallbackBinding>() {
                binding = Some(value.cast::<ComponentCallbackBinding>());
                continue;
            }
            curry.push(
                UiValue::from_dynamic(value).map_err(|source| {
                    ScriptCallbackDefinitionError::InvalidCurry { index, source }
                })?,
            );
        }
        function.set_curry(curry.iter().cloned().map(UiValue::into_dynamic));
        let (component, incarnation, events, native_context, is_node_factory) = binding
            .map_or_else(
                || (None, None, BTreeMap::new(), None, false),
                |binding| {
                    (
                        Some(binding.component),
                        Some(binding.incarnation),
                        binding.events,
                        binding.context,
                        binding.is_node_factory,
                    )
                },
            );
        Ok(Self {
            function,
            curry,
            generation,
            component,
            incarnation,
            events,
            native_context: lexical_context.or(native_context),
            is_node_factory,
        })
    }

    pub(crate) fn bind_generation(&mut self, generation: ScriptGeneration) {
        self.generation = generation;
    }

    #[cfg(test)]
    pub(crate) fn bind_component_if_unset(
        &mut self,
        component: ComponentInstancePath,
        events: BTreeMap<String, EventSchema>,
    ) {
        if self.component.is_none() {
            self.component = Some(component);
            self.events = events;
        }
    }

    pub(crate) fn bind_component_scope_if_unset(
        &mut self,
        component: &ComponentInstancePath,
        incarnation: crate::ComponentIncarnation,
        events: BTreeMap<String, EventSchema>,
    ) {
        if self.component.is_none() {
            self.component = Some(component.clone());
            self.events = events;
        }
        if self.component.as_ref() == Some(component) && self.incarnation.is_none() {
            self.incarnation = Some(incarnation);
        }
    }

    pub(crate) fn bind_native_context_if_unset(
        &mut self,
        context: crate::invocation::ScriptInvocationContext,
    ) {
        if self.native_context.is_none() {
            self.native_context = Some(context);
        }
    }

    pub(crate) fn component(&self) -> Option<&ComponentInstancePath> {
        self.component.as_ref()
    }

    pub(crate) const fn incarnation(&self) -> Option<crate::ComponentIncarnation> {
        self.incarnation
    }

    pub(crate) fn events(&self) -> &BTreeMap<String, EventSchema> {
        &self.events
    }

    pub(crate) fn native_context(&self) -> Option<&crate::invocation::ScriptInvocationContext> {
        self.native_context.as_ref()
    }

    pub(crate) const fn is_node_factory(&self) -> bool {
        self.is_node_factory
    }

    pub(crate) fn render_node(
        &self,
        call: &rhai::NativeCallContext<'_>,
        context: UiContext,
        detail: Dynamic,
    ) -> Result<UiNode, Box<EvalAltResult>> {
        let args = (context, detail);
        if let Some(environment) = &self.native_context {
            environment.call_synchronous(call, &self.function, args)
        } else {
            self.function.call_within_context(call, args)
        }
    }

    /// The scope a bound Node factory calls back into: where it was bound.
    fn factory_scope_binding(&self) -> Option<ComponentCallbackBinding> {
        Some(ComponentCallbackBinding {
            component: self.component.clone()?,
            incarnation: self.incarnation?,
            events: self.events.clone(),
            context: self.native_context.clone(),
            is_node_factory: false,
        })
    }

    pub(crate) fn bind_node_factory(
        mut function: FnPtr,
        context: &UiContext,
        call: &rhai::NativeCallContext<'_>,
    ) -> FnPtr {
        let mut already_bound = false;
        for value in function.iter_curry_mut() {
            if value.is::<ComponentCallbackBinding>() {
                let mut binding = value.clone_cast::<ComponentCallbackBinding>();
                binding.is_node_factory = true;
                *value = Dynamic::from(binding);
                already_bound = true;
            }
        }
        if !already_bound {
            function.add_curry(Dynamic::from(ComponentCallbackBinding {
                component: context.callback_component_path().clone(),
                incarnation: context.callback_component_incarnation(),
                events: context.callback_event_schemas().clone(),
                context: Some(crate::invocation::ScriptInvocationContext::capture_retained(call)),
                is_node_factory: true,
            }));
        }
        function
    }
}

impl CompiledUi {
    /// Bind an optional executor to one immutable compiled generation.
    fn new(
        ast: AST,
        generation: ScriptGeneration,
        #[cfg(feature = "experimental-backend")] backend: Option<&dyn ExperimentalScriptBackend>,
    ) -> Self {
        Self {
            #[cfg(feature = "experimental-backend")]
            backend: backend.map(|backend| backend.compile(&ast)),
            ast,
            generation,
        }
    }

    #[must_use]
    pub fn generation(&self) -> ScriptGeneration {
        self.generation
    }

    /// Run one named function through the generation's selected executor.
    /// Everything else goes through the AST oracle.
    #[inline]
    pub(crate) fn call_named<T, Args>(
        &self,
        engine: &Engine,
        name: &str,
        args: Args,
    ) -> Result<T, Box<rhai::EvalAltResult>>
    where
        T: rhai::Variant + Clone,
        Args: rhai::FuncArgs,
    {
        #[cfg(feature = "experimental-backend")]
        if let Some(backend) = &self.backend {
            let mut values = Vec::new();
            args.parse(&mut values);
            return backend.call_fn(engine, name, values).and_then(|result| {
                result.try_cast_result().map_err(|result| {
                    let result_type = engine.map_type_name(result.type_name());
                    let cast_type = match type_name::<T>() {
                        typ if typ.contains("::") => engine.map_type_name(typ),
                        typ => typ,
                    };
                    Box::new(EvalAltResult::ErrorMismatchOutputType(
                        cast_type.into(),
                        result_type.into(),
                        Position::NONE,
                    ))
                })
            });
        }
        AstInterpreter::call_fn(engine, &self.ast, &mut rhai::Scope::new(), name, args)
    }

    #[must_use]
    pub fn has_function(&self, name: &str, parameter_count: usize) -> bool {
        self.ast
            .iter_functions()
            .any(|function| function.name == name && function.params.len() == parameter_count)
    }
}

struct ActiveComponentRender {
    root_context: UiContext,
    stack: Vec<ComponentInstancePath>,
    contexts: Vec<UiContext>,
    seen: BTreeSet<ComponentInstancePath>,
    positions: BTreeMap<String, usize>,
    transaction: RenderStateTransaction,
    generation: ScriptGeneration,
    state_snapshot: crate::StateStore,
    event_handlers: BTreeMap<(ComponentInstancePath, String), ScriptCallback>,
    invocations: BTreeMap<ComponentInstancePath, ComponentInvocationRecipe>,
    effect_keys: Vec<Option<BTreeSet<String>>>,
    effects: BTreeMap<crate::EffectId, crate::EffectDescriptor>,
    timers: BTreeMap<crate::TimerId, crate::TimerDescriptor>,
    signals: BTreeMap<crate::SignalId, crate::signal::SignalDescriptor>,
    element_refs: BTreeSet<crate::ElementRefId>,
    virtual_collections: BTreeMap<crate::VirtualCollectionId, VirtualCollectionRecipe>,
    environment: ComponentRenderEnvironment,
    reuse: Option<ComponentReuseSnapshot>,
    reused: Vec<(String, usize)>,
    failed_component: Option<ComponentInstancePath>,
    /// The Node factories rendering, innermost last ([`FactoryScope`]).
    factory_scopes: Vec<FactoryScope>,
}

/// A Node factory while it renders for the component that received it. The
/// factory runs with the receiving component's `ctx`, but the callbacks it
/// creates belong to the scope that bound it: the nodes it returns and the
/// components it renders directly call back into that scope.
struct FactoryScope {
    /// The receiving component's callback scope.
    receiver: ComponentInstancePath,
    /// The scope that bound the factory.
    binding: ComponentCallbackBinding,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ComponentRenderEnvironment {
    theme_generation: Option<u64>,
    component_style_generation: u64,
    locale_generation: Option<u64>,
    calendar_day: crate::GregorianDate,
}

#[derive(Clone)]
struct ComponentReusePlan {
    previous_root: Rc<UiNode>,
    subtrees: crate::node::ComponentSubtreeIndex,
    dirty: BTreeSet<ComponentInstancePath>,
}

impl ComponentReusePlan {
    fn new(previous_root: Rc<UiNode>, dirty: BTreeSet<ComponentInstancePath>) -> Self {
        let subtrees = crate::node::ComponentSubtreeIndex::new(&previous_root);
        Self {
            previous_root,
            subtrees,
            dirty,
        }
    }
}

#[derive(Clone)]
struct ComponentReuseSnapshot {
    previous_root: Rc<UiNode>,
    subtrees: crate::node::ComponentSubtreeIndex,
    dirty: BTreeSet<ComponentInstancePath>,
    invocations: BTreeMap<ComponentInstancePath, ComponentInvocationRecipe>,
    event_handlers: BTreeMap<(ComponentInstancePath, String), ScriptCallback>,
    effects: BTreeMap<crate::EffectId, crate::EffectDescriptor>,
    timers: BTreeMap<crate::TimerId, crate::TimerDescriptor>,
    signals: BTreeMap<crate::SignalId, crate::signal::SignalDescriptor>,
    element_refs: BTreeSet<crate::ElementRefId>,
    virtual_collections: BTreeMap<crate::VirtualCollectionId, VirtualCollectionRecipe>,
}

struct ReusedComponentScope {
    node: UiNode,
    invocations: BTreeMap<ComponentInstancePath, ComponentInvocationRecipe>,
    event_handlers: BTreeMap<(ComponentInstancePath, String), ScriptCallback>,
    resources: ReusedComponentResources,
}

struct ReusedComponentResources {
    effects: BTreeMap<crate::EffectId, crate::EffectDescriptor>,
    timers: BTreeMap<crate::TimerId, crate::TimerDescriptor>,
    signals: BTreeMap<crate::SignalId, crate::signal::SignalDescriptor>,
    element_refs: BTreeSet<crate::ElementRefId>,
    virtual_collections: BTreeMap<crate::VirtualCollectionId, VirtualCollectionRecipe>,
}

#[derive(Clone, Debug)]
struct VirtualCollectionRecipe {
    id: crate::VirtualCollectionId,
    data: crate::VirtualCollectionData,
    renderer: FnPtr,
    renderer_context: crate::invocation::ScriptInvocationContext,
    context: UiContext,
    generation: ScriptGeneration,
    /// Items rendered beyond the needed ones when a scroll needs new items.
    batch_items: usize,
    /// Items released from the realized range, shared by the clones of this
    /// recipe. A new render of the collection makes a new recipe, so what it
    /// kept is dropped with the data and renderer it was rendered from.
    offscreen: Rc<RefCell<OffscreenItems>>,
}

/// Rendered items a virtual collection keeps after they leave its realized
/// range, by index into its recipe's data, least recently released first.
#[derive(Debug, Default)]
struct OffscreenItems {
    capacity: usize,
    items: BTreeMap<usize, UiNode>,
    order: VecDeque<usize>,
}

impl OffscreenItems {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            ..Self::default()
        }
    }

    /// Keep `node`, released at `index`, dropping the least recently released
    /// items beyond the capacity.
    fn keep(&mut self, index: usize, node: UiNode) {
        if self.capacity == 0 {
            return;
        }
        if self.items.insert(index, node).is_some() {
            self.order.retain(|kept| *kept != index);
        }
        self.order.push_back(index);
        while self.items.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.items.remove(&oldest);
        }
    }

    /// Take back the item kept for `index`.
    fn take(&mut self, index: usize) -> Option<UiNode> {
        let node = self.items.remove(&index)?;
        self.order.retain(|kept| *kept != index);
        Some(node)
    }
}

type ActiveComponentRenderState = Rc<RefCell<Option<ActiveComponentRender>>>;

#[derive(Clone)]
struct PendingComponentCommit {
    root: ComponentInstancePath,
    previous: BTreeSet<ComponentInstancePath>,
    retained_root: Option<ComponentInstancePath>,
    transaction: RenderStateTransaction,
    event_handlers: BTreeMap<(ComponentInstancePath, String), ScriptCallback>,
}

#[derive(Clone, Debug)]
pub struct ComponentInvocationRecipe {
    path: ComponentInstancePath,
    parent: ComponentInstancePath,
    component: ModuleId,
    export: String,
    declared_key: Option<String>,
    props: crate::ComponentProps,
    script_props: Map,
    component_context: UiContext,
    style_parts: Rc<BTreeSet<String>>,
    caller_context: UiContext,
    part_styles: BTreeMap<String, crate::Style>,
    event_callbacks: Vec<(String, FnPtr)>,
    component_events: BTreeMap<String, EventSchema>,
    declared_effects: BTreeSet<String>,
    render: FnPtr,
    snapshot: crate::node::ComponentOwnedSnapshot,
    context: crate::invocation::ScriptInvocationContext,
    generation: ScriptGeneration,
    environment: ComponentRenderEnvironment,
    reusable: bool,
}

#[derive(Clone)]
pub(crate) struct RegisteredComponentRender {
    generation: ScriptGeneration,
    render: FnPtr,
}

type ComponentRenderRegistry = Rc<RefCell<BTreeMap<ModuleId, RegisteredComponentRender>>>;

impl ComponentInvocationRecipe {
    #[must_use]
    pub fn path(&self) -> &ComponentInstancePath {
        &self.path
    }

    #[must_use]
    pub fn parent(&self) -> &ComponentInstancePath {
        &self.parent
    }

    #[must_use]
    pub fn component(&self) -> &ModuleId {
        &self.component
    }

    #[must_use]
    pub fn export(&self) -> &str {
        &self.export
    }

    #[must_use]
    pub fn declared_key(&self) -> Option<&str> {
        self.declared_key.as_deref()
    }

    #[must_use]
    pub fn props(&self) -> &crate::ComponentProps {
        &self.props
    }

    #[must_use]
    pub fn render_name(&self) -> &str {
        self.render.fn_name()
    }

    #[must_use]
    pub fn has_invocation_context(&self) -> bool {
        let _ = &self.context;
        true
    }

    #[must_use]
    pub fn generation(&self) -> ScriptGeneration {
        self.generation
    }
}

pub struct RuntimeEngine {
    engine: Engine,
    generation: ScriptGeneration,
    preparation_generation: Option<ScriptGeneration>,
    component_exports: ComponentExportCollector,
    evaluation_generation: Rc<Cell<ScriptGeneration>>,
    primitives: PrimitiveRegistry,
    primitive_modules: BTreeMap<String, Module>,
    timings: RefCell<Vec<ExecutionTiming>>,
    last_failed_timing: RefCell<Option<ExecutionTiming>>,
    last_failed_component: RefCell<Option<ComponentInstancePath>>,
    operation_tracker: Rc<OperationTracker>,
    operation_limit: Rc<Cell<u64>>,
    slow_threshold: Duration,
    component_render: ActiveComponentRenderState,
    /// Optional alternate executor attached to future compiled generations.
    #[cfg(feature = "experimental-backend")]
    experimental_backend: Option<Rc<dyn ExperimentalScriptBackend>>,
    component_invocations: BTreeMap<ComponentInstancePath, ComponentInvocationRecipe>,
    component_effects: BTreeMap<crate::EffectId, crate::EffectDescriptor>,
    component_timers: BTreeMap<crate::TimerId, crate::TimerDescriptor>,
    component_signals: BTreeMap<crate::SignalId, crate::signal::SignalDescriptor>,
    component_element_refs: BTreeSet<crate::ElementRefId>,
    pending_component_commits: BTreeMap<ComponentInstancePath, PendingComponentCommit>,
    component_renderers: ComponentRenderRegistry,
    virtual_collection_policy: Rc<Cell<crate::VirtualCollectionPolicy>>,
    native_handlers: crate::NativeHandlerRegistry,
    syntax_registry: crate::SyntaxRegistry,
    document_runtime: crate::DocumentRuntimeConfig,
    #[cfg(feature = "charts")]
    chart_transforms: crate::ChartTransformRegistry,
    #[cfg(feature = "charts")]
    chart_geo: crate::ChartGeoRegistry,
    #[cfg(feature = "charts")]
    chart_series: crate::ChartSeriesRegistry,
    #[cfg(feature = "charts")]
    chart_formatters: crate::ChartFormatterRegistry,
    virtual_collections: BTreeMap<crate::VirtualCollectionId, VirtualCollectionRecipe>,
}

pub const DEFAULT_SCRIPT_OPERATION_LIMIT: u64 = 1_000_000;

#[derive(Debug, Default)]
struct OperationTracker {
    last_absolute: Cell<u64>,
    total: Cell<u64>,
}

impl OperationTracker {
    fn begin(&self, inherited_base: u64) {
        self.last_absolute.set(inherited_base);
        self.total.set(0);
    }

    fn observe(&self, absolute: u64) -> u64 {
        let last_absolute = self.last_absolute.get();
        let delta = if absolute >= last_absolute {
            absolute - last_absolute
        } else {
            // Returning from a nested evaluator resumes a smaller parent
            // counter. Rhai invokes progress once per operation, so the first
            // lower observation represents one newly consumed parent step.
            1
        };
        let total = self.total.get().saturating_add(delta);
        self.total.set(total);
        self.last_absolute.set(absolute);
        total
    }

    fn align(&self, inherited_base: u64) {
        // Stored NativeCallContext values clone the absolute counter captured
        // in an earlier evaluator. Align only that absolute baseline before a
        // retained call; the current execution session's aggregate must remain
        // intact across multiple dirty components or virtual items.
        self.last_absolute.set(inherited_base);
    }
}

#[derive(Clone, Copy)]
struct ExecutionTimingStart {
    instant: Instant,
    operations: u64,
    operation_limit: u64,
}

#[derive(Clone)]
pub(crate) struct RuntimeEngineCheckpoint {
    generation: ScriptGeneration,
    evaluation_generation: ScriptGeneration,
    component_invocations: BTreeMap<ComponentInstancePath, ComponentInvocationRecipe>,
    component_effects: BTreeMap<crate::EffectId, crate::EffectDescriptor>,
    component_timers: BTreeMap<crate::TimerId, crate::TimerDescriptor>,
    component_signals: BTreeMap<crate::SignalId, crate::signal::SignalDescriptor>,
    component_element_refs: BTreeSet<crate::ElementRefId>,
    pending_component_commits: BTreeMap<ComponentInstancePath, PendingComponentCommit>,
    virtual_collections: BTreeMap<crate::VirtualCollectionId, VirtualCollectionRecipe>,
    component_snapshots: Vec<(crate::node::ComponentOwnedSnapshot, Option<Rc<UiNode>>)>,
}

impl Default for RuntimeEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RuntimeEngine {
    #[cfg(feature = "dev-reload")]
    pub(crate) fn candidate_engine(&self) -> Self {
        let mut candidate = Self::new();
        candidate.slow_threshold = self.slow_threshold;
        candidate.operation_limit.set(self.operation_limit.get());
        let (global, functions) = self.expression_depth_limits();
        candidate.set_expression_depth_limits(global, functions);
        #[cfg(feature = "charts")]
        {
            candidate.chart_transforms.copy_from(&self.chart_transforms);
            candidate.chart_geo.copy_from(&self.chart_geo);
            candidate.chart_series.copy_from(&self.chart_series);
            candidate.chart_formatters.copy_from(&self.chart_formatters);
        }
        candidate
    }

    /// Create a runtime with all built-in primitive descriptors.
    ///
    /// # Panics
    ///
    /// Panics only if a compile-time built-in descriptor violates the same
    /// validation rules enforced for downstream custom primitives.
    #[must_use]
    #[allow(clippy::too_many_lines)] // Wires every runtime registry into one engine.
    pub fn new() -> Self {
        let mut engine = Engine::new();
        engine.set_module_resolver(crate::source::RestrictedModuleResolver::new());
        let operation_tracker = Rc::new(OperationTracker::default());
        let progress = Rc::clone(&operation_tracker);
        let operation_limit = Rc::new(Cell::new(DEFAULT_SCRIPT_OPERATION_LIMIT));
        let limit_probe = Rc::clone(&operation_limit);
        engine.on_progress(move |operations| {
            let total = progress.observe(operations);
            let limit = limit_probe.get();
            (total > limit).then(|| {
                Dynamic::from(format!(
                    "script operation budget exceeded: {total} > {limit}"
                ))
            })
        });
        crate::text_anchors::register(&mut engine);
        engine.build_type::<UiNode>();
        engine.build_type::<OpaqueHandle>();
        engine.build_type::<TaskHandle>();
        engine.build_type::<SubscriptionHandle>();
        engine.build_type::<AssetId>();
        engine.build_type::<ImageDecodeHandle>();
        engine.build_type::<crate::NativeSignal>();
        engine.build_type::<crate::EventResponse>();
        engine.build_type::<crate::ElementRef>();
        engine.build_type::<crate::NativeHandlerRef>();
        crate::native_collection::register_native_collection_api(&mut engine);
        crate::document::register_document_api(&mut engine);
        crate::prompt_template::register(&mut engine);
        crate::site_domain::register(&mut engine);
        #[cfg(feature = "charts")]
        {
            crate::chart::register_chart_data_api(&mut engine);
            register_chart_validation_api(&mut engine);
        }
        engine.build_type::<crate::Span>();
        register_ui_context_api(&mut engine);
        register_date_api(&mut engine);
        crate::time::register_time_api(&mut engine);
        register_style_api(&mut engine);
        register_motion_api(&mut engine);
        register_text_area_api(&mut engine);
        register_canvas_api(&mut engine);
        crate::collection_projection::register_collection_projection_api(&mut engine);
        let evaluation_generation = Rc::new(Cell::new(ScriptGeneration::default()));
        let component_exports = ComponentExportCollector::new();
        let virtual_collection_policy =
            Rc::new(Cell::new(crate::VirtualCollectionPolicy::default()));
        let (component_render, component_renderers) = register_component_runtime_apis(
            &mut engine,
            &component_exports,
            &evaluation_generation,
            &virtual_collection_policy,
        );
        let primitives = PrimitiveRegistry::new();
        let native_handlers = crate::NativeHandlerRegistry::new();
        let syntax_registry = crate::SyntaxRegistry::new();
        let document_runtime = crate::DocumentRuntimeConfig::new();
        #[cfg(feature = "charts")]
        let chart_transforms = crate::ChartTransformRegistry::new();
        #[cfg(feature = "charts")]
        let chart_geo = crate::ChartGeoRegistry::new();
        #[cfg(feature = "charts")]
        let chart_series = crate::ChartSeriesRegistry::new();
        #[cfg(feature = "charts")]
        let chart_formatters = crate::ChartFormatterRegistry::new();
        register_native_handler_api(&mut engine, &native_handlers);

        register_node_apis(&mut engine);
        crate::context_capacity::register(&mut engine);
        crate::context_partition::register(&mut engine);
        crate::diff_timeline::register(&mut engine);
        crate::cost_waterfall::register(&mut engine);
        crate::rate_limit_planner::register(&mut engine);
        crate::root_cause_tree::register(&mut engine);
        crate::judge_bracket::register(&mut engine);
        crate::delimited_preview::register(&mut engine);
        crate::conflict_radar::register(&mut engine);
        crate::trace_waterfall::register(&mut engine);
        crate::fan_out::register(&mut engine);
        crate::fallback_chain::register(&mut engine);
        crate::memory_panel::register(&mut engine);
        crate::plan_vs_actual::register(&mut engine);
        crate::billing_schedule::register(&mut engine);
        crate::diagnostic_document::register(&mut engine);
        crate::schedule_capacity::register(&mut engine);

        configure_engine_limits(&mut engine);

        let mut runtime = Self {
            engine,
            generation: ScriptGeneration::default(),
            preparation_generation: None,
            component_exports,
            evaluation_generation,
            primitives,
            primitive_modules: BTreeMap::new(),
            timings: RefCell::new(Vec::new()),
            last_failed_timing: RefCell::new(None),
            last_failed_component: RefCell::new(None),
            operation_tracker,
            operation_limit,
            slow_threshold: Duration::from_millis(16),
            component_render,
            #[cfg(feature = "experimental-backend")]
            experimental_backend: None,
            component_invocations: BTreeMap::new(),
            component_effects: BTreeMap::new(),
            component_timers: BTreeMap::new(),
            component_signals: BTreeMap::new(),
            component_element_refs: BTreeSet::new(),
            pending_component_commits: BTreeMap::new(),
            component_renderers,
            virtual_collection_policy,
            native_handlers,
            syntax_registry,
            document_runtime,
            #[cfg(feature = "charts")]
            chart_transforms,
            #[cfg(feature = "charts")]
            chart_geo,
            #[cfg(feature = "charts")]
            chart_series,
            #[cfg(feature = "charts")]
            chart_formatters,
            virtual_collections: BTreeMap::new(),
        };
        runtime.register_builtin_primitives();
        runtime
    }

    #[allow(clippy::too_many_lines)] // Declarative registration of the built-in primitive set.
    fn register_builtin_primitives(&mut self) {
        let column_measurements = ColumnMeasurementRegistry::default();
        self.register_primitive(
            column_resize_primitive_descriptor(),
            ColumnResizePrimitiveHandler::new(column_measurements.clone()),
        )
        .expect("built-in column resize primitive descriptor is valid");
        self.register_primitive(
            intrinsic_text_measure_primitive_descriptor(),
            IntrinsicTextMeasurePrimitiveHandler::new(column_measurements),
        )
        .expect("built-in intrinsic text measurement primitive descriptor is valid");
        self.register_primitive(
            split_resize_primitive_descriptor(),
            SplitResizePrimitiveHandler,
        )
        .expect("built-in split resize primitive descriptor is valid");
        self.register_primitive(
            resizable_primitive_descriptor(),
            ResizablePrimitiveHandler::default(),
        )
        .expect("built-in resizable primitive descriptor is valid");
        self.register_primitive(draggable_primitive_descriptor(), DraggablePrimitiveHandler)
            .expect("built-in draggable primitive descriptor is valid");
        self.register_primitive(
            drag_source_primitive_descriptor(),
            DragSourcePrimitiveHandler::default(),
        )
        .expect("built-in drag source primitive descriptor is valid");
        self.register_primitive(drop_zone_primitive_descriptor(), DropZonePrimitiveHandler)
            .expect("built-in drop zone primitive descriptor is valid");
        self.register_primitive(
            sortable_primitive_descriptor(),
            SortablePrimitiveHandler::default(),
        )
        .expect("built-in sortable primitive descriptor is valid");
        self.register_primitive(
            pan_zoom_primitive_descriptor(),
            PanZoomPrimitiveHandler::default(),
        )
        .expect("built-in pan zoom primitive descriptor is valid");
        self.register_primitive(
            range_slider_primitive_descriptor(),
            RangeSliderPrimitiveHandler::default(),
        )
        .expect("built-in range slider primitive descriptor is valid");
        self.register_primitive(rotatable_primitive_descriptor(), RotatablePrimitiveHandler)
            .expect("built-in rotatable primitive descriptor is valid");
        self.register_primitive(
            selection_area_primitive_descriptor(),
            SelectionAreaPrimitiveHandler::default(),
        )
        .expect("built-in selection area primitive descriptor is valid");
        self.register_primitive(
            text_input_primitive_descriptor(),
            TextInputPrimitiveHandler::default(),
        )
        .expect("built-in TextInput primitive descriptor is valid");
        self.register_primitive(
            text_area_primitive_descriptor(),
            TextAreaPrimitiveHandler::default(),
        )
        .expect("built-in Textarea primitive descriptor is valid");
        self.register_primitive(
            range_input_primitive_descriptor(),
            RangeInputPrimitiveHandler::default(),
        )
        .expect("built-in RangeInput primitive descriptor is valid");
        self.register_primitive(
            crate::code_viewer_primitive_descriptor(),
            crate::CodeViewerPrimitiveHandler::new(
                self.syntax_registry.clone(),
                self.document_runtime.clone(),
            ),
        )
        .expect("built-in CodeViewer primitive descriptor is valid");
        self.register_primitive(
            crate::markdown_view::markdown_viewer_primitive_descriptor(),
            crate::markdown_view::MarkdownViewerPrimitiveHandler::new(
                self.syntax_registry.clone(),
                self.document_runtime.clone(),
            ),
        )
        .expect("built-in MarkdownViewer primitive descriptor is valid");
        self.register_primitive(
            crate::diff_viewer_primitive_descriptor(),
            crate::DiffViewerPrimitiveHandler::new(
                self.syntax_registry.clone(),
                self.document_runtime.clone(),
            ),
        )
        .expect("built-in DiffViewer primitive descriptor is valid");
        #[cfg(feature = "charts")]
        self.register_primitive(
            crate::chart_primitive_descriptor(),
            crate::ChartPrimitiveHandler::new(
                self.chart_transforms.clone(),
                self.chart_geo.clone(),
                self.chart_series.clone(),
                self.chart_formatters.clone(),
            ),
        )
        .expect("built-in Chart primitive descriptor is valid");
    }

    /// Compile the default application entry source.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Compile`] when Rhai rejects the source.
    pub fn compile(&mut self, source: &str) -> Result<CompiledUi, RuntimeError> {
        self.compile_named("ui/main.rhai", source)
    }

    /// Compile source with an explicit diagnostic name and advance the script generation.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Compile`] when Rhai rejects the source.
    pub fn compile_named(
        &mut self,
        source_name: &str,
        source: &str,
    ) -> Result<CompiledUi, RuntimeError> {
        let generation = self.candidate_generation();
        self.evaluation_generation.set(generation);
        self.begin_execution_session();
        let started = self.begin_timing();
        let result = self.engine.compile(source);
        self.record_timing(
            ExecutionOperation::Compile,
            source_name,
            started,
            result.is_ok(),
        );
        let mut ast = result
            .map_err(|error| RuntimeError::Compile(explain_keyword_name(source, error).into()))?;
        validate_runtime_ast(&ast)?;
        ast.set_source(source_name);
        Ok(CompiledUi::new(
            ast,
            generation,
            #[cfg(feature = "experimental-backend")]
            self.experimental_backend.as_deref(),
        ))
    }

    /// Select an alternate executor for subsequently compiled generations.
    ///
    /// Passing `None` clears the previous backend's engine hooks. Existing
    /// generations retain their compiled entry points.
    #[cfg(feature = "experimental-backend")]
    pub fn set_experimental_script_backend(
        &mut self,
        backend: Option<Rc<dyn ExperimentalScriptBackend>>,
    ) {
        if let Some(previous) = &self.experimental_backend {
            previous.configure_engine(&mut self.engine, false);
        }
        if let Some(backend) = &backend {
            backend.configure_engine(&mut self.engine, true);
        }
        self.experimental_backend = backend;
    }

    /// Compile source while eagerly resolving and embedding literal imports.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Compile`] for source, import, or module errors.
    pub fn compile_self_contained_named(
        &mut self,
        source_name: &str,
        source: &str,
    ) -> Result<CompiledUi, RuntimeError> {
        let generation = self.candidate_generation();
        self.evaluation_generation.set(generation);
        self.begin_execution_session();
        let started = self.begin_timing();
        let result = self
            .engine
            .compile_into_self_contained(&Scope::new(), source);
        self.record_timing(
            ExecutionOperation::Compile,
            source_name,
            started,
            result.is_ok(),
        );
        let mut ast = result.map_err(|error| match *error {
            EvalAltResult::ErrorParsing(kind, position) => RuntimeError::Compile(
                explain_keyword_name(source, rhai::ParseError(Box::new(kind), position)).into(),
            ),
            error => RuntimeError::Compile(Box::new(error)),
        })?;
        validate_literal_imports(&ast)?;
        validate_runtime_ast(&ast)?;
        ast.set_source(source_name);
        Ok(CompiledUi::new(
            ast,
            generation,
            #[cfg(feature = "experimental-backend")]
            self.experimental_backend.as_deref(),
        ))
    }

    pub fn set_module_resolver(&mut self, resolver: impl ModuleResolver + 'static) {
        self.engine.set_module_resolver(resolver);
    }

    /// Compile all modules and the entry AST for one candidate under one unique
    /// program identity. Independent calls receive different generations even
    /// when neither candidate has been rendered yet.
    ///
    /// # Errors
    ///
    /// Returns the error produced by `operation`.
    pub fn with_program_preparation<T, E>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        if self.preparation_generation.is_some() {
            return operation(self);
        }
        let generation = Self::allocate_generation();
        self.preparation_generation = Some(generation);
        let result = operation(self);
        self.preparation_generation = None;
        result
    }

    #[allow(clippy::too_many_lines)]
    fn begin_component_render(
        &self,
        context: UiContext,
        generation: ScriptGeneration,
        root_effects: Option<BTreeSet<String>>,
        reuse_plan: Option<ComponentReusePlan>,
    ) -> Result<(), RuntimeError> {
        let root = context.component_path().clone();
        context.reset_non_reusable_render_reads();
        let (state_snapshot, environment, event_handlers) = {
            let runtime = context.runtime().try_borrow().map_err(|_| {
                RuntimeError::ComponentRuntime("UI state is already borrowed".to_owned())
            })?;
            (
                runtime.component_state.clone(),
                ComponentRenderEnvironment {
                    theme_generation: runtime.theme.as_ref().map(crate::ThemeManager::generation),
                    component_style_generation: runtime.component_style_generation(),
                    locale_generation: runtime
                        .locale
                        .as_ref()
                        .map(crate::LocaleManager::generation),
                    calendar_day: runtime
                        .calendar_clock
                        .presentation_today(&runtime.wall_clock)
                        .map_err(|error| RuntimeError::ComponentRuntime(error.to_string()))?,
                },
                reuse_plan
                    .as_ref()
                    .map(|_| runtime.component_event_handlers_in_scope(&root)),
            )
        };
        let mut transaction = context
            .runtime()
            .try_borrow()
            .map_err(|_| RuntimeError::ComponentRuntime("UI state is already borrowed".to_owned()))?
            .component_state
            .begin_render_scope(root.clone());
        let _ = transaction.retain_existing(&root);
        let reuse = reuse_plan.map(|plan| ComponentReuseSnapshot {
            subtrees: plan.subtrees,
            previous_root: plan.previous_root,
            dirty: plan.dirty,
            invocations: self
                .component_invocations
                .iter()
                .filter(|(path, _)| path.is_within(&root))
                .map(|(path, recipe)| (path.clone(), recipe.clone()))
                .collect(),
            event_handlers: event_handlers.unwrap_or_default(),
            effects: self
                .component_effects
                .iter()
                .filter(|(id, _)| id.component().is_within(&root))
                .map(|(id, descriptor)| (id.clone(), descriptor.clone()))
                .collect(),
            timers: self
                .component_timers
                .iter()
                .filter(|(id, _)| id.component().is_within(&root))
                .map(|(id, descriptor)| (id.clone(), descriptor.clone()))
                .collect(),
            signals: self
                .component_signals
                .iter()
                .filter(|(id, _)| id.component().is_within(&root))
                .map(|(id, descriptor)| (id.clone(), descriptor.clone()))
                .collect(),
            element_refs: self
                .component_element_refs
                .iter()
                .filter(|id| id.component().is_within(&root))
                .cloned()
                .collect(),
            virtual_collections: self
                .virtual_collections
                .iter()
                .filter(|(id, _)| id.component.is_within(&root))
                .map(|(id, recipe)| (id.clone(), recipe.clone()))
                .collect(),
        });
        let mut active = self.component_render.try_borrow_mut().map_err(|_| {
            RuntimeError::ComponentRuntime("component render stack is already borrowed".to_owned())
        })?;
        *active = Some(ActiveComponentRender {
            root_context: context.clone(),
            stack: vec![root],
            contexts: vec![context],
            seen: BTreeSet::new(),
            positions: BTreeMap::new(),
            transaction,
            generation,
            state_snapshot,
            event_handlers: BTreeMap::new(),
            invocations: BTreeMap::new(),
            effect_keys: vec![root_effects],
            effects: BTreeMap::new(),
            timers: BTreeMap::new(),
            signals: BTreeMap::new(),
            element_refs: BTreeSet::new(),
            virtual_collections: BTreeMap::new(),
            environment,
            reuse,
            reused: Vec::new(),
            failed_component: None,
            factory_scopes: Vec::new(),
        });
        Ok(())
    }

    fn finish_component_render(&mut self, commit: bool) -> Result<(), RuntimeError> {
        let active = self
            .component_render
            .try_borrow_mut()
            .map_err(|_| {
                RuntimeError::ComponentRuntime(
                    "component render stack is already borrowed".to_owned(),
                )
            })?
            .take();
        let Some(active) = active else {
            return Ok(());
        };
        if commit {
            self.timings
                .borrow_mut()
                .extend(
                    active
                        .reused
                        .iter()
                        .map(|(source, components)| ExecutionTiming {
                            operation: ExecutionOperation::ComponentReuse(*components),
                            source: source.clone(),
                            duration: Duration::ZERO,
                            operations: 0,
                            operation_limit: self.operation_limit(),
                            round_operations: self.operation_total(),
                            operation_semantics: OPERATION_SEMANTICS_VERSION,
                            slow: false,
                            succeeded: true,
                        }),
                );
            let root = active.root_context.component_path().clone();
            let previous = active.state_snapshot.paths();
            self.pending_component_commits.insert(
                root.clone(),
                PendingComponentCommit {
                    root: root.clone(),
                    previous,
                    retained_root: (!active.invocations.contains_key(&root)
                        && active.transaction.retains_root())
                    .then_some(root.clone()),
                    transaction: active.transaction,
                    event_handlers: active.event_handlers,
                },
            );
            self.component_invocations
                .retain(|path, _| !path.is_within(&root));
            self.component_invocations.extend(active.invocations);
            self.component_effects
                .retain(|id, _| !id.component().is_within(&root));
            self.component_effects.extend(active.effects);
            self.component_timers
                .retain(|id, _| !id.component().is_within(&root));
            self.component_timers.extend(active.timers);
            self.component_signals
                .retain(|id, _| !id.component().is_within(&root));
            self.component_signals.extend(active.signals);
            self.component_element_refs
                .retain(|id| !id.component().is_within(&root));
            self.component_element_refs.extend(active.element_refs);
            self.virtual_collections
                .retain(|id, _| !id.component.is_within(&root));
            self.virtual_collections.extend(active.virtual_collections);
        } else {
            *self.last_failed_component.borrow_mut() = active
                .failed_component
                .or_else(|| active.stack.last().cloned());
            active
                .root_context
                .runtime()
                .try_borrow_mut()
                .map_err(|_| {
                    RuntimeError::ComponentRuntime("UI state is already borrowed".to_owned())
                })?
                .component_state = active.state_snapshot;
        }
        Ok(())
    }

    /// Evaluate the compiled application's `view` function.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Evaluate`] when `view` is missing, fails, or
    /// returns a value other than [`UiNode`].
    pub fn render(&mut self, compiled: &CompiledUi) -> Result<UiNode, RuntimeError> {
        self.evaluation_generation.set(compiled.generation);
        self.begin_execution_session();
        let checkpoint = self.execution_checkpoint();
        let root_path = ComponentInstancePath::root("App", "root");
        let runtime = Rc::new(RefCell::new(UiRuntimeState::new()));
        let context = UiContext::new(
            Rc::clone(&runtime),
            root_path.clone(),
            None,
            ExecutionPhase::Render,
            BTreeMap::new(),
        )
        .with_generation(compiled.generation);
        self.begin_component_render(context, compiled.generation, None, None)?;
        let started = self.begin_timing();
        let result = compiled.call_named::<UiNode, _>(&self.engine, "view", ());
        self.record_timing(
            ExecutionOperation::Render,
            compiled.ast.source().unwrap_or("<script>"),
            started,
            result.is_ok(),
        );
        self.finish_component_render(result.is_ok())?;
        let mut root = result.map_err(RuntimeError::Evaluate)?;
        if !self.component_effects_in_scope(&root_path).is_empty()
            || !self.component_timers_in_scope(&root_path).is_empty()
            || !self.component_signals_in_scope(&root_path).is_empty()
            || !self.component_element_refs_in_scope(&root_path).is_empty()
            || !self.virtual_collection_ids_in_scope(&root_path).is_empty()
        {
            self.restore_execution_checkpoint(checkpoint);
            return Err(RuntimeError::ComponentRuntime(
                "effectful, timer/signal/ref-owning, or virtual components require ScriptLifecycle"
                    .to_owned(),
            ));
        }
        if let Err(error) = self.commit_component_renders(&mut runtime.borrow_mut()) {
            self.restore_execution_checkpoint(checkpoint);
            return Err(error);
        }
        root.bind_generation(compiled.generation);
        self.generation = compiled.generation;
        Ok(root)
    }

    /// Evaluate the compiled application's `view(ctx)` function.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Evaluate`] when `view` fails or returns a value
    /// other than [`UiNode`].
    pub fn render_with_context(
        &mut self,
        compiled: &CompiledUi,
        context: UiContext,
    ) -> Result<UiNode, RuntimeError> {
        let runtime = Rc::clone(context.runtime());
        let root = context.component_path().clone();
        let snapshot = runtime
            .try_borrow_mut()
            .map_err(|_| RuntimeError::ComponentRuntime("UI state is already borrowed".to_owned()))?
            .begin_transaction()
            .map_err(|error| RuntimeError::ComponentRuntime(error.to_string()))?;
        let checkpoint = self.execution_checkpoint();
        let result = self.render_with_context_staged(compiled, context);
        let result = result.and_then(|node| {
            if !self.component_effects_in_scope(&root).is_empty()
                || !self.component_timers_in_scope(&root).is_empty()
                || !self.component_signals_in_scope(&root).is_empty()
                || !self.component_element_refs_in_scope(&root).is_empty()
                || !self.virtual_collection_ids_in_scope(&root).is_empty()
            {
                return Err(RuntimeError::ComponentRuntime(
                    "effectful, timer/signal/ref-owning, or virtual components require ScriptLifecycle"
                        .to_owned(),
                ));
            }
            self.commit_component_renders(&mut runtime.borrow_mut())?;
            Ok(node)
        });
        match result {
            Ok(node) => {
                runtime
                    .try_borrow_mut()
                    .map_err(|_| {
                        RuntimeError::ComponentRuntime("UI state is already borrowed".to_owned())
                    })?
                    .commit_transaction()
                    .map_err(|error| RuntimeError::ComponentRuntime(error.to_string()))?;
                Ok(node)
            }
            Err(error) => {
                runtime
                    .try_borrow_mut()
                    .map_err(|_| {
                        RuntimeError::ComponentRuntime("UI state is already borrowed".to_owned())
                    })?
                    .restore(snapshot)
                    .map_err(|restore| RuntimeError::ComponentRuntime(restore.to_string()))?;
                self.restore_execution_checkpoint(checkpoint);
                Err(error)
            }
        }
    }

    pub(crate) fn render_with_context_staged(
        &mut self,
        compiled: &CompiledUi,
        context: UiContext,
    ) -> Result<UiNode, RuntimeError> {
        self.render_with_context_staged_impl(compiled, context, None)
    }

    pub(crate) fn render_with_context_staged_reusing(
        &mut self,
        compiled: &CompiledUi,
        context: UiContext,
        previous_root: Rc<UiNode>,
        dirty: &BTreeSet<ComponentInstancePath>,
    ) -> Result<UiNode, RuntimeError> {
        self.render_with_context_staged_impl(
            compiled,
            context,
            Some(ComponentReusePlan::new(previous_root, dirty.clone())),
        )
    }

    fn render_with_context_staged_impl(
        &mut self,
        compiled: &CompiledUi,
        context: UiContext,
        reuse: Option<ComponentReusePlan>,
    ) -> Result<UiNode, RuntimeError> {
        self.evaluation_generation.set(compiled.generation);
        self.begin_execution_session();
        self.begin_component_render(context.clone(), compiled.generation, None, reuse)?;
        let started = self.begin_timing();
        let result = compiled.call_named::<UiNode, _>(&self.engine, "view", (context,));
        self.record_timing(
            ExecutionOperation::Render,
            compiled.ast.source().unwrap_or("<script>"),
            started,
            result.is_ok(),
        );
        self.finish_component_render(result.is_ok())?;
        let mut root = result.map_err(RuntimeError::Evaluate)?;
        root.bind_generation(compiled.generation);
        self.generation = compiled.generation;
        Ok(root)
    }

    pub(crate) fn rerender_component(
        &mut self,
        component: &ComponentInstancePath,
        previous_root: &UiNode,
        dirty: &BTreeSet<ComponentInstancePath>,
    ) -> Result<UiNode, RuntimeError> {
        let mut recipe = self
            .component_invocations
            .get(component)
            .cloned()
            .ok_or_else(|| RuntimeError::MissingComponentInvocation(component.clone()))?;
        if recipe.generation != self.generation {
            return Err(RuntimeError::StaleCallback {
                name: recipe.render.fn_name().to_owned(),
                callback_generation: recipe.generation,
                current_generation: self.generation,
            });
        }
        recipe
            .component_context
            .runtime()
            .try_borrow_mut()
            .map_err(|_| RuntimeError::ComponentRuntime("UI state is already borrowed".to_owned()))?
            .reset_component_readers(component);
        recipe
            .component_context
            .refresh_component_styles(&recipe.component, &recipe.style_parts)
            .map_err(|error| RuntimeError::ComponentRuntime(error.to_string()))?;
        for value in recipe.script_props.values_mut() {
            hydrate_replayed_node_value(value);
        }
        let reuse = ComponentReusePlan::new(Rc::new(previous_root.clone()), dirty.clone());
        self.begin_component_render(
            recipe.component_context.clone(),
            recipe.generation,
            Some(recipe.declared_effects.clone()),
            Some(reuse),
        )?;
        register_component_invocation(&self.component_render, recipe.clone())
            .map_err(RuntimeError::Evaluate)?;

        self.align_execution_session_to(recipe.context.operation_base());
        let started = self.begin_timing();
        let result = (|| {
            let mut node = recipe
                .context
                .call::<UiNode>(
                    self.engine(),
                    &recipe.render,
                    (
                        recipe.component_context.clone(),
                        recipe.script_props.clone(),
                    ),
                )
                .map_err(RuntimeError::Evaluate)?;
            register_component_event_callbacks(
                &self.component_render,
                &recipe.path,
                &recipe.caller_context,
                recipe.event_callbacks.clone(),
                &recipe.context,
            )
            .map_err(RuntimeError::Evaluate)?;
            node = node.with_owned_part_styles(recipe.part_styles.clone());
            node =
                node.with_component_root_snapshot(recipe.path.clone(), recipe.snapshot.reference());
            node.bind_component_scope(
                &recipe.path,
                recipe.component_context.component_incarnation(),
                &recipe.component_events,
                Some(&recipe.context),
            );
            node.bind_generation(recipe.generation);
            Ok(node)
        })();
        if result.is_err() {
            record_component_render_failure(&self.component_render, &recipe.path);
        }
        {
            let mut active = self.component_render.try_borrow_mut().map_err(|_| {
                RuntimeError::ComponentRuntime(
                    "component render stack is already borrowed".to_owned(),
                )
            })?;
            if let Some(active) = active.as_mut() {
                let environment = active.environment;
                if let Some(retained) = active.invocations.get_mut(&recipe.path) {
                    retained.environment = environment;
                    retained.reusable = recipe.component_context.component_render_is_reusable();
                    if let Ok(node) = &result {
                        retained.snapshot.update_if_active(node);
                    }
                }
            }
        }
        self.record_timing(
            ExecutionOperation::Render,
            recipe.component.as_str(),
            started,
            result.is_ok(),
        );
        self.finish_component_render(result.is_ok())?;
        result
    }

    pub(crate) fn execution_checkpoint(&self) -> RuntimeEngineCheckpoint {
        RuntimeEngineCheckpoint {
            generation: self.generation,
            evaluation_generation: self.evaluation_generation.get(),
            component_invocations: self.component_invocations.clone(),
            component_effects: self.component_effects.clone(),
            component_timers: self.component_timers.clone(),
            component_signals: self.component_signals.clone(),
            component_element_refs: self.component_element_refs.clone(),
            pending_component_commits: self.pending_component_commits.clone(),
            virtual_collections: self.virtual_collections.clone(),
            component_snapshots: self
                .component_invocations
                .values()
                .map(|recipe| (recipe.snapshot.clone(), recipe.snapshot.current()))
                .collect(),
        }
    }

    pub(crate) fn restore_execution_checkpoint(&mut self, checkpoint: RuntimeEngineCheckpoint) {
        for (snapshot, value) in &checkpoint.component_snapshots {
            snapshot.restore(value.clone());
        }
        self.generation = checkpoint.generation;
        self.evaluation_generation
            .set(checkpoint.evaluation_generation);
        self.component_invocations = checkpoint.component_invocations;
        self.component_effects = checkpoint.component_effects;
        self.component_timers = checkpoint.component_timers;
        self.component_signals = checkpoint.component_signals;
        self.component_element_refs = checkpoint.component_element_refs;
        self.pending_component_commits = checkpoint.pending_component_commits;
        self.virtual_collections = checkpoint.virtual_collections;
    }

    pub(crate) fn commit_component_renders(
        &mut self,
        runtime: &mut UiRuntimeState,
    ) -> Result<(), RuntimeError> {
        let commits = std::mem::take(&mut self.pending_component_commits);
        if commits.is_empty() {
            return Ok(());
        }
        // One batch has one final invocation graph. Intermediate ancestor
        // manifests must not retire descendants prepared by later targets.
        let mut active = self
            .component_invocations
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        active.extend(
            self.virtual_collections
                .keys()
                .map(|id| id.component.child("VirtualCollection", id.key.clone())),
        );
        active.extend(
            commits
                .values()
                .filter_map(|commit| commit.retained_root.clone()),
        );
        let roots = crate::state::topmost_paths(&commits.keys().cloned().collect());
        let previous = commits
            .values()
            .flat_map(|commit| commit.previous.iter().cloned())
            .collect();
        let mut transactions = Vec::with_capacity(commits.len());
        for (_, commit) in commits {
            runtime.replace_component_event_handlers(&commit.root, commit.event_handlers);
            transactions.push(commit.transaction);
        }
        runtime
            .component_state
            .commit_render_batch(transactions, &active);
        for root in roots {
            runtime
                .reconcile_component_lifetimes(&root, &active, &previous)
                .map_err(|error| RuntimeError::ComponentRuntime(error.to_string()))?;
        }
        Ok(())
    }

    pub(crate) fn component_effects_in_scope(
        &self,
        root: &ComponentInstancePath,
    ) -> BTreeMap<crate::EffectId, crate::EffectDescriptor> {
        self.component_effects
            .iter()
            .filter(|(id, _)| id.component().is_within(root))
            .map(|(id, descriptor)| (id.clone(), descriptor.clone()))
            .collect()
    }

    pub(crate) fn component_signals_in_scope(
        &self,
        root: &ComponentInstancePath,
    ) -> BTreeMap<crate::SignalId, crate::signal::SignalDescriptor> {
        self.component_signals
            .iter()
            .filter(|(id, _)| id.component().is_within(root))
            .map(|(id, descriptor)| (id.clone(), descriptor.clone()))
            .collect()
    }

    pub(crate) fn component_timers_in_scope(
        &self,
        root: &ComponentInstancePath,
    ) -> BTreeMap<crate::TimerId, crate::TimerDescriptor> {
        self.component_timers
            .iter()
            .filter(|(id, _)| id.component().is_within(root))
            .map(|(id, descriptor)| (id.clone(), descriptor.clone()))
            .collect()
    }

    pub(crate) fn component_element_refs_in_scope(
        &self,
        root: &ComponentInstancePath,
    ) -> BTreeSet<crate::ElementRefId> {
        self.component_element_refs
            .iter()
            .filter(|id| id.component().is_within(root))
            .cloned()
            .collect()
    }

    pub(crate) fn virtual_collection_ids_in_scope(
        &self,
        root: &ComponentInstancePath,
    ) -> BTreeSet<crate::VirtualCollectionId> {
        self.virtual_collections
            .keys()
            .filter(|id| id.component.is_within(root))
            .cloned()
            .collect()
    }

    pub(crate) fn realize_virtual_collection(
        &mut self,
        id: &crate::VirtualCollectionId,
        indices: &BTreeSet<usize>,
        previous: &BTreeMap<usize, UiNode>,
    ) -> Result<BTreeMap<usize, UiNode>, RuntimeError> {
        let recipe = self.virtual_collections.get(id).cloned().ok_or_else(|| {
            RuntimeError::ComponentRuntime(format!(
                "virtual collection `{}` is not retained in the active generation",
                id.key
            ))
        })?;
        if recipe.generation != self.generation || recipe.id != *id {
            return Err(RuntimeError::StaleCallback {
                name: recipe.renderer.fn_name().to_owned(),
                callback_generation: recipe.generation,
                current_generation: self.generation,
            });
        }
        let batched = batched_indices(indices, previous, recipe.batch_items, recipe.data.len());
        if batched == *indices {
            return self.realize_virtual_items(&recipe, indices, previous);
        }
        // The items rendered ahead are a bonus: when one of them fails, the realization
        // renders only the requested ones, and the failure it recovered from stays out of
        // the reports. A failing requested item still fails it.
        let failures = (
            self.last_failed_timing.borrow().clone(),
            self.last_failed_component.borrow().clone(),
        );
        self.realize_virtual_items(&recipe, &batched, previous)
            .or_else(|_| {
                let result = self.realize_virtual_items(&recipe, indices, previous);
                if result.is_ok() {
                    *self.last_failed_timing.borrow_mut() = failures.0;
                    *self.last_failed_component.borrow_mut() = failures.1;
                }
                result
            })
    }

    /// Realize exactly `indices` of `recipe`'s collection, reusing what `previous` and
    /// the kept items have and rendering the rest.
    fn realize_virtual_items(
        &mut self,
        recipe: &VirtualCollectionRecipe,
        indices: &BTreeSet<usize>,
        previous: &BTreeMap<usize, UiNode>,
    ) -> Result<BTreeMap<usize, UiNode>, RuntimeError> {
        let id = &recipe.id;
        let scope = id.component.child("VirtualCollection", id.key.clone());
        let context = recipe
            .context
            .for_structural_scope(scope, BTreeMap::new())
            .with_generation(recipe.generation);
        let (retained, plan, contributing) = self.reuse_kept_items(recipe, indices, previous);
        let previous_root = Rc::new(UiNode::box_node(plan));
        prune_virtual_read_contributions(
            &context,
            id,
            &recipe.data,
            &contributing,
            &previous_root,
        )?;
        self.begin_component_render(
            context.clone(),
            recipe.generation,
            None,
            Some(ComponentReusePlan::new(previous_root, BTreeSet::new())),
        )?;
        retain_virtual_component_manifest(&self.component_render)?;
        let result = (|| {
            let mut realized = retained;
            let missing = indices
                .iter()
                .copied()
                .filter(|index| *index < recipe.data.len() && !realized.contains_key(index))
                .collect::<Vec<_>>();
            for index in missing {
                let item = recipe
                    .data
                    .item(index)
                    .map_err(|error| RuntimeError::ComponentRuntime(error.to_string()))?
                    .ok_or_else(|| {
                        RuntimeError::ComponentRuntime(format!(
                            "virtual collection item {index} disappeared"
                        ))
                    })?;
                let (key, mut payload) =
                    collection_payload(&item, index).map_err(RuntimeError::Evaluate)?;
                add_collection_neighbors(&recipe.data, index, &mut payload);
                let invocation = &recipe.renderer_context;
                self.align_execution_session_to(invocation.operation_base());
                let started = self.begin_timing();
                let item_context = virtual_item_context(&context, id, &key);
                enter_virtual_collection_scope(&self.component_render, item_context.clone())
                    .map_err(RuntimeError::Evaluate)?;
                let item = invocation.call::<UiNode>(
                    self.engine(),
                    &recipe.renderer,
                    (item_context, Dynamic::from_map(payload)),
                );
                leave_component_render(&self.component_render).map_err(RuntimeError::Evaluate)?;
                self.record_timing(
                    ExecutionOperation::VirtualCollection(id.key.clone()),
                    id.key.as_str(),
                    started,
                    item.is_ok(),
                );
                let mut node = item.map_err(RuntimeError::Evaluate)?.with_key(key);
                node.bind_generation(recipe.generation);
                node.bind_component_scope(
                    recipe.context.callback_component_path(),
                    recipe.context.callback_component_incarnation(),
                    recipe.context.callback_event_schemas(),
                    Some(&recipe.renderer_context),
                );
                realized.insert(index, node);
            }
            Ok(realized)
        })();
        if result.is_err() {
            record_component_render_failure(&self.component_render, context.component_path());
        }
        self.finish_component_render(result.is_ok())?;
        result
    }

    /// Move the items leaving the realized range to the recipe's kept items and take back
    /// the kept items `indices` needs. Returns the items that need no render, the nodes
    /// the reuse plan keeps alive (those and every kept item) and the indices whose read
    /// dependencies stay.
    fn reuse_kept_items(
        &self,
        recipe: &VirtualCollectionRecipe,
        indices: &BTreeSet<usize>,
        previous: &BTreeMap<usize, UiNode>,
    ) -> (BTreeMap<usize, UiNode>, Vec<UiNode>, BTreeSet<usize>) {
        let mut retained = previous
            .iter()
            .filter(|(index, _)| indices.contains(index))
            .map(|(index, node)| (*index, node.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut offscreen = recipe.offscreen.borrow_mut();
        // A failed realization rolls the items back but not what it kept: an item that is
        // realized again has no kept copy.
        for index in previous.keys() {
            offscreen.take(*index);
        }
        // Items leaving the realized range are kept, unless a component inside one owns an
        // effect, a timer or a signal: that item is released, so its work stops as before.
        for (index, node) in previous
            .iter()
            .filter(|(index, _)| !indices.contains(index))
        {
            let owns_work = recipe
                .data
                .key(*index)
                .is_some_and(|key| self.virtual_item_owns_work(&recipe.id, key));
            if !owns_work {
                offscreen.keep(*index, node.clone());
            }
        }
        // Kept items come back without running the renderer.
        let unrendered = indices
            .iter()
            .copied()
            .filter(|index| !retained.contains_key(index))
            .collect::<Vec<_>>();
        for index in unrendered {
            if let Some(node) = offscreen.take(index)
                && node.key().map(crate::NodeKey::as_str) == recipe.data.key(index)
            {
                retained.insert(index, node);
            }
        }
        // Kept items stay in the reuse plan and keep their read dependencies, so the
        // components inside them live on until they come back or are dropped, and a change
        // they read renders the collection again, which drops them.
        let mut contributing = indices.clone();
        contributing.extend(offscreen.items.keys().copied());
        let mut plan = retained.values().cloned().collect::<Vec<_>>();
        plan.extend(offscreen.items.values().cloned());
        (retained, plan, contributing)
    }

    /// The read contributions of the items the virtual collections in `scope` keep. They
    /// stay with the committed items' contributions, so a change a kept item read renders
    /// its collection again, which drops it.
    pub(crate) fn kept_virtual_read_contributions(
        &self,
        scope: &ComponentInstancePath,
    ) -> BTreeSet<crate::read_dependency::ReadContribution> {
        let mut active = BTreeSet::new();
        for recipe in self
            .virtual_collections
            .values()
            .filter(|recipe| recipe.id.component.is_within(scope))
        {
            let kept = recipe.offscreen.borrow();
            for (index, node) in &kept.items {
                if let Some(key) = recipe.data.key(*index) {
                    active.insert(crate::read_dependency::ReadContribution::VirtualItem {
                        collection: recipe.id.clone(),
                        key: key.to_owned(),
                    });
                }
                active.extend(node.virtual_read_contributions());
            }
        }
        active
    }

    /// Whether a formal component inside item `key` of collection `id` owns an
    /// effect, a timer or a signal.
    fn virtual_item_owns_work(&self, id: &crate::VirtualCollectionId, key: &str) -> bool {
        let item = id
            .component
            .child("VirtualCollection", id.key.clone())
            .child("Item", key);
        self.component_effects
            .keys()
            .any(|effect| effect.component().is_within(&item))
            || self
                .component_timers
                .keys()
                .any(|timer| timer.component().is_within(&item))
            || self
                .component_signals
                .keys()
                .any(|signal| signal.component().is_within(&item))
    }

    pub(crate) fn update_virtual_collection_snapshot(
        &mut self,
        id: &crate::VirtualCollectionId,
        items: &BTreeMap<usize, UiNode>,
    ) {
        // Structural collection scopes are not executable component owners.
        // Update every containing invocation snapshot so a later parent bailout
        // cannot resurrect an older realized window (including nested lists).
        let mut path = Some(id.component.clone());
        while let Some(current_path) = path {
            if let Some(owner) = self.component_invocations.get_mut(&current_path)
                && let Some(current) = owner.snapshot.current()
                && current.virtual_collection_spec(id).is_some()
            {
                let mut rendered = current.as_ref().clone();
                rendered.replace_virtual_collection_items(id, items.clone());
                owner.snapshot.replace_if_active(Rc::new(rendered));
            }
            path = current_path.parent();
        }
    }

    /// Invoke an optional one-argument lifecycle function.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Evaluate`] when the function exists but fails.
    pub fn call_optional_lifecycle(
        &self,
        compiled: &CompiledUi,
        function: &str,
        context: UiContext,
    ) -> Result<bool, RuntimeError> {
        if !compiled.has_function(function, 1) {
            return Ok(false);
        }
        self.evaluation_generation.set(compiled.generation);
        self.begin_execution_session();
        let started = self.begin_timing();
        let result = compiled.call_named::<Dynamic, _>(&self.engine, function, (context,));
        self.record_timing(
            ExecutionOperation::Lifecycle(function.to_owned()),
            compiled.ast.source().unwrap_or("<script>"),
            started,
            result.is_ok(),
        );
        let _ = result.map_err(RuntimeError::Evaluate)?;
        Ok(true)
    }

    pub(crate) fn call_optional_lifecycle_with_value(
        &self,
        compiled: &CompiledUi,
        function: &str,
        context: UiContext,
        value: UiValue,
    ) -> Result<bool, RuntimeError> {
        if !compiled.has_function(function, 2) {
            return Ok(false);
        }
        self.evaluation_generation.set(compiled.generation);
        self.begin_execution_session();
        let started = self.begin_timing();
        let result = AstInterpreter::call_fn::<Dynamic, _>(
            &self.engine,
            &compiled.ast,
            &mut Scope::new(),
            function,
            (context, value.into_dynamic()),
        );
        self.record_timing(
            ExecutionOperation::Lifecycle(function.to_owned()),
            compiled.ast.source().unwrap_or("<script>"),
            started,
            result.is_ok(),
        );
        let _ = result.map_err(RuntimeError::Evaluate)?;
        Ok(true)
    }

    /// Decode optional root `state_schema()` from an application entry.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Evaluate`] when the function fails or cannot be
    /// decoded as [`ComponentStateSchema`].
    pub fn root_state_schema(
        &self,
        compiled: &CompiledUi,
    ) -> Result<ComponentStateSchema, RuntimeError> {
        if !compiled.has_function("state_schema", 0) {
            return Ok(ComponentStateSchema::default());
        }
        self.begin_execution_session();
        let started = self.begin_timing();
        let result = (|| {
            let raw: Dynamic = self
                .engine
                .call_fn(&mut Scope::new(), &compiled.ast, "state_schema", ())
                .map_err(RuntimeError::Evaluate)?;
            let raw =
                normalize_state_defaults(raw, "state_schema").map_err(RuntimeError::Evaluate)?;
            rhai::serde::from_dynamic(&raw).map_err(RuntimeError::Evaluate)
        })();
        self.record_timing(
            ExecutionOperation::Lifecycle("state_schema".to_owned()),
            compiled.ast.source().unwrap_or("<script>"),
            started,
            result.is_ok(),
        );
        result
    }

    /// Create a generation-bound callback for a script function.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::CallbackDefinition`] when the function name is
    /// not a valid Rhai function pointer name.
    pub fn callback(
        &self,
        compiled: &CompiledUi,
        function_name: &str,
    ) -> Result<ScriptCallback, RuntimeError> {
        let function =
            FnPtr::new(function_name).map_err(|source| RuntimeError::CallbackDefinition {
                name: function_name.to_owned(),
                source,
            })?;
        ScriptCallback::try_from_fn_ptr(function, compiled.generation).map_err(|source| {
            RuntimeError::RetainedCallback {
                name: function_name.to_owned(),
                source,
            }
        })
    }

    /// Invoke a callback only when it belongs to the current compiled generation.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::StaleCallback`] for obsolete callbacks and
    /// [`RuntimeError::Evaluate`] when the Rhai function fails.
    pub fn invoke_callback(
        &self,
        compiled: &CompiledUi,
        callback: &ScriptCallback,
        args: impl FuncArgs,
    ) -> Result<Dynamic, RuntimeError> {
        if !self.is_current(callback.generation) || callback.generation != compiled.generation {
            return Err(RuntimeError::StaleCallback {
                name: callback.name().to_owned(),
                callback_generation: callback.generation,
                current_generation: self.generation,
            });
        }

        self.invoke_callback_for_generation(compiled, callback, args)
    }

    pub(crate) fn invoke_callback_for_generation(
        &self,
        compiled: &CompiledUi,
        callback: &ScriptCallback,
        args: impl FuncArgs,
    ) -> Result<Dynamic, RuntimeError> {
        if callback.generation != compiled.generation {
            return Err(RuntimeError::StaleCallback {
                name: callback.name().to_owned(),
                callback_generation: callback.generation,
                current_generation: compiled.generation,
            });
        }
        self.evaluation_generation.set(compiled.generation);
        let operation_base = callback.native_context.as_ref().map_or(
            0,
            crate::invocation::ScriptInvocationContext::operation_base,
        );
        self.begin_execution_session_from(operation_base);
        let started = self.begin_timing();
        #[allow(deprecated)]
        let result = if let Some(context) = callback.native_context.as_ref() {
            context.call(self.engine(), &callback.function, args)
        } else {
            callback.function.call(self.engine(), &compiled.ast, args)
        };
        self.record_timing(
            ExecutionOperation::Callback(callback.name().to_owned()),
            compiled.ast.source().unwrap_or("<script>"),
            started,
            result.is_ok(),
        );
        result.map_err(RuntimeError::Evaluate)
    }

    #[must_use]
    pub fn is_current(&self, generation: ScriptGeneration) -> bool {
        generation == self.generation
    }

    #[must_use]
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// The Rhai engine for [`crate::ScriptViewExtension::configure_rhai_engine`].
    pub(crate) fn engine_mut(&mut self) -> &mut Engine {
        &mut self.engine
    }

    /// Generate the official Rhai language-server definition source for every
    /// function/type/module registered on this engine.
    ///
    /// Standard packages are omitted because the language server supplies them.
    #[must_use]
    pub fn definition_source(&self) -> String {
        // Parameter names, doc comments and readable return types come from the
        // script docs; Rhai's own printer is the fallback.
        crate::script_docs::ScriptApi::from_engine(&self.engine).map_or_else(
            |_| {
                self.engine
                    .definitions()
                    .include_standard_packages(false)
                    .single_file()
            },
            |api| api.definitions(),
        )
    }

    /// Validate statically visible direct and method call arities in an entry
    /// script and its installed modules.
    ///
    /// This complements real lifecycle execution because Rhai resolves
    /// functions dynamically and an initial render cannot cover every branch.
    /// The catalog comes from the same registered Engine metadata used by
    /// [`Self::definition_source`].
    ///
    /// # Errors
    ///
    /// Returns a metadata or parse error if the lint catalog cannot be built.
    pub fn lint_known_calls(
        &mut self,
        entry_name: &str,
        entry_source: &str,
        modules: &BTreeMap<ModuleId, String>,
    ) -> Result<Vec<crate::KnownCallDiagnostic>, crate::KnownCallLintError> {
        crate::script_lint::lint_known_calls(
            &mut self.engine,
            entry_name,
            entry_source,
            modules,
            &BTreeSet::new(),
        )
        .map(|(diagnostics, _)| diagnostics)
    }

    /// [`Self::lint_known_calls`] for scripts that also call functions the
    /// Host registers on its own engine, such as the `[host]` declarations
    /// `gpui-rhai check` reads: calls to `host` count as known. Returns the
    /// diagnostics and the declared functions the sources call.
    ///
    /// # Errors
    ///
    /// Returns a metadata or parse error if the lint catalog cannot be built.
    pub fn lint_known_calls_with_host(
        &mut self,
        entry_name: &str,
        entry_source: &str,
        modules: &BTreeMap<ModuleId, String>,
        host: &BTreeSet<crate::HostFunction>,
    ) -> Result<
        (
            Vec<crate::KnownCallDiagnostic>,
            BTreeSet<crate::HostFunction>,
        ),
        crate::KnownCallLintError,
    > {
        crate::script_lint::lint_known_calls(
            &mut self.engine,
            entry_name,
            entry_source,
            modules,
            host,
        )
    }

    /// List entry-script functions that replace a native function of the same
    /// name and arity. Rhai prefers the script function for every call,
    /// including method calls inside imported components, so a helper named
    /// like a built-in breaks code that never mentions it.
    ///
    /// # Errors
    ///
    /// Returns a metadata or parse error if the lint catalog cannot be built.
    pub fn lint_shadowed_builtins(
        &mut self,
        entry_name: &str,
        entry_source: &str,
    ) -> Result<Vec<crate::ShadowedBuiltin>, crate::KnownCallLintError> {
        crate::script_lint::lint_shadowed_builtins(&mut self.engine, entry_name, entry_source)
    }

    /// Return a snapshot of components exported through this engine.
    ///
    /// # Errors
    ///
    /// Returns [`ComponentExportError`] if the export registry was poisoned by
    /// a prior panic.
    pub fn component_exports(&self) -> Result<ComponentRegistry, ComponentExportError> {
        self.component_exports.snapshot()
    }

    pub fn component_invocations(
        &self,
    ) -> impl ExactSizeIterator<Item = &ComponentInvocationRecipe> {
        self.component_invocations.values()
    }

    pub(crate) fn component_renderer_snapshot(
        &self,
    ) -> Result<BTreeMap<ModuleId, RegisteredComponentRender>, ComponentExportError> {
        self.component_renderers
            .try_borrow()
            .map(|renderers| renderers.clone())
            .map_err(|_| ComponentExportError::Borrowed)
    }

    pub(crate) fn restore_component_renderers(
        &self,
        renderers: BTreeMap<ModuleId, RegisteredComponentRender>,
    ) -> Result<(), ComponentExportError> {
        *self
            .component_renderers
            .try_borrow_mut()
            .map_err(|_| ComponentExportError::Borrowed)? = renderers;
        Ok(())
    }

    /// Clear component exports before evaluating a hot-reload candidate.
    ///
    /// # Errors
    ///
    /// Returns [`ComponentExportError`] if the collector is unavailable.
    pub fn clear_component_exports(&self) -> Result<(), ComponentExportError> {
        self.component_renderers
            .try_borrow_mut()
            .map_err(|_| ComponentExportError::Borrowed)?
            .clear();
        self.component_exports.clear()
    }

    /// Restore a prior export snapshot after a rejected candidate.
    ///
    /// # Errors
    ///
    /// Returns [`ComponentExportError`] if the collector is unavailable.
    pub fn restore_component_exports(
        &self,
        registry: ComponentRegistry,
    ) -> Result<(), ComponentExportError> {
        self.component_exports.replace(registry)
    }

    /// Register a namespaced Rust custom primitive and its Rhai constructor.
    ///
    /// # Errors
    ///
    /// Returns [`PrimitiveError`] when the descriptor conflicts or is invalid.
    pub fn register_primitive(
        &mut self,
        descriptor: PrimitiveDescriptor,
        handler: impl PrimitiveHandler + 'static,
    ) -> Result<(), PrimitiveError> {
        self.primitives.register(descriptor.clone(), handler)?;

        let namespace = descriptor.id.namespace().to_owned();
        let export = descriptor.export.clone();
        let id = descriptor.id;
        let primitives = self.primitives.clone();
        let generation = Rc::clone(&self.evaluation_generation);
        let module = self.primitive_modules.entry(namespace.clone()).or_default();
        FuncRegistration::new(export).set_into_module(
            module,
            move |mut props: Map| -> Result<UiNode, Box<EvalAltResult>> {
                let key = props
                    .remove("key")
                    .map(|value| {
                        if value.is::<ImmutableString>() {
                            Ok(value.cast::<ImmutableString>().to_string())
                        } else {
                            Err(Box::new(EvalAltResult::ErrorRuntime(
                                "primitive key must be a string".into(),
                                Position::NONE,
                            )))
                        }
                    })
                    .transpose()?;
                primitives
                    .create_node(&id, key, &props, generation.get())
                    .map_err(|error| {
                        Box::new(EvalAltResult::ErrorRuntime(
                            error.to_string().into(),
                            Position::NONE,
                        ))
                    })
            },
        );
        self.engine
            .register_static_module(namespace, module.clone().into());
        Ok(())
    }

    #[must_use]
    pub fn primitive_registry(&self) -> PrimitiveRegistry {
        self.primitives.clone()
    }

    /// Register a trusted Rust handler attachable by Rhai through `native_handler`.
    ///
    /// # Errors
    ///
    /// Returns descriptor/duplicate registry errors.
    pub fn register_native_handler(
        &self,
        descriptor: crate::NativeHandlerDescriptor,
        handler: impl FnMut(
            crate::NativeEvent,
            &mut UiRuntimeState,
            &mut gpui::Window,
            &mut gpui::App,
        ) -> Result<crate::EventResponse, String>
        + 'static,
    ) -> Result<(), crate::NativeHandlerError> {
        self.native_handlers.register(descriptor, handler)
    }

    #[must_use]
    pub fn native_handler_registry(&self) -> crate::NativeHandlerRegistry {
        self.native_handlers.clone()
    }

    #[must_use]
    pub fn syntax_registry(&self) -> crate::SyntaxRegistry {
        self.syntax_registry.clone()
    }

    #[must_use]
    pub fn document_runtime_config(&self) -> crate::DocumentRuntimeConfig {
        self.document_runtime.clone()
    }

    /// The Host defaults for data-backed virtual collections.
    #[must_use]
    pub fn virtual_collection_policy(&self) -> crate::VirtualCollectionPolicy {
        self.virtual_collection_policy.get()
    }

    /// Set the Host defaults for data-backed virtual collections, usually in
    /// `ScriptViewExtension::configure_engine`. A collection's own
    /// `overscan_items`, `batch_items` and `retain_items` take precedence. The
    /// policy applies from each collection's next render; values are clamped
    /// to their bounds.
    pub fn set_virtual_collection_policy(&self, policy: crate::VirtualCollectionPolicy) {
        self.virtual_collection_policy.set(policy.clamped());
    }

    /// Register one trusted Rust chart transform.
    ///
    /// # Errors
    ///
    /// Returns an invalid or duplicate transform ID diagnostic.
    #[cfg(feature = "charts")]
    pub fn register_chart_transform(
        &self,
        id: impl Into<String>,
        transform: impl crate::HostChartTransform + 'static,
    ) -> Result<(), crate::ChartTransformError> {
        self.chart_transforms.register(id, transform)
    }

    /// Register Host-owned GeoJSON/SVG geometry or typed map features.
    ///
    /// # Errors
    ///
    /// Returns an invalid or duplicate map diagnostic.
    #[cfg(feature = "charts")]
    pub fn register_chart_map(&self, map: crate::ChartGeoMap) -> Result<(), crate::ChartGeoError> {
        self.chart_geo.register_map(map)
    }

    /// Register one trusted Rust geo projection.
    ///
    /// # Errors
    ///
    /// Returns an invalid or duplicate projection ID diagnostic.
    #[cfg(feature = "charts")]
    pub fn register_chart_projection(
        &self,
        id: impl Into<String>,
        projection: impl crate::ChartGeoProjection + 'static,
    ) -> Result<(), crate::ChartGeoError> {
        self.chart_geo.register_projection(id, projection)
    }

    /// Register one trusted Rust custom chart series renderer.
    ///
    /// # Errors
    ///
    /// Returns an invalid or duplicate renderer ID diagnostic.
    #[cfg(feature = "charts")]
    pub fn register_chart_series(
        &self,
        id: impl Into<String>,
        renderer: impl crate::HostChartSeries + 'static,
    ) -> Result<(), crate::ChartSeriesExtensionError> {
        self.chart_series.register(id, renderer)
    }

    /// Register one trusted Rust chart value formatter.
    ///
    /// # Errors
    ///
    /// Returns an invalid or duplicate formatter ID diagnostic.
    #[cfg(feature = "charts")]
    pub fn register_chart_formatter(
        &self,
        id: impl Into<String>,
        formatter: impl crate::HostChartFormatter + 'static,
    ) -> Result<(), crate::ChartFormatterError> {
        self.chart_formatters.register(id, formatter)
    }

    #[cfg(feature = "charts")]
    #[must_use]
    pub fn chart_transform_registry(&self) -> crate::ChartTransformRegistry {
        self.chart_transforms.clone()
    }

    #[cfg(feature = "charts")]
    #[must_use]
    pub fn chart_geo_registry(&self) -> crate::ChartGeoRegistry {
        self.chart_geo.clone()
    }

    #[cfg(feature = "charts")]
    #[must_use]
    pub fn chart_series_registry(&self) -> crate::ChartSeriesRegistry {
        self.chart_series.clone()
    }

    #[cfg(feature = "charts")]
    #[must_use]
    pub fn chart_formatter_registry(&self) -> crate::ChartFormatterRegistry {
        self.chart_formatters.clone()
    }

    pub fn set_slow_threshold(&mut self, threshold: Duration) {
        self.slow_threshold = threshold;
    }

    /// Set the per-execution script operation budget.
    ///
    /// The default is [`DEFAULT_SCRIPT_OPERATION_LIMIT`]. This is a cumulative
    /// operation quota for each execution round, not a frame-time guarantee.
    /// A host that runs known one-shot, cacheable
    /// script phases (a layout pass, an analysis sweep) may raise it; the
    /// wall-clock slow threshold still flags anything that stalls the
    /// foreground. Scripts cannot change this limit; only the embedding
    /// application can.
    /// Zero normalizes to one; it never disables protection. Changes apply to
    /// subsequent calls. Native Rust work is not preempted by this quota.
    pub fn set_operation_limit(&mut self, limit: u64) {
        self.operation_limit.set(limit.max(1));
    }

    /// The per-execution script operation budget in force.
    #[must_use]
    pub fn operation_limit(&self) -> u64 {
        self.operation_limit.get()
    }

    /// Configure parser depth independently of execution/recursion/data limits.
    /// Defaults are global=64/function=64 in both debug and release. Zero
    /// normalizes to one rather than adopting Rhai's unlimited convention.
    pub fn set_expression_depth_limits(&mut self, global: usize, functions: usize) {
        self.engine
            .set_max_expr_depths(global.max(1), functions.max(1));
    }

    #[must_use]
    pub fn expression_depth_limits(&self) -> (usize, usize) {
        (
            self.engine.max_expr_depth(),
            self.engine.max_function_expr_depth(),
        )
    }

    #[must_use]
    pub fn take_timings(&self) -> Vec<ExecutionTiming> {
        std::mem::take(&mut *self.timings.borrow_mut())
    }

    /// Return the failed timing from the current execution session, if any.
    /// Starting the next compile, render, callback, or lifecycle call clears it.
    #[must_use]
    pub fn last_failed_timing(&self) -> Option<ExecutionTiming> {
        self.last_failed_timing.borrow().clone()
    }

    #[must_use]
    pub(crate) fn last_failed_component(&self) -> Option<ComponentInstancePath> {
        self.last_failed_component.borrow().clone()
    }

    fn record_timing(
        &self,
        operation: ExecutionOperation,
        source: &str,
        started: ExecutionTimingStart,
        succeeded: bool,
    ) {
        let duration = started.instant.elapsed();
        let operations = self.operation_total().saturating_sub(started.operations);
        let timing = ExecutionTiming {
            operation,
            source: source.to_owned(),
            duration,
            operations,
            operation_limit: started.operation_limit,
            round_operations: self.operation_total(),
            operation_semantics: OPERATION_SEMANTICS_VERSION,
            slow: duration >= self.slow_threshold,
            succeeded,
        };
        if !succeeded {
            *self.last_failed_timing.borrow_mut() = Some(timing.clone());
        }
        self.timings.borrow_mut().push(timing);
    }

    pub(crate) fn begin_execution_session(&self) {
        self.begin_execution_session_from(0);
    }

    fn begin_execution_session_from(&self, inherited_base: u64) {
        self.last_failed_timing.borrow_mut().take();
        self.last_failed_component.borrow_mut().take();
        self.operation_tracker.begin(inherited_base);
    }

    fn align_execution_session_to(&self, inherited_base: u64) {
        self.operation_tracker.align(inherited_base);
    }

    fn operation_total(&self) -> u64 {
        self.operation_tracker.total.get()
    }

    fn begin_timing(&self) -> ExecutionTimingStart {
        ExecutionTimingStart {
            instant: Instant::now(),
            operations: self.operation_total(),
            operation_limit: self.operation_limit(),
        }
    }

    fn candidate_generation(&mut self) -> ScriptGeneration {
        self.preparation_generation
            .unwrap_or_else(Self::allocate_generation)
    }

    fn allocate_generation() -> ScriptGeneration {
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
        ScriptGeneration(NEXT_GENERATION.fetch_add(1, Ordering::Relaxed))
    }
}

pub(crate) fn validate_runtime_ast(ast: &AST) -> Result<(), RuntimeError> {
    if ast
        .iter_functions()
        .any(|function| function.name == crate::invocation::NAMED_FUNCTION)
    {
        return Err(RuntimeError::Compile(Box::new(component_render_error(
            "`named_function` is reserved by the SDK's lexical Fn constructor",
        ))));
    }
    let mut invalid = None;
    ast.walk(&mut |path| {
        let Some(ASTNode::Stmt(Stmt::Assignment(assignment))) = path.last() else {
            return true;
        };
        if !matches!(
            assignment.1.lhs,
            Expr::ThisPtr(_) | Expr::Variable(..) | Expr::Index(..) | Expr::Dot(..)
        ) {
            invalid = Some(assignment.1.lhs.position());
            return false;
        }
        true
    });
    invalid.map_or(Ok(()), |position| {
        Err(RuntimeError::InvalidAssignmentTarget(position))
    })
}

fn validate_literal_imports(ast: &AST) -> Result<(), RuntimeError> {
    let mut dynamic = None;
    ast.walk(&mut |path| {
        let Some(ASTNode::Stmt(Stmt::Import(import, position))) = path.last() else {
            return true;
        };
        if matches!(import.0, Expr::StringConstant(..)) {
            true
        } else {
            dynamic = Some(*position);
            false
        }
    });
    dynamic.map_or(Ok(()), |position| {
        Err(RuntimeError::Import(format!(
            "Rhai imports must use a literal module string at {position}"
        )))
    })
}

fn register_node_apis(engine: &mut Engine) {
    crate::key_legend::register_key_legend_api(engine);
    // A caller-written shortcut as `#{ label, keystrokes, chords }`, formatted
    // like a bound action's (`cmd-p` is `⌘P` on macOS); a legend stays as is.
    FuncRegistration::new("key_shortcut")
        .in_global_namespace()
        .register_into_engine(engine, |text: ImmutableString| {
            crate::ActionShortcut::from_text(text.as_str())
                .to_ui_value()
                .into_dynamic()
        });
    FuncRegistration::new("text")
        .in_global_namespace()
        .register_into_engine(engine, text_node);
    FuncRegistration::new("text")
        .in_global_namespace()
        .register_into_engine(engine, rich_text_node);
    FuncRegistration::new("inline_prose")
        .in_global_namespace()
        .register_into_engine(engine, inline_prose_node);
    FuncRegistration::new("span")
        .in_global_namespace()
        .register_into_engine(engine, span_value);
    FuncRegistration::new("canvas")
        .in_global_namespace()
        .register_into_engine(engine, canvas_node);
    FuncRegistration::new("svg")
        .in_global_namespace()
        .register_into_engine(engine, svg_node);
    FuncRegistration::new("box")
        .in_global_namespace()
        .register_into_engine(engine, box_node);
    FuncRegistration::new("fragment")
        .in_global_namespace()
        .register_into_engine(engine, fragment_node);
    FuncRegistration::new("motion_group")
        .in_global_namespace()
        .register_into_engine(engine, motion_group_node);
    FuncRegistration::new("stack")
        .in_global_namespace()
        .register_into_engine(engine, stack_node);
    FuncRegistration::new("handled")
        .in_global_namespace()
        .register_into_engine(engine, || crate::EventResponse::new().stop());
    FuncRegistration::new("propagate")
        .in_global_namespace()
        .register_into_engine(engine, crate::EventResponse::new);
    FuncRegistration::new("event_response")
        .in_global_namespace()
        .register_into_engine(engine, crate::EventResponse::new);
    FuncRegistration::new("column")
        .in_global_namespace()
        .register_into_engine(engine, column_node);
    FuncRegistration::new("row")
        .in_global_namespace()
        .register_into_engine(engine, row_node);
    FuncRegistration::new("error_boundary")
        .in_global_namespace()
        .register_into_engine(engine, error_boundary_node);
    FuncRegistration::new("error_boundary_lazy")
        .in_global_namespace()
        .register_into_engine(engine, lazy_error_boundary_node);
    FuncRegistration::new("asset")
        .in_global_namespace()
        .register_into_engine(engine, asset_id_from_script);
    FuncRegistration::new("image")
        .in_global_namespace()
        .register_into_engine(engine, image_node);
    FuncRegistration::new("image")
        .in_global_namespace()
        .register_into_engine(engine, asset_image_node);
    FuncRegistration::new("directional_image")
        .in_global_namespace()
        .register_into_engine(engine, directional_image_node);
    FuncRegistration::new("directional_image")
        .in_global_namespace()
        .register_into_engine(engine, directional_asset_image_node);
    FuncRegistration::new("image_source")
        .in_global_namespace()
        .register_into_engine(engine, generic_image_node);
    FuncRegistration::new("directional_image_source")
        .in_global_namespace()
        .register_into_engine(engine, generic_directional_image_node);
    FuncRegistration::new("overlay")
        .in_global_namespace()
        .register_into_engine(engine, overlay_node);
    FuncRegistration::new("layer")
        .in_global_namespace()
        .register_into_engine(engine, layer_node);
}

fn register_native_handler_api(engine: &mut Engine, registry: &crate::NativeHandlerRegistry) {
    let registry = registry.clone();
    FuncRegistration::new("native_handler")
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |id: ImmutableString| -> Result<crate::NativeHandlerRef, Box<EvalAltResult>> {
                let id = crate::NativeHandlerId::parse(id.to_string())
                    .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                registry
                    .resolve(&id)
                    .map_err(|error| Box::new(component_render_error(error.to_string())))
            },
        );
}

pub(crate) const RHAI_MAX_ARRAY_SIZE: usize = 10_000;
pub(crate) const RHAI_MAX_MAP_SIZE: usize = 100_000;
pub(crate) const RHAI_MAX_STRING_SIZE: usize = 1_048_576;
pub(crate) const RHAI_MAX_DATA_DEPTH: usize = 64;

/// The parser's expression depth at the top level and inside a function. A
/// builder-style style chain in a node in a closure costs a level per call, so
/// 32 in a function rejected ordinary view code; 64 still stays clear of the
/// main thread's stack, where scripts compile and run.
pub(crate) const EXPRESSION_DEPTHS: (usize, usize) = (64, 64);

/// Rhai reports a keyword where a name belongs as a missing name: `import
/// "components/switch" as switch;` fails with "Expecting name of a variable".
/// Say which keyword it was instead.
pub(crate) fn explain_keyword_name(source: &str, error: rhai::ParseError) -> rhai::ParseError {
    let rhai::ParseError(kind, position) = &error;
    let (Some(line), Some(column)) = (position.line(), position.position()) else {
        return error;
    };
    let word: String = source
        .lines()
        .nth(line - 1)
        .unwrap_or_default()
        .chars()
        .skip(column - 1)
        .skip_while(|ch| ch.is_whitespace())
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .collect();
    // `word` holds only identifier characters, so any token it spells is a keyword.
    if rhai::Token::lookup_symbol_from_syntax(&word).is_none() {
        return error;
    }
    let misuse = match &**kind {
        rhai::ParseErrorType::VariableExpected => "name a variable or an import alias".to_owned(),
        rhai::ParseErrorType::FnMissingName => "name a function".to_owned(),
        rhai::ParseErrorType::PropertyExpected => {
            format!("name a property; index it as `[\"{word}\"]`")
        }
        rhai::ParseErrorType::MissingToken(token, description)
            if token == "}" && description.contains("object map literal") =>
        {
            format!("be a bare map key; quote it as `\"{word}\"`")
        }
        _ => return error,
    };
    let message = format!("`{word}` is a Rhai keyword and cannot {misuse}");
    rhai::ParseError(
        Box::new(rhai::ParseErrorType::BadInput(
            rhai::LexError::ImproperSymbol(word, message),
        )),
        *position,
    )
}

fn configure_engine_limits(engine: &mut Engine) {
    crate::invocation::register_named_functions(engine);
    engine.set_max_call_levels(64);
    // Explicit defaults avoid Rhai's profile-dependent parser defaults. A
    // trusted Host may configure these separately; ordinary applications do
    // not inherit another application's deeper expression policy.
    engine.set_max_expr_depths(EXPRESSION_DEPTHS.0, EXPRESSION_DEPTHS.1);
    // Rhai's counter is evaluator-local and cloned into stored callback
    // contexts. The runtime's progress adapter enforces one cumulative budget
    // across nested evaluators and starts delayed callbacks with fresh quota.
    engine.set_max_operations(0);
    engine.set_max_array_size(RHAI_MAX_ARRAY_SIZE);
    engine.set_max_map_size(RHAI_MAX_MAP_SIZE);
    engine.set_max_string_size(RHAI_MAX_STRING_SIZE);
}

fn register_define_component_api(
    engine: &mut Engine,
    exports: &ComponentExportCollector,
    renderers: &ComponentRenderRegistry,
    generation: &Rc<Cell<ScriptGeneration>>,
) {
    let exports = exports.clone();
    let renderers = Rc::clone(renderers);
    let generation = Rc::clone(generation);
    FuncRegistration::new("define_component")
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |mut raw: Map| -> Result<(), Box<EvalAltResult>> {
                let render = raw.remove("render").ok_or_else(|| {
                    Box::new(component_render_error(
                        "define_component requires a named `render` function",
                    ))
                })?;
                if !render.is::<FnPtr>() {
                    return Err(Box::new(component_render_error(
                        "define_component `render` must be a function pointer",
                    )));
                }
                let mut render = render.cast::<FnPtr>();
                crate::invocation::take_function_environment(&mut render);
                if render.is_anonymous() || render.is_curried() {
                    return Err(Box::new(component_render_error(
                        "formal component render must be an uncurried named function",
                    )));
                }
                if let Some(schema) = raw.get_mut("schema")
                    && schema.is::<Map>()
                {
                    let mut map = schema.clone_cast::<Map>();
                    if let Some(state) = map.remove("state") {
                        map.insert(
                            "state".into(),
                            normalize_state_defaults(state, "component.schema.state")?,
                        );
                        *schema = Dynamic::from_map(map);
                    }
                }
                let decoded: crate::ComponentDefinition =
                    rhai::serde::from_dynamic(&Dynamic::from_map(raw))?;
                let definition = crate::ComponentDefinition::new(decoded.metadata, decoded.schema)
                    .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                let id = definition.metadata.id.clone();
                exports
                    .register_definition(definition)
                    .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                renderers
                    .try_borrow_mut()
                    .map_err(|_| {
                        Box::new(component_render_error(
                            "component render registry is already borrowed",
                        ))
                    })?
                    .insert(
                        id,
                        RegisteredComponentRender {
                            generation: generation.get(),
                            render,
                        },
                    );
                Ok(())
            },
        );
}

/// State field defaults are plain Rhai values the field schema types, or tagged
/// `UiValue`s (`#{ type: "integer", value: 0 }`, tagged at every level). A map of only
/// `type` (a `UiValue` tag) and `value` is a tagged one; anything else is plain.
fn normalize_state_defaults(raw: Dynamic, path: &str) -> Result<Dynamic, Box<EvalAltResult>> {
    if !raw.is::<Map>() {
        return Ok(raw);
    }
    let mut raw = raw.cast::<Map>();
    let Some(fields) = raw.get_mut("fields").filter(|fields| fields.is::<Map>()) else {
        return Ok(Dynamic::from_map(raw));
    };
    let mut entries = fields.clone_cast::<Map>();
    for (name, field) in &mut entries {
        if !field.is::<Map>() {
            continue;
        }
        let mut field_map = field.clone_cast::<Map>();
        let Some(value) = field_map.get("default") else {
            continue;
        };
        if is_tagged_ui_value(value) {
            rhai::serde::from_dynamic::<UiValue>(value).map_err(|source| {
                Box::new(component_render_error(format!(
                    "{path}.fields.{name}.default: expected recursively tagged UiValue; a `#{{ type, value }}` default needs type/value descriptors at every level, or write the plain value ({source})"
                )))
            })?;
            continue;
        }
        let Some(schema) = field_map
            .get("schema")
            .and_then(|schema| rhai::serde::from_dynamic::<crate::ValueSchema>(schema).ok())
        else {
            continue;
        };
        let plain = UiValue::from_dynamic(value.clone())
            .map(|plain| schema.infer(plain))
            .map_err(|error| error.to_string())
            .and_then(|plain| {
                schema
                    .validate_ui_value(&plain)
                    .map(|()| plain)
                    .map_err(|error| error.to_string())
            })
            .map_err(|issue| {
                Box::new(component_render_error(format!(
                    "{path}.fields.{name}.default: {issue}"
                )))
            })?;
        field_map.insert("default".into(), rhai::serde::to_dynamic(&plain)?);
        *field = Dynamic::from_map(field_map);
    }
    *fields = Dynamic::from_map(entries);
    Ok(Dynamic::from_map(raw))
}

fn is_tagged_ui_value(value: &Dynamic) -> bool {
    const TAGS: [&str; 8] = [
        "null", "bool", "integer", "float", "string", "array", "map", "handle",
    ];
    value.clone().try_cast::<Map>().is_some_and(|map| {
        map.keys().all(|key| key == "type" || key == "value")
            && map
                .get("type")
                .and_then(|tag| tag.clone().into_immutable_string().ok())
                .is_some_and(|tag| TAGS.contains(&tag.as_str()))
    })
}

fn register_component_runtime_apis(
    engine: &mut Engine,
    exports: &ComponentExportCollector,
    generation: &Rc<Cell<ScriptGeneration>>,
    virtual_policy: &Rc<Cell<crate::VirtualCollectionPolicy>>,
) -> (ActiveComponentRenderState, ComponentRenderRegistry) {
    let active = Rc::new(RefCell::new(None));
    let renderers = Rc::new(RefCell::new(BTreeMap::new()));
    register_define_component_api(engine, exports, &renderers, generation);
    register_render_component_api(engine, exports, &renderers, &active);
    register_effect_api(engine, &active);
    register_timer_api(engine, &active);
    register_signal_api(engine, &active);
    register_element_ref_api(engine, &active);
    register_virtual_collection_api(engine, &active, virtual_policy);
    register_node_factory_api(engine, &active);
    (active, renderers)
}

fn register_render_component_api(
    engine: &mut Engine,
    exports: &ComponentExportCollector,
    renderers: &ComponentRenderRegistry,
    active: &ActiveComponentRenderState,
) {
    let exports = exports.clone();
    let renderers = Rc::clone(renderers);
    let active = Rc::clone(active);
    FuncRegistration::new("render_component")
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |call: rhai::NativeCallContext<'_>,
                  id: ImmutableString,
                  props: Map|
                  -> Result<UiNode, Box<EvalAltResult>> {
                let id = ModuleId::parse(id.to_string())
                    .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                let generation = active
                    .try_borrow()
                    .map_err(|_| {
                        Box::new(component_render_error(
                            "component render stack is already borrowed",
                        ))
                    })?
                    .as_ref()
                    .ok_or_else(|| {
                        Box::new(component_render_error(
                            "render_component may run only inside view",
                        ))
                    })?
                    .generation;
                let registered = renderers
                    .try_borrow()
                    .map_err(|_| {
                        Box::new(component_render_error(
                            "component render registry is already borrowed",
                        ))
                    })?
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| {
                        Box::new(component_render_error(format!(
                            "component `{id}` has no registered render function"
                        )))
                    })?;
                if registered.generation != generation {
                    return Err(Box::new(component_render_error(format!(
                        "component `{id}` render belongs to stale generation {}",
                        registered.generation
                    ))));
                }
                execute_component_render(
                    &call,
                    &exports,
                    &active,
                    id.as_str().into(),
                    props,
                    &registered.render,
                )
            },
        );
}

#[allow(clippy::too_many_lines)] // One cohesive Rhai component transaction; splitting hides ordering.
fn execute_component_render(
    call: &rhai::NativeCallContext<'_>,
    exports: &ComponentExportCollector,
    active: &ActiveComponentRenderState,
    id: ImmutableString,
    props: Map,
    render: &FnPtr,
) -> Result<UiNode, Box<EvalAltResult>> {
    let generation = active
        .try_borrow()
        .map_err(|_| {
            Box::new(component_render_error(
                "component render stack is already borrowed",
            ))
        })?
        .as_ref()
        .ok_or_else(|| {
            Box::new(component_render_error(
                "formal component rendering may run only inside view",
            ))
        })?
        .generation;
    let (component, mut invocation) = resolve_component_invocation(exports, id, props, generation)?;
    if render.is_anonymous() || render.is_curried() {
        return Err(Box::new(component_render_error(
            "formal component render must be an uncurried named function",
        )));
    }
    let part_styles = component_part_styles(&invocation.props);
    let recipe_props = invocation.retained_props.clone();
    let declared_key = invocation.key.clone();
    let render_recipe = render.clone();
    let (path, caller_context) = reserve_component_path(call, &component, &invocation, active)?;
    if let Some(node) = try_reuse_component_subtree(
        active,
        &path,
        &caller_context,
        &component,
        &invocation,
        render,
    )? {
        return Ok(node);
    }
    let native_context = crate::invocation::ScriptInvocationContext::capture_retained(call);
    let caller_binding = factory_binding(active, &caller_context)
        .unwrap_or_else(|| caller_component_binding(call, &caller_context));
    bind_component_callback_props(
        &mut invocation.props,
        &component.schema.props,
        &caller_binding,
    );
    bind_component_node_props(
        &mut invocation.props,
        &component.schema.props,
        &caller_binding,
    );
    let event_callbacks = component_event_callbacks(&component, &invocation.props);
    let recipe_event_callbacks = event_callbacks.clone();
    let script_props = invocation.props.clone();
    let context = enter_component_render(
        &path,
        &component,
        &invocation,
        native_context.clone(),
        active,
    )?;
    let recipe_component_context = context.clone();
    let result = render.call_within_context::<UiNode>(call, (context, invocation.props));
    if result.is_err() {
        record_component_render_failure(active, &path);
    }
    register_component_event_callbacks(
        active,
        &path,
        &caller_context,
        event_callbacks,
        &native_context,
    )?;
    let (environment, reusable) = component_render_metadata(active, &recipe_component_context)?;
    leave_component_render(active)?;
    let mut node = result?;
    node = node.with_owned_part_styles(part_styles.clone());
    let snapshot = crate::node::ComponentOwnedSnapshot::default();
    node = node.with_component_root_snapshot(path.clone(), snapshot.reference());
    node.bind_component_scope(
        &path,
        recipe_component_context.component_incarnation(),
        &component.schema.events,
        Some(&native_context),
    );
    register_component_invocation(
        active,
        ComponentInvocationRecipe {
            path: path.clone(),
            parent: caller_context.component_path().clone(),
            component: component.metadata.id.clone(),
            export: component.metadata.export.clone(),
            declared_key,
            props: recipe_props,
            script_props,
            component_context: recipe_component_context,
            style_parts: Rc::new(component.schema.parts.clone()),
            caller_context: caller_context.clone(),
            part_styles,
            event_callbacks: recipe_event_callbacks,
            component_events: component.schema.events.clone(),
            declared_effects: component.schema.effects.clone(),
            render: render_recipe,
            snapshot,
            context: native_context.clone(),
            generation,
            environment,
            reusable,
        },
    )?;
    Ok(node)
}

/// The binding of the Node factory rendering for `caller`, when the caller is the
/// component that received it: a component the factory renders directly calls back
/// into the factory's scope, not into the component that rendered the factory.
fn factory_binding(
    active: &ActiveComponentRenderState,
    caller: &UiContext,
) -> Option<ComponentCallbackBinding> {
    let guard = active.try_borrow().ok()?;
    let scope = guard.as_ref()?.factory_scopes.last()?;
    (scope.receiver == *caller.callback_component_path()).then(|| scope.binding.clone())
}

fn caller_component_binding(
    call: &rhai::NativeCallContext<'_>,
    caller_context: &UiContext,
) -> ComponentCallbackBinding {
    ComponentCallbackBinding {
        component: caller_context.callback_component_path().clone(),
        incarnation: caller_context.callback_component_incarnation(),
        events: caller_context.callback_event_schemas().clone(),
        context: Some(caller_context.native_context().cloned().unwrap_or_else(|| {
            crate::invocation::ScriptInvocationContext::capture_entry_retained(call)
        })),
        is_node_factory: false,
    }
}

fn component_render_metadata(
    active: &ActiveComponentRenderState,
    context: &UiContext,
) -> Result<(ComponentRenderEnvironment, bool), Box<EvalAltResult>> {
    let guard = active.try_borrow().map_err(|_| {
        Box::new(component_render_error(
            "component render stack is already borrowed",
        ))
    })?;
    let render = guard.as_ref().ok_or_else(|| {
        Box::new(component_render_error(
            "formal component rendering may run only inside view",
        ))
    })?;
    Ok((render.environment, context.component_render_is_reusable()))
}

fn record_component_render_failure(
    active: &ActiveComponentRenderState,
    component: &ComponentInstancePath,
) {
    if let Ok(mut active) = active.try_borrow_mut()
        && let Some(active) = active.as_mut()
        && active.failed_component.is_none()
    {
        active.failed_component = Some(component.clone());
    }
}

fn try_reuse_component_subtree(
    shared: &ActiveComponentRenderState,
    path: &ComponentInstancePath,
    caller_context: &UiContext,
    component: &crate::ComponentDefinition,
    invocation: &crate::ComponentInvocation,
    render: &FnPtr,
) -> Result<Option<UiNode>, Box<EvalAltResult>> {
    let mut guard = shared.try_borrow_mut().map_err(|_| {
        Box::new(component_render_error(
            "component render stack is already borrowed",
        ))
    })?;
    let active = guard.as_mut().ok_or_else(|| {
        Box::new(component_render_error(
            "formal component rendering may run only inside view",
        ))
    })?;
    let Some(scope) =
        reusable_component_scope(active, path, caller_context, component, invocation, render)
    else {
        return Ok(None);
    };

    let reused_components = scope.invocations.len();
    for candidate in scope.invocations.keys() {
        let retained = active.transaction.retain_existing(candidate);
        debug_assert!(
            retained,
            "reuse candidates were checked against the state snapshot"
        );
    }
    active.seen.extend(scope.invocations.keys().cloned());
    active.invocations.extend(scope.invocations);
    active.event_handlers.extend(scope.event_handlers);
    active.effects.extend(scope.resources.effects);
    active.timers.extend(scope.resources.timers);
    active.signals.extend(scope.resources.signals);
    active.element_refs.extend(scope.resources.element_refs);
    active
        .virtual_collections
        .extend(scope.resources.virtual_collections);
    active
        .reused
        .push((component.metadata.id.to_string(), reused_components));
    Ok(Some(scope.node))
}

fn prune_virtual_read_contributions(
    context: &UiContext,
    id: &crate::VirtualCollectionId,
    data: &crate::VirtualCollectionData,
    indices: &BTreeSet<usize>,
    retained: &UiNode,
) -> Result<(), RuntimeError> {
    let mut active = retained.virtual_read_contributions();
    active.extend(
        indices
            .iter()
            .filter_map(|index| data.key(*index))
            .map(
                |key| crate::read_dependency::ReadContribution::VirtualItem {
                    collection: id.clone(),
                    key: key.to_owned(),
                },
            ),
    );
    context
        .runtime()
        .try_borrow_mut()
        .map_err(|_| RuntimeError::ComponentRuntime("UI state is already borrowed".into()))?
        .retain_virtual_read_contributions(context.component_path(), &active);
    Ok(())
}

fn retain_virtual_component_manifest(
    shared: &ActiveComponentRenderState,
) -> Result<(), RuntimeError> {
    let mut guard = shared.try_borrow_mut().map_err(|_| {
        RuntimeError::ComponentRuntime("component render stack is already borrowed".to_owned())
    })?;
    let active = guard.as_mut().ok_or_else(|| {
        RuntimeError::ComponentRuntime("virtual render has no active transaction".to_owned())
    })?;
    let Some(reuse) = active.reuse.as_ref() else {
        return Ok(());
    };
    let mut retained = reuse
        .invocations
        .keys()
        .filter(|path| reuse.subtrees.contains(path))
        .cloned()
        .collect::<BTreeSet<_>>();
    // A transparent component can share its display root with its parent.
    // Follow committed invocation ownership, not only display-root markers.
    let mut children = BTreeMap::<ComponentInstancePath, Vec<ComponentInstancePath>>::new();
    for (path, recipe) in &reuse.invocations {
        children
            .entry(recipe.parent.clone())
            .or_default()
            .push(path.clone());
    }
    let mut pending = retained.iter().cloned().collect::<Vec<_>>();
    while let Some(parent) = pending.pop() {
        for child in children.get(&parent).into_iter().flatten() {
            if retained.insert(child.clone()) {
                pending.push(child.clone());
            }
        }
    }
    for path in &retained {
        if !active.transaction.retain_existing(path) {
            return Err(RuntimeError::ComponentRuntime(format!(
                "retained virtual component `{path}` has no committed state"
            )));
        }
    }
    active.seen.extend(retained.iter().cloned());
    active.invocations.extend(
        reuse
            .invocations
            .iter()
            .filter(|(path, _)| retained.contains(*path))
            .map(|(path, recipe)| (path.clone(), recipe.clone())),
    );
    active.event_handlers.extend(
        reuse
            .event_handlers
            .iter()
            .filter(|((path, _), _)| retained.contains(path))
            .map(|(id, callback)| (id.clone(), callback.clone())),
    );
    active.effects.extend(
        reuse
            .effects
            .iter()
            .filter(|(id, _)| retained.contains(id.component()))
            .map(|(id, descriptor)| (id.clone(), descriptor.clone())),
    );
    active.timers.extend(
        reuse
            .timers
            .iter()
            .filter(|(id, _)| retained.contains(id.component()))
            .map(|(id, descriptor)| (id.clone(), descriptor.clone())),
    );
    active.signals.extend(
        reuse
            .signals
            .iter()
            .filter(|(id, _)| retained.contains(id.component()))
            .map(|(id, descriptor)| (id.clone(), descriptor.clone())),
    );
    active.element_refs.extend(
        reuse
            .element_refs
            .iter()
            .filter(|id| retained.contains(id.component()))
            .cloned(),
    );
    active.virtual_collections.extend(
        reuse
            .virtual_collections
            .iter()
            .filter(|(id, _)| reuse.previous_root.virtual_collection_spec(id).is_some())
            .map(|(id, recipe)| (id.clone(), recipe.clone())),
    );
    Ok(())
}

fn reusable_component_scope(
    active: &ActiveComponentRender,
    path: &ComponentInstancePath,
    caller_context: &UiContext,
    component: &crate::ComponentDefinition,
    invocation: &crate::ComponentInvocation,
    render: &FnPtr,
) -> Option<ReusedComponentScope> {
    let reuse = active.reuse.as_ref()?;
    if reuse.dirty.iter().any(|dirty| dirty.is_within(path)) {
        return None;
    }
    let recipe = reuse.invocations.get(path)?;
    if !recipe.reusable
        || recipe.generation != active.generation
        || recipe.environment != active.environment
        || recipe.parent != *caller_context.component_path()
        || recipe.component != component.metadata.id
        || recipe.export != component.metadata.export
        || recipe.declared_key != invocation.key
        || recipe.render.fn_name() != render.fn_name()
        || !recipe.props.reusable_eq(&invocation.retained_props)
    {
        return None;
    }
    let invocations = reuse
        .invocations
        .range(path.clone()..)
        .take_while(|(candidate, _)| candidate.is_within(path))
        .map(|(candidate, recipe)| (candidate.clone(), recipe.clone()))
        .collect::<BTreeMap<_, _>>();
    if invocations.is_empty()
        || invocations.values().any(|recipe| !recipe.reusable)
        || invocations
            .keys()
            .any(|candidate| !active.state_snapshot.contains_instance(candidate))
    {
        return None;
    }
    let node = if let Some(snapshot) = recipe.snapshot.current() {
        let mut node = snapshot.as_ref().clone();
        node.hydrate_component_subtrees();
        node
    } else {
        reuse.subtrees.get(&reuse.previous_root, path)?.clone()
    };
    Some(ReusedComponentScope {
        node,
        invocations,
        event_handlers: reuse
            .event_handlers
            .range((path.clone(), String::new())..)
            .take_while(|((candidate, _), _)| candidate.is_within(path))
            .map(|(id, callback)| (id.clone(), callback.clone()))
            .collect(),
        resources: reused_component_resources(reuse, path),
    })
}

fn reused_component_resources(
    reuse: &ComponentReuseSnapshot,
    path: &ComponentInstancePath,
) -> ReusedComponentResources {
    ReusedComponentResources {
        effects: reuse
            .effects
            .iter()
            .filter(|(id, _)| id.component().is_within(path))
            .map(|(id, descriptor)| (id.clone(), descriptor.clone()))
            .collect(),
        timers: reuse
            .timers
            .iter()
            .filter(|(id, _)| id.component().is_within(path))
            .map(|(id, descriptor)| (id.clone(), descriptor.clone()))
            .collect(),
        signals: reuse
            .signals
            .iter()
            .filter(|(id, _)| id.component().is_within(path))
            .map(|(id, descriptor)| (id.clone(), descriptor.clone()))
            .collect(),
        element_refs: reuse
            .element_refs
            .iter()
            .filter(|id| id.component().is_within(path))
            .cloned()
            .collect(),
        virtual_collections: reuse
            .virtual_collections
            .iter()
            .filter(|(id, _)| id.component.is_within(path))
            .map(|(id, recipe)| (id.clone(), recipe.clone()))
            .collect(),
    }
}

fn register_component_invocation(
    active: &ActiveComponentRenderState,
    recipe: ComponentInvocationRecipe,
) -> Result<(), Box<EvalAltResult>> {
    let mut guard = active.try_borrow_mut().map_err(|_| {
        Box::new(component_render_error(
            "component render stack is already borrowed",
        ))
    })?;
    let active = guard.as_mut().ok_or_else(|| {
        Box::new(component_render_error(
            "formal component rendering may run only inside view",
        ))
    })?;
    active.invocations.insert(recipe.path.clone(), recipe);
    Ok(())
}

fn resolve_component_invocation(
    exports: &ComponentExportCollector,
    id: ImmutableString,
    props: Map,
    generation: ScriptGeneration,
) -> Result<(crate::ComponentDefinition, crate::ComponentInvocation), Box<EvalAltResult>> {
    let id: String = id.into();
    let id =
        ModuleId::parse(id).map_err(|error| Box::new(component_render_error(error.to_string())))?;
    let registry = exports
        .snapshot()
        .map_err(|error| Box::new(component_render_error(error.to_string())))?;
    let component = registry.get(&id).cloned().ok_or_else(|| {
        Box::new(component_render_error(format!(
            "component `{id}` is not exported"
        )))
    })?;
    let key = props.get("key").and_then(|value| {
        value
            .is::<ImmutableString>()
            .then(|| value.clone_cast::<ImmutableString>().to_string())
    });
    let invocation = component
        .invoke_with_generation(key, props, generation)
        .map_err(|error| Box::new(component_render_error(error.to_string())))?;
    Ok((component, invocation))
}

fn reserve_component_path(
    call: &rhai::NativeCallContext<'_>,
    component: &crate::ComponentDefinition,
    invocation: &crate::ComponentInvocation,
    shared: &ActiveComponentRenderState,
) -> Result<(ComponentInstancePath, UiContext), Box<EvalAltResult>> {
    let mut guard = shared.try_borrow_mut().map_err(|_| {
        Box::new(component_render_error(
            "component render stack is already borrowed",
        ))
    })?;
    let active = guard.as_mut().ok_or_else(|| {
        Box::new(component_render_error(
            "formal component rendering may run only inside view",
        ))
    })?;
    let caller_context = active.contexts.last().cloned().ok_or_else(|| {
        Box::new(component_render_error(
            "component render context stack has no caller",
        ))
    })?;
    let parent = active.stack.last().cloned().ok_or_else(|| {
        Box::new(component_render_error(
            "component render stack has no application root",
        ))
    })?;
    let key = invocation.key.clone().unwrap_or_else(|| {
        let callsite = format!(
            "{}@{}",
            call.call_source().unwrap_or("<script>"),
            call.call_position()
        );
        let occurrence = active
            .positions
            .entry(format!("{parent}/{}/{callsite}", component.metadata.export))
            .or_default();
        let key = format!("{callsite}#{occurrence}");
        *occurrence = occurrence.saturating_add(1);
        key
    });
    let path = parent.child(&component.metadata.export, key);
    if !active.seen.insert(path.clone()) {
        return Err(Box::new(component_render_error(format!(
            "duplicate component instance path `{path}`; add a stable key"
        ))));
    }
    Ok((path, caller_context))
}

fn enter_component_render(
    path: &ComponentInstancePath,
    component: &crate::ComponentDefinition,
    invocation: &crate::ComponentInvocation,
    native_context: crate::invocation::ScriptInvocationContext,
    shared: &ActiveComponentRenderState,
) -> Result<UiContext, Box<EvalAltResult>> {
    let mut guard = shared.try_borrow_mut().map_err(|_| {
        Box::new(component_render_error(
            "component render stack is already borrowed",
        ))
    })?;
    let active = guard.as_mut().ok_or_else(|| {
        Box::new(component_render_error(
            "formal component rendering may run only inside view",
        ))
    })?;
    active
        .transaction
        .mount(path.clone(), &component.schema.state)
        .map_err(|error| Box::new(component_render_error(error.to_string())))?;
    {
        let mut runtime = active
            .root_context
            .runtime()
            .try_borrow_mut()
            .map_err(|_| Box::new(component_render_error("UI state is already borrowed")))?;
        runtime
            .component_state
            .mount_instance(path.clone(), &component.schema.state)
            .map_err(|error| Box::new(component_render_error(error.to_string())))?;
    }
    let context = active
        .root_context
        .for_component(path.clone(), component.schema.events.clone())
        .with_component_styles(
            component,
            component_root_style(&invocation.props),
            component_part_styles(&invocation.props),
        )
        .map_err(|error| Box::new(component_render_error(error.to_string())))?
        .with_native_context(Some(native_context))
        .with_generation(active.generation);
    active.stack.push(path.clone());
    active.contexts.push(context.clone());
    active
        .effect_keys
        .push(Some(component.schema.effects.clone()));
    Ok(context)
}

fn leave_component_render(active: &ActiveComponentRenderState) -> Result<(), Box<EvalAltResult>> {
    let mut guard = active.try_borrow_mut().map_err(|_| {
        Box::new(component_render_error(
            "component render stack is already borrowed",
        ))
    })?;
    if let Some(active) = guard.as_mut() {
        active.stack.pop();
        active.contexts.pop();
        active.effect_keys.pop();
    }
    Ok(())
}

fn register_effect_api(engine: &mut Engine, active: &ActiveComponentRenderState) {
    let active = Rc::clone(active);
    FuncRegistration::new("effect")
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |call: rhai::NativeCallContext<'_>,
                  key: ImmutableString,
                  dependencies: Dynamic,
                  start: FnPtr,
                  cleanup: FnPtr|
                  -> Result<(), Box<EvalAltResult>> {
                let key = key.to_string();
                let (component, context, generation, declared) = {
                    let guard = active.try_borrow().map_err(|_| {
                        Box::new(component_render_error(
                            "component render stack is already borrowed",
                        ))
                    })?;
                    let render = guard.as_ref().ok_or_else(|| {
                        Box::new(component_render_error(
                            "effect may run only during formal component render",
                        ))
                    })?;
                    let context = render.contexts.last().cloned().ok_or_else(|| {
                        Box::new(component_render_error(
                            "component render context stack is empty",
                        ))
                    })?;
                    let declared =
                        render
                            .effect_keys
                            .last()
                            .cloned()
                            .flatten()
                            .ok_or_else(|| {
                                Box::new(component_render_error(
                                    "effects may be declared only by formal components",
                                ))
                            })?;
                    (
                        context.component_path().clone(),
                        context,
                        render.generation,
                        declared,
                    )
                };
                if !declared.contains(&key) {
                    return Err(Box::new(component_render_error(
                        crate::EffectError::Undeclared { component, key }.to_string(),
                    )));
                }
                let id = crate::EffectId::new(component.clone(), key.clone())
                    .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                let dependencies = UiValue::from_dynamic(dependencies)
                    .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                let native_context =
                    crate::invocation::ScriptInvocationContext::capture_retained(&call);
                let mut start = ScriptCallback::try_from_fn_ptr(start, generation)
                    .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                start.bind_component_scope_if_unset(
                    &component,
                    context.component_incarnation(),
                    context.event_schemas().clone(),
                );
                start.bind_native_context_if_unset(native_context.clone());
                let mut cleanup = ScriptCallback::try_from_fn_ptr(cleanup, generation)
                    .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                cleanup.bind_component_scope_if_unset(
                    &component,
                    context.component_incarnation(),
                    context.event_schemas().clone(),
                );
                cleanup.bind_native_context_if_unset(native_context);
                let descriptor =
                    crate::EffectDescriptor::new(id.clone(), dependencies, start, cleanup);
                let mut guard = active.try_borrow_mut().map_err(|_| {
                    Box::new(component_render_error(
                        "component render stack is already borrowed",
                    ))
                })?;
                let render = guard.as_mut().ok_or_else(|| {
                    Box::new(component_render_error(
                        "effect may run only during formal component render",
                    ))
                })?;
                if render.effects.insert(id, descriptor).is_some() {
                    return Err(Box::new(component_render_error(
                        crate::EffectError::Duplicate { component, key }.to_string(),
                    )));
                }
                Ok(())
            },
        );
}

fn register_timer_api(engine: &mut Engine, active: &ActiveComponentRenderState) {
    // `timeout` fires once; `interval` fires every period until removed,
    // changed or cancelled. Both share one key space per component.
    for (name, repeat) in [("timeout", false), ("interval", true)] {
        let active = Rc::clone(active);
        FuncRegistration::new(name)
            .in_global_namespace()
            .register_into_engine(
                engine,
                move |call: rhai::NativeCallContext<'_>,
                      key: ImmutableString,
                      delay_ms: rhai::INT,
                      paused: bool,
                      callback: FnPtr,
                      payload: Dynamic|
                      -> Result<(), Box<EvalAltResult>> {
                    let (component, context, generation) = {
                        let guard = active.try_borrow().map_err(|_| {
                            Box::new(component_render_error(
                                "component render stack is already borrowed",
                            ))
                        })?;
                        let render = guard.as_ref().ok_or_else(|| {
                            Box::new(component_render_error(format!(
                                "{name} may run only during formal component render"
                            )))
                        })?;
                        let context = render.contexts.last().cloned().ok_or_else(|| {
                            Box::new(component_render_error(
                                "component render context stack is empty",
                            ))
                        })?;
                        (context.component_path().clone(), context, render.generation)
                    };
                    let delay_ms = u64::try_from(delay_ms).map_err(|_| {
                        Box::new(component_render_error(format!(
                            "{name} delay must be a positive integer"
                        )))
                    })?;
                    let id = crate::TimerId::new(component.clone(), key.to_string())
                        .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                    let payload = UiValue::from_dynamic(payload)
                        .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                    let native_context =
                        crate::invocation::ScriptInvocationContext::capture_retained(&call);
                    let mut callback = ScriptCallback::try_from_fn_ptr(callback, generation)
                        .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                    callback.bind_component_scope_if_unset(
                        &component,
                        context.component_incarnation(),
                        context.event_schemas().clone(),
                    );
                    callback.bind_native_context_if_unset(native_context);
                    let descriptor = crate::TimerDescriptor::new(
                        id.clone(),
                        Duration::from_millis(delay_ms),
                        paused,
                        callback,
                        payload,
                    )
                    .and_then(|descriptor| {
                        if repeat {
                            descriptor.repeating()
                        } else {
                            Ok(descriptor)
                        }
                    })
                    .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                    let mut guard = active.try_borrow_mut().map_err(|_| {
                        Box::new(component_render_error(
                            "component render stack is already borrowed",
                        ))
                    })?;
                    let render = guard.as_mut().ok_or_else(|| {
                        Box::new(component_render_error(format!(
                            "{name} may run only during formal component render"
                        )))
                    })?;
                    if render.timers.insert(id.clone(), descriptor).is_some() {
                        return Err(Box::new(component_render_error(format!(
                            "{name} `{}` is declared more than once in `{}`",
                            id.key(),
                            id.component()
                        ))));
                    }
                    Ok(())
                },
            );
    }
}

fn register_signal_api(engine: &mut Engine, active: &ActiveComponentRenderState) {
    let scalar_active = Rc::clone(active);
    FuncRegistration::new("signal")
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |key: ImmutableString,
                  initial: Dynamic|
                  -> Result<crate::NativeSignal, Box<EvalAltResult>> {
                let key = key.to_string();
                let initial = crate::SignalValue::from_dynamic(initial)
                    .map_err(|error| Box::new(crate::signal::signal_runtime_error(&error)))?;
                declare_signal(&scalar_active, key, initial)
            },
        );

    let optional_active = Rc::clone(active);
    FuncRegistration::new("optional_float_signal")
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |key: ImmutableString| -> Result<crate::NativeSignal, Box<EvalAltResult>> {
                declare_signal(
                    &optional_active,
                    key.to_string(),
                    crate::SignalValue::OptionalFloat(None),
                )
            },
        );

    let parent_active = Rc::clone(active);
    FuncRegistration::new("bind_parent_signal")
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |node: &mut UiNode,
                  context: UiContext,
                  property: ImmutableString,
                  key: ImmutableString|
                  -> Result<UiNode, Box<EvalAltResult>> {
                let property = crate::SignalProperty::parse(property.as_str())
                    .map_err(|error| Box::new(crate::signal::signal_runtime_error(&error)))?;
                if property.signal_kind() != crate::SignalKind::OptionalFloat {
                    return Err(Box::new(crate::signal::signal_runtime_error(
                        &"parent signal binding currently supports optional-float properties",
                    )));
                }
                // An owner rendering in this pass has declared its signals but
                // not committed them yet.
                let pending = parent_active
                    .try_borrow()
                    .ok()
                    .and_then(|guard| {
                        guard
                            .as_ref()
                            .map(|render| render.signals.keys().cloned().collect::<Vec<_>>())
                    })
                    .unwrap_or_default();
                let signal = context
                    .parent_optional_float_signal_ref(key.as_str(), &pending)
                    .map_err(|error| Box::new(crate::signal::signal_runtime_error(&error)))?;
                node.clone()
                    .with_signal_binding(property, signal)
                    .map_err(|error| Box::new(crate::signal::signal_runtime_error(&error)))
            },
        );
}

fn declare_signal(
    active: &ActiveComponentRenderState,
    key: String,
    initial: crate::SignalValue,
) -> Result<crate::NativeSignal, Box<EvalAltResult>> {
    let mut guard = active.try_borrow_mut().map_err(|_| {
        Box::new(crate::signal::signal_runtime_error(
            &"component render stack is already borrowed",
        ))
    })?;
    let render = guard.as_mut().ok_or_else(|| {
        Box::new(crate::signal::signal_runtime_error(
            &"signal may run only during formal component render",
        ))
    })?;
    if render.effect_keys.last().and_then(Option::as_ref).is_none() {
        return Err(Box::new(crate::signal::signal_runtime_error(
            &"signals may be declared only by formal components",
        )));
    }
    let context = render.contexts.last().ok_or_else(|| {
        Box::new(crate::signal::signal_runtime_error(
            &"component render context stack is empty",
        ))
    })?;
    let component = context.component_path().clone();
    let incarnation = context.component_incarnation();
    if render
        .signals
        .keys()
        .any(|id| id.component() == &component && id.key() == key)
    {
        return Err(Box::new(crate::signal::signal_runtime_error(
            &crate::SignalError::Duplicate { component, key },
        )));
    }
    let id = crate::SignalId::new_scoped(component, incarnation, key, initial.kind())
        .map_err(|error| Box::new(crate::signal::signal_runtime_error(&error)))?;
    let signal = crate::NativeSignal::new(id.clone());
    render
        .signals
        .insert(id, crate::signal::SignalDescriptor::new(initial));
    Ok(signal)
}

fn register_element_ref_api(engine: &mut Engine, active: &ActiveComponentRenderState) {
    let plain = Rc::clone(active);
    let namespaced = Rc::clone(active);
    FuncRegistration::new("element_ref")
        .in_global_namespace()
        .register_into_engine(engine, move |key: ImmutableString| {
            declare_element_ref(&plain, key.as_str(), None)
        });
    FuncRegistration::new("element_ref")
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |namespace: ImmutableString, business_key: ImmutableString| {
                declare_element_ref(&namespaced, namespace.as_str(), Some(business_key.as_str()))
            },
        );
}

fn declare_element_ref(
    active: &ActiveComponentRenderState,
    name: &str,
    business_key: Option<&str>,
) -> Result<crate::ElementRef, Box<EvalAltResult>> {
    let error = |message| Box::new(component_render_error(message));
    let mut guard = active
        .try_borrow_mut()
        .map_err(|_| error("component render stack is already borrowed".to_owned()))?;
    let render = guard.as_mut().ok_or_else(|| {
        error("element_ref may run only during formal component render".to_owned())
    })?;
    if render.effect_keys.last().and_then(Option::as_ref).is_none() {
        return Err(error(
            "element refs may be declared only by formal components".to_owned(),
        ));
    }
    let component = render
        .contexts
        .last()
        .ok_or_else(|| error("component render context stack is empty".to_owned()))?
        .component_path()
        .clone();
    let id = match business_key {
        Some(key) => crate::ElementRefId::new_namespaced(component, name, key),
        None => crate::ElementRefId::new(component, name),
    }
    .map_err(|cause| error(cause.to_string()))?;
    if !render.element_refs.insert(id.clone()) {
        return Err(error(format!(
            "element ref `{}` is declared more than once by component `{}`",
            id.key(),
            id.component()
        )));
    }
    Ok(crate::ElementRef::new(id))
}

#[derive(Debug)]
struct DecodedVirtualCollection {
    key: String,
    label: String,
    data: crate::VirtualCollectionData,
    estimated_height: f64,
    item_height: Option<Length>,
    height: Option<f64>,
    max_height: Option<Length>,
    content_padding: [f64; 2],
    overdraw_pixels: f64,
    /// The collection's own render-ahead settings, before the Host policy.
    ahead: RenderAhead,
    bottom_align: bool,
    follow_tail: bool,
    on_follow_change: Option<FnPtr>,
    reveal_key: Option<String>,
    sticky_headers: Arc<BTreeSet<usize>>,
}

impl DecodedVirtualCollection {
    fn into_spec(
        self,
        id: crate::VirtualCollectionId,
        realized: BTreeMap<usize, UiNode>,
    ) -> crate::VirtualCollectionNodeSpec {
        crate::VirtualCollectionNodeSpec {
            id,
            label: self.label,
            data: self.data,
            realized,
            estimated_height: self.estimated_height,
            item_height: self.item_height,
            height: self.height,
            max_height: self.max_height,
            content_padding: self.content_padding,
            overdraw_pixels: self.overdraw_pixels,
            bottom_align: self.bottom_align,
            follow_tail: self.follow_tail,
            on_follow_change: None,
            reveal_key: self.reveal_key,
            sticky_headers: self.sticky_headers,
            inherited_motion_group: None,
            inherited_motion_scope: None,
        }
    }
}

/// A collection's own `overscan_items`, `batch_items` and `retain_items`.
#[derive(Clone, Copy, Debug)]
struct RenderAhead {
    overscan: Option<usize>,
    batch: Option<usize>,
    retain: Option<usize>,
}

impl RenderAhead {
    fn decode(config: &mut Map) -> Result<Self, Box<EvalAltResult>> {
        Ok(Self {
            overscan: collection_optional_count(
                config,
                "overscan_items",
                0,
                crate::MAX_VIRTUAL_OVERSCAN_ITEMS,
            )?,
            batch: collection_optional_count(
                config,
                "batch_items",
                1,
                crate::MAX_VIRTUAL_BATCH_ITEMS,
            )?,
            retain: collection_optional_count(
                config,
                "retain_items",
                0,
                crate::MAX_VIRTUAL_RETAIN_ITEMS,
            )?,
        })
    }
}

fn collection_optional_item_height(config: &mut Map) -> Result<Option<Length>, Box<EvalAltResult>> {
    collection_optional_absolute_length(config, "item_height")
}

fn collection_optional_absolute_length(
    config: &mut Map,
    field: &str,
) -> Result<Option<Length>, Box<EvalAltResult>> {
    config
        .remove(field)
        .filter(|value| !value.is_unit())
        .map(|value| {
            let length = value.try_cast::<Length>().ok_or_else(|| {
                Box::new(component_render_error(format!(
                    "virtual collection {field} must be px(...), rem(...) or theme_length(...)"
                )))
            })?;
            length
                .validate()
                .map_err(|error| Box::new(component_render_error(error.to_string())))?;
            if matches!(
                length,
                Length::Relative(_) | Length::Pixels(0.0) | Length::Rems(0.0)
            ) {
                return Err(Box::new(component_render_error(format!(
                    "virtual collection {field} must be positive and absolute"
                ))));
            }
            Ok(length)
        })
        .transpose()
}

fn collection_sizing(
    config: &mut Map,
) -> Result<(Option<f64>, Option<Length>), Box<EvalAltResult>> {
    let height = collection_optional_number(config, "height")?;
    let max_height = collection_optional_absolute_length(config, "max_height")?;
    let fill_height = collection_optional_bool(config, "fill_height")?.unwrap_or(false);
    if max_height.is_some() && (height.is_some() || fill_height) {
        return Err(Box::new(component_render_error(
            "virtual collection max_height cannot be combined with height or fill_height",
        )));
    }
    let height = match (height, fill_height) {
        (Some(_), true) => {
            return Err(Box::new(component_render_error(
                "virtual collection must specify either `height` or `fill_height`, not both",
            )));
        }
        (None, false) if max_height.is_none() => {
            return Err(Box::new(component_render_error(
                "virtual collection requires `height`, `max_height` or `fill_height: true`",
            )));
        }
        (None, _) => None,
        (Some(height), false) if height.is_finite() && height > 0.0 => Some(height),
        (Some(_), false) => {
            return Err(Box::new(component_render_error(
                "virtual collection `height` must be finite and positive",
            )));
        }
    };
    Ok((height, max_height))
}

fn decode_virtual_collection(
    mut config: Map,
) -> Result<DecodedVirtualCollection, Box<EvalAltResult>> {
    let key = collection_string(&mut config, "key")?;
    let label = collection_optional_string(&mut config, "label")?.unwrap_or_default();
    let estimated_height = collection_positive(&mut config, "estimated_height")?;
    let item_height = collection_optional_item_height(&mut config)?;
    let (height, max_height) = collection_sizing(&mut config)?;
    let content_padding = [
        collection_padding(&mut config, "content_padding_top")?,
        collection_padding(&mut config, "content_padding_bottom")?,
    ];
    let overdraw_pixels = collection_optional_number(&mut config, "overdraw_pixels")?
        .unwrap_or(estimated_height * 2.0);
    if !overdraw_pixels.is_finite() || !(0.0..=10_000.0).contains(&overdraw_pixels) {
        return Err(Box::new(component_render_error(
            "virtual collection overdraw_pixels must be between 0 and 10000",
        )));
    }
    let ahead = RenderAhead::decode(&mut config)?;
    let alignment =
        collection_optional_string(&mut config, "alignment")?.unwrap_or_else(|| "top".to_owned());
    let bottom_align = match alignment.as_str() {
        "top" => false,
        "bottom" => true,
        _ => {
            return Err(Box::new(component_render_error(
                "virtual collection alignment must be `top` or `bottom`",
            )));
        }
    };
    let follow_tail = collection_optional_bool(&mut config, "follow_tail")?.unwrap_or(false);
    let on_follow_change = collection_optional_follow_callback(&mut config)?;
    let data = collection_data(&mut config)?;
    let reveal_key = collection_optional_string(&mut config, "reveal_key")?;
    if reveal_key.as_deref() == Some("") {
        return Err(Box::new(component_render_error(
            "virtual collection `reveal_key` must not be empty",
        )));
    }
    if let Some(reveal_key) = reveal_key.as_deref()
        && !(0..data.len()).any(|index| data.key(index) == Some(reveal_key))
    {
        return Err(Box::new(component_render_error(format!(
            "virtual collection reveal key `{reveal_key}` is not present in its data"
        ))));
    }
    if follow_tail && reveal_key.is_some() {
        return Err(Box::new(component_render_error(
            "virtual collection must not combine `follow_tail` with `reveal_key`",
        )));
    }
    let sticky_headers = collection_optional_indices(&mut config, "sticky_headers")?
        .map_or_else(|| data.sticky_headers(), Arc::new);
    if let Some(index) = sticky_headers.iter().find(|index| **index >= data.len()) {
        return Err(Box::new(component_render_error(format!(
            "virtual collection sticky header index {index} is outside {} items",
            data.len()
        ))));
    }
    if bottom_align && !sticky_headers.is_empty() {
        return Err(Box::new(component_render_error(
            "sticky headers require top-aligned virtual collections",
        )));
    }
    if let Some((unknown, _)) = config.into_iter().next() {
        return Err(Box::new(component_render_error(format!(
            "unknown virtual collection field `{unknown}`"
        ))));
    }
    Ok(DecodedVirtualCollection {
        key,
        label,
        data,
        estimated_height,
        item_height,
        height,
        max_height,
        content_padding,
        overdraw_pixels,
        ahead,
        bottom_align,
        follow_tail,
        on_follow_change,
        reveal_key,
        sticky_headers,
    })
}

/// `ctx.render_node(factory, detail)`: renders a Node factory with the receiving
/// component's `ctx`. Callbacks in the nodes it returns, and in the components it
/// renders directly, belong to the scope that bound the factory.
fn register_node_factory_api(engine: &mut Engine, active: &ActiveComponentRenderState) {
    let active = Rc::clone(active);
    engine.register_fn(
        "render_node",
        move |call: rhai::NativeCallContext<'_>,
              context: &mut UiContext,
              renderer: Dynamic,
              detail: Dynamic|
              -> Result<UiNode, Box<EvalAltResult>> {
            let callback = context.node_factory_callback(renderer)?;
            let binding = callback.factory_scope_binding();
            let pushed = binding.as_ref().is_some_and(|binding| {
                active
                    .try_borrow_mut()
                    .ok()
                    .and_then(|mut guard| {
                        guard.as_mut().map(|render| {
                            render.factory_scopes.push(FactoryScope {
                                receiver: context.callback_component_path().clone(),
                                binding: binding.clone(),
                            });
                        })
                    })
                    .is_some()
            });
            let result = callback.render_node(&call, context.clone(), detail);
            if pushed
                && let Ok(mut guard) = active.try_borrow_mut()
                && let Some(render) = guard.as_mut()
            {
                render.factory_scopes.pop();
            }
            let mut node = result?;
            if let Some(binding) = &binding {
                node.bind_component_scope(
                    &binding.component,
                    binding.incarnation,
                    &binding.events,
                    binding.context.as_ref(),
                );
            }
            Ok(node)
        },
    );
}

fn register_virtual_collection_api(
    engine: &mut Engine,
    active: &ActiveComponentRenderState,
    policy: &Rc<Cell<crate::VirtualCollectionPolicy>>,
) {
    let active = Rc::clone(active);
    let policy = Rc::clone(policy);
    FuncRegistration::new("virtual_collection")
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |call: rhai::NativeCallContext<'_>,
                  config: Map,
                  mut renderer: FnPtr|
                  -> Result<UiNode, Box<EvalAltResult>> {
                let renderer_context = crate::invocation::take_function_environment(&mut renderer);
                validate_virtual_renderer(&renderer)?;
                let mut decoded = decode_virtual_collection(config)?;
                // The collection's own settings, then the Host's, then the built-in values.
                // An overscan in items replaces the collection's own `overdraw_pixels`.
                let policy = policy.get();
                if let Some(items) = policy.overscan_for(decoded.ahead.overscan) {
                    decoded.overdraw_pixels =
                        (usize_to_f64(items) * decoded.estimated_height).min(10_000.0);
                }
                let batch_items = policy.batch_for(decoded.ahead.batch);
                let retain_items = policy.retain_for(decoded.ahead.retain);

                let VirtualCollectionContext {
                    component,
                    context,
                    generation,
                } = virtual_collection_context(&active)?;
                let id = crate::VirtualCollectionId {
                    component: component.clone(),
                    key: decoded.key.clone(),
                };
                let collection_context = context
                    .for_structural_scope(
                        component.child("VirtualCollection", decoded.key.clone()),
                        BTreeMap::new(),
                    )
                    .with_generation(generation);
                let native_context =
                    crate::invocation::ScriptInvocationContext::capture_retained(&call);
                let renderer_context = renderer_context.unwrap_or_else(|| native_context.clone());
                let on_follow_change = decoded
                    .on_follow_change
                    .take()
                    .map(|callback| {
                        let mut callback = ScriptCallback::try_from_fn_ptr(callback, generation)
                            .map_err(|error| Box::new(component_render_error(error.to_string())))?;
                        callback.bind_component_scope_if_unset(
                            context.callback_component_path(),
                            context.callback_component_incarnation(),
                            context.callback_event_schemas().clone(),
                        );
                        callback.bind_native_context_if_unset(native_context.clone());
                        Ok::<_, Box<EvalAltResult>>(callback)
                    })
                    .transpose()?;
                let realized = realize_seeded_virtual_collection(
                    &call,
                    &renderer,
                    &renderer_context,
                    &collection_context,
                    &active,
                    &id,
                    &decoded,
                )?;
                let recipe = VirtualCollectionRecipe {
                    id: id.clone(),
                    data: decoded.data.clone(),
                    renderer,
                    renderer_context,
                    context: collection_context,
                    generation,
                    batch_items,
                    offscreen: Rc::new(RefCell::new(OffscreenItems::new(retain_items))),
                };
                let mut guard = active.try_borrow_mut().map_err(|_| {
                    Box::new(component_render_error(
                        "component render stack is already borrowed",
                    ))
                })?;
                let render = guard.as_mut().ok_or_else(|| {
                    Box::new(component_render_error(
                        "virtual_collection may run only during view render",
                    ))
                })?;
                if render
                    .virtual_collections
                    .insert(id.clone(), recipe)
                    .is_some()
                {
                    return Err(Box::new(component_render_error(format!(
                        "virtual collection `{}` is declared more than once in `{}`",
                        decoded.key, id.component
                    ))));
                }
                let mut spec = decoded.into_spec(id, realized);
                spec.on_follow_change = on_follow_change.map(Box::new);
                Ok(UiNode::virtual_collection(spec))
            },
        );
}

fn collection_optional_follow_callback(
    config: &mut Map,
) -> Result<Option<FnPtr>, Box<EvalAltResult>> {
    config
        .remove("on_follow_change")
        .filter(|value| !value.is_unit())
        .map(|value| {
            value.try_cast::<FnPtr>().ok_or_else(|| {
                Box::new(component_render_error(
                    "virtual collection on_follow_change must be a named callback",
                ))
            })
        })
        .transpose()
}

fn validate_virtual_renderer(renderer: &FnPtr) -> Result<(), Box<EvalAltResult>> {
    if renderer.is_anonymous() {
        return Err(Box::new(component_render_error(
            "virtual collection item renderer must be a named function",
        )));
    }
    for (index, value) in renderer.iter_curry().enumerate() {
        validate_virtual_renderer_curry(value).map_err(|error| {
            Box::new(component_render_error(format!(
                "virtual collection renderer curry {index} is not durable presentation data: {error}"
            )))
        })?;
    }
    Ok(())
}

fn validate_virtual_renderer_curry(value: &Dynamic) -> Result<(), crate::UiValueError> {
    if value.is::<UiNode>() || value.is::<crate::NativeSignal>() || is_bound_node_factory(value) {
        return Ok(());
    }
    if value.is::<Array>() {
        for value in value.clone_cast::<Array>() {
            validate_virtual_renderer_curry(&value)?;
        }
        return Ok(());
    }
    if value.is::<Map>() {
        for value in value.clone_cast::<Map>().values() {
            validate_virtual_renderer_curry(value)?;
        }
        return Ok(());
    }
    UiValue::from_dynamic(value.clone()).map(|_| ())
}

/// A Node factory bound with `ctx.node_factory`: an item renderer may carry one,
/// since it keeps the environment and scope it was bound in, and call it with
/// `ctx.render_node` whenever the collection realizes an item.
fn is_bound_node_factory(value: &Dynamic) -> bool {
    value.is::<FnPtr>()
        && value.clone_cast::<FnPtr>().iter_curry().any(|value| {
            value.is::<ComponentCallbackBinding>()
                && value
                    .clone_cast::<ComponentCallbackBinding>()
                    .is_node_factory
        })
}

/// The context an item renderer runs in: a structural `Item[<key>]` scope under
/// the collection, so components inside an item are named by the item, not by
/// how many items the batch rendered before it.
fn virtual_item_context(
    context: &UiContext,
    id: &crate::VirtualCollectionId,
    key: &str,
) -> UiContext {
    context
        .for_structural_scope(context.component_path().child("Item", key), BTreeMap::new())
        .for_virtual_item(id, key)
}

fn realize_initial_collection(
    call: &rhai::NativeCallContext<'_>,
    renderer: (&FnPtr, &crate::invocation::ScriptInvocationContext),
    context: &UiContext,
    active: &ActiveComponentRenderState,
    id: &crate::VirtualCollectionId,
    data: &crate::VirtualCollectionData,
    indices: &BTreeSet<usize>,
) -> Result<BTreeMap<usize, UiNode>, Box<EvalAltResult>> {
    let (renderer, renderer_context) = renderer;
    let mut realized = BTreeMap::new();
    for index in indices.iter().copied().filter(|index| *index < data.len()) {
        let item = data
            .item(index)
            .map_err(|error| Box::new(component_render_error(error.to_string())))?
            .ok_or_else(|| {
                Box::new(component_render_error(format!(
                    "virtual collection item {index} disappeared"
                )))
            })?;
        let (item_key, mut payload) = collection_payload(&item, index)?;
        add_collection_neighbors(data, index, &mut payload);
        let item_context = virtual_item_context(context, id, &item_key);
        enter_virtual_collection_scope(active, item_context.clone())?;
        let node =
            renderer_context.call_synchronous::<UiNode>(call, renderer, (item_context, payload));
        leave_component_render(active)?;
        realized.insert(index, node?.with_key(item_key));
    }
    Ok(realized)
}

fn realize_seeded_virtual_collection(
    call: &rhai::NativeCallContext<'_>,
    renderer: &FnPtr,
    renderer_context: &crate::invocation::ScriptInvocationContext,
    context: &UiContext,
    active: &ActiveComponentRenderState,
    id: &crate::VirtualCollectionId,
    decoded: &DecodedVirtualCollection,
) -> Result<BTreeMap<usize, UiNode>, Box<EvalAltResult>> {
    let previous_metrics = context
        .runtime()
        .try_borrow()
        .map_err(|_| {
            Box::new(component_render_error(
                "UI state is already borrowed while seeding a virtual collection",
            ))
        })?
        .virtual_requests
        .metrics(id);
    let viewport = decoded.height.unwrap_or_else(|| {
        previous_metrics
            .as_ref()
            .map_or(decoded.estimated_height, |metrics| {
                if metrics.viewport_height > 0.0 {
                    metrics.viewport_height
                } else {
                    decoded.estimated_height
                }
            })
    });
    let count = nonnegative_usize(
        ((viewport + decoded.overdraw_pixels) / decoded.estimated_height).ceil() + 1.0,
    )
    .min(decoded.data.len());
    let indices =
        virtual_collection_seed_indices(active, id, decoded, count, previous_metrics.as_ref())?;
    enter_virtual_collection_scope(active, context.clone())?;
    let realized = realize_initial_collection(
        call,
        (renderer, renderer_context),
        context,
        active,
        id,
        &decoded.data,
        &indices,
    );
    leave_component_render(active)?;
    realized
}

fn virtual_collection_seed_indices(
    active: &ActiveComponentRenderState,
    id: &crate::VirtualCollectionId,
    decoded: &DecodedVirtualCollection,
    count: usize,
    metrics: Option<&crate::VirtualCollectionMetrics>,
) -> Result<BTreeSet<usize>, Box<EvalAltResult>> {
    let mut indices = BTreeSet::new();
    let guard = active.try_borrow().map_err(|_| {
        Box::new(component_render_error(
            "component render stack is already borrowed",
        ))
    })?;
    let reuse = guard.as_ref().and_then(|render| render.reuse.as_ref());
    let previous = reuse.and_then(|reuse| reuse.previous_root.virtual_collection_spec(id));
    let preserves_scroll = previous.is_some_and(|previous| {
        previous.estimated_height.to_bits() == decoded.estimated_height.to_bits()
            && previous.item_height == decoded.item_height
            && previous.overdraw_pixels.to_bits() == decoded.overdraw_pixels.to_bits()
            && previous.bottom_align == decoded.bottom_align
            && same_collection_key_order(&previous.data, &decoded.data)
    });

    if preserves_scroll {
        let overdraw = virtual_overdraw_items(decoded);
        // A new render keeps the items around the last presented viewport, not the batch
        // a scroll rendered ahead: rendering again is what the batch saved. Before a
        // frame has reported what it showed, every realized item stays.
        let around = metrics
            .filter(|metrics| !metrics.visible_range.is_empty())
            .map(|metrics| {
                metrics.visible_range.start.saturating_sub(overdraw)
                    ..metrics.visible_range.end.saturating_add(overdraw)
            });
        if let Some(previous) = previous {
            indices.extend(
                previous
                    .realized
                    .keys()
                    .copied()
                    .filter(|index| around.as_ref().is_none_or(|around| around.contains(index))),
            );
        }
        if let Some(metrics) = metrics {
            extend_virtual_window(
                &mut indices,
                metrics.scroll_item,
                count,
                decoded.data.len(),
                overdraw,
            );
        }
    } else if decoded.reveal_key.is_none() && !decoded.bottom_align && !decoded.follow_tail {
        extend_virtual_window(&mut indices, 0, count, decoded.data.len(), 0);
    }
    drop(guard);

    if let Some(reveal) = decoded.reveal_key.as_deref()
        && let Some(index) =
            (0..decoded.data.len()).find(|index| decoded.data.key(*index) == Some(reveal))
    {
        extend_virtual_window(
            &mut indices,
            index,
            count,
            decoded.data.len(),
            virtual_overdraw_items(decoded),
        );
        if let Some(header) = decoded.sticky_headers.range(..=index).next_back() {
            indices.insert(*header);
        }
    }
    if (decoded.bottom_align || decoded.follow_tail) && !decoded.data.is_empty() {
        let start = decoded.data.len().saturating_sub(count);
        indices.extend(start..decoded.data.len());
    }
    Ok(indices)
}

fn same_collection_key_order(
    current: &crate::VirtualCollectionData,
    next: &crate::VirtualCollectionData,
) -> bool {
    current.len() == next.len()
        && (0..current.len()).all(|index| current.key(index) == next.key(index))
}

/// The indices a realization renders: the requested ones, and when a scroll
/// needs items that are not rendered yet, `batch - 1` more beyond the farthest
/// requested index on each side the new items lie, so the next scroll steps
/// find their items rendered.
fn batched_indices(
    requested: &BTreeSet<usize>,
    previous: &BTreeMap<usize, UiNode>,
    batch: usize,
    len: usize,
) -> BTreeSet<usize> {
    let mut indices = requested.clone();
    let extra = batch.saturating_sub(1);
    let (Some(&first), Some(&last)) = (requested.first(), requested.last()) else {
        return indices;
    };
    if extra == 0 {
        return indices;
    }
    let realized = (previous.keys().next(), previous.keys().next_back());
    let (mut after, mut before) = (false, false);
    for index in requested
        .iter()
        .filter(|index| !previous.contains_key(index))
    {
        match realized {
            (Some(start), Some(end)) => {
                after |= index > end;
                before |= index < start;
            }
            _ => after = true,
        }
    }
    if after {
        let end = last.saturating_add(extra).saturating_add(1).min(len);
        indices.extend(last.saturating_add(1)..end);
    }
    if before {
        indices.extend(first.saturating_sub(extra)..first);
    }
    indices
}

fn virtual_overdraw_items(decoded: &DecodedVirtualCollection) -> usize {
    nonnegative_usize((decoded.overdraw_pixels / decoded.estimated_height).ceil())
}

fn extend_virtual_window(
    indices: &mut BTreeSet<usize>,
    anchor: usize,
    count: usize,
    len: usize,
    leading: usize,
) {
    let start = anchor.saturating_sub(leading).min(len);
    let end = anchor.saturating_add(count).min(len);
    indices.extend(start..end);
}

struct VirtualCollectionContext {
    component: ComponentInstancePath,
    context: UiContext,
    generation: ScriptGeneration,
}

fn enter_virtual_collection_scope(
    active: &ActiveComponentRenderState,
    context: UiContext,
) -> Result<(), Box<EvalAltResult>> {
    let mut guard = active.try_borrow_mut().map_err(|_| {
        Box::new(component_render_error(
            "component render stack is already borrowed",
        ))
    })?;
    let render = guard.as_mut().ok_or_else(|| {
        Box::new(component_render_error(
            "virtual_collection may run only during view render",
        ))
    })?;
    render.stack.push(context.component_path().clone());
    render.contexts.push(context);
    render.effect_keys.push(None);
    Ok(())
}

fn virtual_collection_context(
    active: &ActiveComponentRenderState,
) -> Result<VirtualCollectionContext, Box<EvalAltResult>> {
    let guard = active.try_borrow().map_err(|_| {
        Box::new(component_render_error(
            "component render stack is already borrowed",
        ))
    })?;
    let render = guard.as_ref().ok_or_else(|| {
        Box::new(component_render_error(
            "virtual_collection may run only during view render",
        ))
    })?;
    let context = render.contexts.last().cloned().ok_or_else(|| {
        Box::new(component_render_error(
            "component render context stack is empty",
        ))
    })?;
    Ok(VirtualCollectionContext {
        component: context.component_path().clone(),
        context: context.clone(),
        generation: render.generation,
    })
}

fn collection_string(config: &mut Map, name: &str) -> Result<String, Box<EvalAltResult>> {
    config
        .remove(name)
        .and_then(Dynamic::try_cast::<ImmutableString>)
        .map(|value| value.to_string())
        .ok_or_else(|| {
            Box::new(component_render_error(format!(
                "virtual collection `{name}` must be a string"
            )))
        })
}

fn collection_optional_string(
    config: &mut Map,
    name: &str,
) -> Result<Option<String>, Box<EvalAltResult>> {
    config
        .remove(name)
        .map(|value| {
            value
                .try_cast::<ImmutableString>()
                .map(|value| value.to_string())
                .ok_or_else(|| {
                    Box::new(component_render_error(format!(
                        "virtual collection `{name}` must be a string"
                    )))
                })
        })
        .transpose()
}

fn collection_padding(config: &mut Map, name: &str) -> Result<f64, Box<EvalAltResult>> {
    let value = collection_optional_number(config, name)?.unwrap_or_default();
    if !(0.0..=512.0).contains(&value) {
        return Err(Box::new(component_render_error(format!(
            "virtual collection {name} must be between 0 and 512 logical pixels"
        ))));
    }
    Ok(value)
}

fn collection_optional_number(
    config: &mut Map,
    name: &str,
) -> Result<Option<f64>, Box<EvalAltResult>> {
    config
        .remove(name)
        .map(|value| {
            if value.is::<rhai::FLOAT>() {
                Ok(value.cast::<rhai::FLOAT>())
            } else if value.is::<rhai::INT>() {
                value
                    .cast::<rhai::INT>()
                    .to_string()
                    .parse::<f64>()
                    .map_err(|_| Box::new(component_render_error("invalid collection number")))
            } else {
                Err(Box::new(component_render_error(format!(
                    "virtual collection `{name}` must be a number"
                ))))
            }
        })
        .transpose()
}

/// An optional item count between `min` and `max`.
fn collection_optional_count(
    config: &mut Map,
    name: &str,
    min: usize,
    max: usize,
) -> Result<Option<usize>, Box<EvalAltResult>> {
    config
        .remove(name)
        .map(|value| {
            let count = value
                .try_cast::<rhai::INT>()
                .and_then(|count| usize::try_from(count).ok())
                .filter(|count| (min..=max).contains(count));
            count.ok_or_else(|| {
                Box::new(component_render_error(format!(
                    "virtual collection `{name}` must be an integer from {min} to {max}"
                )))
            })
        })
        .transpose()
}

fn collection_positive(config: &mut Map, name: &str) -> Result<f64, Box<EvalAltResult>> {
    let value = collection_optional_number(config, name)?.ok_or_else(|| {
        Box::new(component_render_error(format!(
            "virtual collection `{name}` is required"
        )))
    })?;
    if value.is_finite() && value > 0.0 {
        Ok(value)
    } else {
        Err(Box::new(component_render_error(format!(
            "virtual collection `{name}` must be finite and positive"
        ))))
    }
}

fn collection_optional_bool(
    config: &mut Map,
    name: &str,
) -> Result<Option<bool>, Box<EvalAltResult>> {
    config
        .remove(name)
        .map(|value| {
            value.try_cast::<bool>().ok_or_else(|| {
                Box::new(component_render_error(format!(
                    "virtual collection `{name}` must be bool"
                )))
            })
        })
        .transpose()
}

fn collection_optional_indices(
    config: &mut Map,
    name: &str,
) -> Result<Option<BTreeSet<usize>>, Box<EvalAltResult>> {
    let Some(value) = config.remove(name) else {
        return Ok(None);
    };
    let values = value.try_cast::<Array>().ok_or_else(|| {
        Box::new(component_render_error(format!(
            "virtual collection `{name}` must be an array of non-negative integers"
        )))
    })?;
    let mut indices = BTreeSet::new();
    for (position, value) in values.into_iter().enumerate() {
        let index = value.try_cast::<rhai::INT>().ok_or_else(|| {
            Box::new(component_render_error(format!(
                "virtual collection `{name}` item {position} must be an integer"
            )))
        })?;
        let index = usize::try_from(index).map_err(|_| {
            Box::new(component_render_error(format!(
                "virtual collection `{name}` item {position} must be non-negative"
            )))
        })?;
        if !indices.insert(index) {
            return Err(Box::new(component_render_error(format!(
                "virtual collection `{name}` contains duplicate index {index}"
            ))));
        }
    }
    Ok(Some(indices))
}

fn collection_data(config: &mut Map) -> Result<crate::VirtualCollectionData, Box<EvalAltResult>> {
    let data = config.remove("data").ok_or_else(|| {
        Box::new(component_render_error(
            "virtual collection `data` is required",
        ))
    })?;
    if data.is::<crate::NativeCollection>() {
        return Ok(crate::VirtualCollectionData::Native(
            data.cast::<crate::NativeCollection>(),
        ));
    }
    let data = data.try_cast::<Array>().ok_or_else(|| {
        Box::new(component_render_error(
            "virtual collection `data` must be an array or NativeCollection",
        ))
    })?;
    let data = data
        .into_iter()
        .map(|value| {
            UiValue::from_dynamic(value)
                .map_err(|error| Box::new(component_render_error(error.to_string())))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut keys = BTreeSet::new();
    for (index, item) in data.iter().enumerate() {
        let (key, _) = collection_payload(item, index)?;
        if !keys.insert(key.clone()) {
            return Err(Box::new(component_render_error(format!(
                "virtual collection data key `{key}` is duplicated"
            ))));
        }
    }
    Ok(crate::VirtualCollectionData::Values(data))
}

fn collection_payload(item: &UiValue, index: usize) -> Result<(String, Map), Box<EvalAltResult>> {
    let UiValue::Map(map) = item else {
        return Err(Box::new(component_render_error(
            "virtual collection data items must be maps with a string `key`",
        )));
    };
    let key = match map.get("key") {
        Some(UiValue::String(key)) if !key.is_empty() => key.clone(),
        _ => {
            return Err(Box::new(component_render_error(
                "virtual collection data item `key` must be a non-empty string",
            )));
        }
    };
    Ok((
        key.clone(),
        Map::from_iter([
            ("key".into(), Dynamic::from(key)),
            (
                "index".into(),
                Dynamic::from_int(rhai::INT::try_from(index).unwrap_or(rhai::INT::MAX)),
            ),
            ("item".into(), item.clone().into_dynamic()),
        ]),
    ))
}

fn add_collection_neighbors(data: &crate::VirtualCollectionData, index: usize, payload: &mut Map) {
    let key = |index: Option<usize>| {
        index
            .and_then(|index| data.key(index))
            .map_or(Dynamic::UNIT, |key| Dynamic::from(key.to_owned()))
    };
    payload.insert("previous_key".into(), key(index.checked_sub(1)));
    payload.insert(
        "next_key".into(),
        key(index.checked_add(1).filter(|index| *index < data.len())),
    );
    payload.insert("first_key".into(), key((!data.is_empty()).then_some(0)));
    payload.insert("last_key".into(), key(data.len().checked_sub(1)));
}

fn nonnegative_usize(value: f64) -> usize {
    value.to_string().parse().unwrap_or(usize::MAX)
}

/// An item count as pixels' factor; counts here are bounded far below `u32::MAX`.
fn usize_to_f64(value: usize) -> f64 {
    f64::from(u32::try_from(value).unwrap_or(u32::MAX))
}

fn component_event_callbacks(
    component: &crate::ComponentDefinition,
    props: &Map,
) -> Vec<(String, FnPtr)> {
    component
        .schema
        .events
        .keys()
        .filter_map(|event| {
            props
                .get(format!("on_{event}").as_str())
                .filter(|value| value.is::<FnPtr>())
                .map(|value| (event.clone(), value.clone_cast::<FnPtr>()))
        })
        .collect()
}

fn bind_component_callback_props(
    props: &mut Map,
    schema: &BTreeMap<String, crate::ObjectField>,
    binding: &ComponentCallbackBinding,
) {
    for (name, field) in schema {
        if schema_contains_callback(&field.schema)
            && let Some(value) = props.get_mut(name.as_str())
        {
            bind_component_callback_value(&field.schema, value, binding);
        }
    }
}

fn schema_contains_callback(schema: &crate::ValueSchema) -> bool {
    match schema {
        crate::ValueSchema::Callback => true,
        crate::ValueSchema::Array { items, .. }
        | crate::ValueSchema::Map { values: items }
        | crate::ValueSchema::Optional { value: items } => schema_contains_callback(items),
        crate::ValueSchema::Object { fields, .. } => fields
            .values()
            .any(|field| schema_contains_callback(&field.schema)),
        crate::ValueSchema::OneOf { variants } => variants.iter().any(schema_contains_callback),
        _ => false,
    }
}

fn bind_component_callback_value(
    schema: &crate::ValueSchema,
    value: &mut Dynamic,
    binding: &ComponentCallbackBinding,
) {
    match schema {
        crate::ValueSchema::Callback if value.is::<FnPtr>() => {
            let mut function = value.clone_cast::<FnPtr>();
            if !function
                .iter_curry()
                .any(Dynamic::is::<ComponentCallbackBinding>)
            {
                function.add_curry(Dynamic::from(binding.clone()));
                *value = Dynamic::from(function);
            }
        }
        crate::ValueSchema::Optional { value: inner } if !value.is_unit() => {
            bind_component_callback_value(inner, value, binding);
        }
        crate::ValueSchema::OneOf { variants } => {
            if let Some(variant) = variants
                .iter()
                .find(|variant| variant.validate(value).is_ok())
            {
                bind_component_callback_value(variant, value, binding);
            }
        }
        crate::ValueSchema::Array { items, .. }
            if schema_contains_callback(items) && value.is::<Array>() =>
        {
            let mut values = value.clone_cast::<Array>();
            for value in &mut values {
                bind_component_callback_value(items, value, binding);
            }
            *value = Dynamic::from_array(values);
        }
        crate::ValueSchema::Map {
            values: item_schema,
        } if schema_contains_callback(item_schema) && value.is::<Map>() => {
            let mut values = value.clone_cast::<Map>();
            for value in values.values_mut() {
                bind_component_callback_value(item_schema, value, binding);
            }
            *value = Dynamic::from_map(values);
        }
        crate::ValueSchema::Object { fields, .. } if value.is::<Map>() => {
            let mut values = value.clone_cast::<Map>();
            for (name, field) in fields {
                if schema_contains_callback(&field.schema)
                    && let Some(value) = values.get_mut(name.as_str())
                {
                    bind_component_callback_value(&field.schema, value, binding);
                }
            }
            *value = Dynamic::from_map(values);
        }
        _ => {}
    }
}

fn bind_component_node_props(
    props: &mut Map,
    schema: &BTreeMap<String, crate::ObjectField>,
    binding: &ComponentCallbackBinding,
) {
    for (name, field) in schema {
        if schema_contains_node(&field.schema)
            && let Some(value) = props.get_mut(name.as_str())
        {
            bind_component_node_value(&field.schema, value, binding);
        }
    }
}

fn schema_contains_node(schema: &crate::ValueSchema) -> bool {
    match schema {
        crate::ValueSchema::Node => true,
        crate::ValueSchema::Array { items, .. }
        | crate::ValueSchema::Map { values: items }
        | crate::ValueSchema::Optional { value: items } => schema_contains_node(items),
        crate::ValueSchema::Object { fields, .. } => fields
            .values()
            .any(|field| schema_contains_node(&field.schema)),
        crate::ValueSchema::OneOf { variants } => variants.iter().any(schema_contains_node),
        _ => false,
    }
}

fn bind_component_node_value(
    schema: &crate::ValueSchema,
    value: &mut Dynamic,
    binding: &ComponentCallbackBinding,
) {
    match schema {
        crate::ValueSchema::Node if value.is::<UiNode>() => {
            let mut node = value.clone_cast::<UiNode>();
            node.bind_component_scope(
                &binding.component,
                binding.incarnation,
                &binding.events,
                binding.context.as_ref(),
            );
            node.activate_component_snapshots();
            *value = Dynamic::from(node);
        }
        crate::ValueSchema::Optional { value: inner } if !value.is_unit() => {
            bind_component_node_value(inner, value, binding);
        }
        crate::ValueSchema::OneOf { variants } => {
            if let Some(variant) = variants
                .iter()
                .find(|variant| variant.validate(value).is_ok())
            {
                bind_component_node_value(variant, value, binding);
            }
        }
        crate::ValueSchema::Array { items, .. }
            if schema_contains_node(items) && value.is::<Array>() =>
        {
            let mut values = value.clone_cast::<Array>();
            for value in &mut values {
                bind_component_node_value(items, value, binding);
            }
            *value = Dynamic::from_array(values);
        }
        crate::ValueSchema::Map {
            values: item_schema,
        } if schema_contains_node(item_schema) && value.is::<Map>() => {
            let mut values = value.clone_cast::<Map>();
            for value in values.values_mut() {
                bind_component_node_value(item_schema, value, binding);
            }
            *value = Dynamic::from_map(values);
        }
        crate::ValueSchema::Object { fields, .. } if value.is::<Map>() => {
            let mut values = value.clone_cast::<Map>();
            for (name, field) in fields {
                if schema_contains_node(&field.schema)
                    && let Some(value) = values.get_mut(name.as_str())
                {
                    bind_component_node_value(&field.schema, value, binding);
                }
            }
            *value = Dynamic::from_map(values);
        }
        _ => {}
    }
}

fn hydrate_replayed_node_value(value: &mut Dynamic) {
    if value.is::<UiNode>() {
        let mut node = value.clone_cast::<UiNode>();
        node.hydrate_component_subtrees();
        *value = Dynamic::from(node);
    } else if value.is::<Array>() {
        let mut values = value.clone_cast::<Array>();
        for value in &mut values {
            hydrate_replayed_node_value(value);
        }
        *value = Dynamic::from_array(values);
    } else if value.is::<Map>() {
        let mut values = value.clone_cast::<Map>();
        for value in values.values_mut() {
            hydrate_replayed_node_value(value);
        }
        *value = Dynamic::from_map(values);
    }
}

fn component_part_styles(props: &Map) -> BTreeMap<String, crate::Style> {
    props
        .get("part_styles")
        .filter(|value| value.is::<Map>())
        .map_or_default(Dynamic::clone_cast::<Map>)
        .into_iter()
        .filter_map(|(name, value)| {
            value
                .is::<crate::Style>()
                .then(|| (name.to_string(), value.cast::<crate::Style>()))
        })
        .collect()
}

fn component_root_style(props: &Map) -> Option<crate::Style> {
    props
        .get("style")
        .filter(|value| value.is::<crate::Style>())
        .map(Dynamic::clone_cast::<crate::Style>)
}

fn register_component_event_callbacks(
    active: &ActiveComponentRenderState,
    component: &ComponentInstancePath,
    caller: &UiContext,
    callbacks: Vec<(String, FnPtr)>,
    native_context: &crate::invocation::ScriptInvocationContext,
) -> Result<(), Box<EvalAltResult>> {
    let mut guard = active.try_borrow_mut().map_err(|_| {
        Box::new(component_render_error(
            "component render stack is already borrowed",
        ))
    })?;
    let active = guard.as_mut().ok_or_else(|| {
        Box::new(component_render_error(
            "formal component rendering may run only inside view",
        ))
    })?;
    for (event, function) in callbacks {
        let mut callback = ScriptCallback::try_from_fn_ptr(function, active.generation)
            .map_err(|error| Box::new(component_render_error(error.to_string())))?;
        callback.bind_component_scope_if_unset(
            caller.component_path(),
            caller.component_incarnation(),
            caller.event_schemas().clone(),
        );
        callback.bind_native_context_if_unset(native_context.clone());
        active
            .event_handlers
            .insert((component.clone(), event), callback);
    }
    Ok(())
}

fn component_render_error(message: impl Into<String>) -> EvalAltResult {
    EvalAltResult::ErrorRuntime(Dynamic::from(message.into()), Position::NONE)
}

#[cfg(feature = "charts")]
fn register_chart_validation_api(engine: &mut Engine) {
    engine.register_fn(
        "chart_validate",
        |spec: Map, data: Dynamic, key_dimension: Dynamic| -> Result<(), Box<EvalAltResult>> {
            let spec = UiValue::from_dynamic(Dynamic::from_map(spec))
                .map_err(|error| Box::new(component_render_error(error.to_string())))?;
            crate::ChartSpec::from_ui_value(&spec)
                .map_err(|error| Box::new(component_render_error(error.to_string())))?;
            let key_dimension = if key_dimension.is_unit() {
                None
            } else if key_dimension.is::<ImmutableString>() {
                Some(key_dimension.cast::<ImmutableString>().to_string())
            } else {
                return Err(Box::new(component_render_error(
                    "chart key_dimension must be a string or null",
                )));
            };
            if data.is::<crate::NativeChartData>() {
                return Ok(());
            }
            if !data.is::<Array>() {
                return Err(Box::new(component_render_error(
                    "chart data must be an array of objects or NativeChartData",
                )));
            }
            let data = UiValue::from_dynamic(Dynamic::from_array(data.cast::<Array>()))
                .map_err(|error| Box::new(component_render_error(error.to_string())))?;
            let UiValue::Array(rows) = data else {
                unreachable!()
            };
            if rows.len() > 10_000 {
                return Err(Box::new(component_render_error(
                    "inline chart data is limited to 10000 rows; use NativeChartData",
                )));
            }
            let rows = rows
                .into_iter()
                .enumerate()
                .map(|(index, row)| match row {
                    UiValue::Map(row) => Ok(row),
                    _ => Err(Box::new(component_render_error(format!(
                        "chart inline row {index} must be an object"
                    )))),
                })
                .collect::<Result<Vec<_>, _>>()?;
            crate::ChartDataset::from_rows(
                "main",
                &rows,
                key_dimension,
                crate::ChartDataLimits::default(),
            )
            .map_err(|error| Box::new(component_render_error(error.to_string())))?;
            Ok(())
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offscreen_items_drop_the_least_recently_released_beyond_capacity() {
        let mut kept = OffscreenItems::new(3);
        for index in 0..5 {
            kept.keep(index, UiNode::text(format!("{index}")));
        }
        assert_eq!(kept.items.keys().copied().collect::<Vec<_>>(), [2, 3, 4]);
        // Releasing 2 again makes it the newest, so 3 goes first.
        kept.keep(2, UiNode::text("2"));
        kept.keep(5, UiNode::text("5"));
        assert_eq!(kept.items.keys().copied().collect::<Vec<_>>(), [2, 4, 5]);
        assert!(kept.take(4).is_some());
        assert!(kept.take(4).is_none());
        assert_eq!(kept.order, [2, 5]);

        let mut none = OffscreenItems::new(0);
        none.keep(0, UiNode::text("0"));
        assert!(none.items.is_empty());
    }

    #[test]
    fn a_batch_extends_toward_the_items_a_scroll_needs() {
        let realized = |range: std::ops::Range<usize>| {
            range
                .map(|index| (index, UiNode::text(format!("{index}"))))
                .collect::<BTreeMap<_, _>>()
        };
        let set = |range: std::ops::Range<usize>| range.collect::<BTreeSet<_>>();
        // Down: rows after the realized ones are needed.
        assert_eq!(
            batched_indices(&set(2..8), &realized(0..6), 4, 100),
            set(2..11)
        );
        // Up: rows before them are needed, clamped at the first row.
        assert_eq!(
            batched_indices(&set(1..6), &realized(2..8), 4, 100),
            set(0..6)
        );
        // Nothing needed, or a batch of one: the request as it is.
        assert_eq!(
            batched_indices(&set(2..6), &realized(0..8), 4, 100),
            set(2..6)
        );
        assert_eq!(
            batched_indices(&set(2..8), &realized(0..6), 1, 100),
            set(2..8)
        );
        // Clamped at the last row.
        assert_eq!(
            batched_indices(&set(96..100), &realized(90..98), 8, 100),
            set(96..100)
        );
        // Nothing realized yet: ahead.
        assert_eq!(
            batched_indices(&set(0..2), &BTreeMap::new(), 3, 100),
            set(0..4)
        );
    }

    fn virtual_config(sticky: &[i64], alignment: &str) -> Map {
        let mut item = Map::new();
        item.insert("key".into(), Dynamic::from("header"));
        let mut config = Map::new();
        config.insert("key".into(), Dynamic::from("sections"));
        config.insert(
            "data".into(),
            Dynamic::from_array(vec![Dynamic::from_map(item)]),
        );
        config.insert("estimated_height".into(), Dynamic::from_float(30.0));
        config.insert("height".into(), Dynamic::from_float(120.0));
        config.insert("alignment".into(), Dynamic::from(alignment.to_owned()));
        config.insert(
            "sticky_headers".into(),
            Dynamic::from_array(sticky.iter().copied().map(Dynamic::from_int).collect()),
        );
        config
    }

    #[test]
    fn collection_item_height_keeps_symbolic_lengths_and_rejects_invalid_units() {
        let mut config = virtual_config(&[], "top");
        let token = Length::token("metrics.table_row").unwrap();
        config.insert("item_height".into(), Dynamic::from(token));
        let decoded = decode_virtual_collection(config.clone()).unwrap();
        assert_eq!(decoded.item_height, Some(token));
        assert_eq!(
            decoded.estimated_height, 30.0,
            "headless realization still has an explicit estimate"
        );
        for invalid in [
            Length::Relative(0.5),
            Length::Pixels(0.0),
            Length::Pixels(f64::NAN),
        ] {
            config.insert("item_height".into(), Dynamic::from(invalid));
            assert!(decode_virtual_collection(config.clone()).is_err());
        }
        config.insert("item_height".into(), Dynamic::from("44"));
        assert!(decode_virtual_collection(config).is_err());
    }

    #[test]
    fn bounded_collection_height_is_symbolic_positive_and_an_exclusive_sizing_mode() {
        let mut config = virtual_config(&[], "top");
        config.remove("height");
        let token = Length::token("metrics.command_row").unwrap();
        config.insert("max_height".into(), Dynamic::from(token));
        let decoded = decode_virtual_collection(config.clone()).unwrap();
        assert_eq!(decoded.max_height, Some(token));
        assert_eq!(decoded.height, None);
        for field in ["height", "fill_height"] {
            let mut conflict = config.clone();
            conflict.insert(
                field.into(),
                if field == "height" {
                    Dynamic::from_int(100)
                } else {
                    Dynamic::from_bool(true)
                },
            );
            assert!(
                decode_virtual_collection(conflict)
                    .unwrap_err()
                    .to_string()
                    .contains("cannot be combined")
            );
        }
        for invalid in [
            Length::Relative(1.0),
            Length::Pixels(0.0),
            Length::Rems(-1.0),
            Length::Pixels(f64::NAN),
        ] {
            config.insert("max_height".into(), Dynamic::from(invalid));
            assert!(decode_virtual_collection(config.clone()).is_err());
        }
    }

    #[test]
    fn sticky_virtual_collection_indices_are_bounded_unique_and_top_aligned() {
        let decoded = decode_virtual_collection(virtual_config(&[0], "top")).unwrap();
        assert_eq!(decoded.sticky_headers.as_ref(), &BTreeSet::from([0]));

        for (sticky, alignment, expected) in [
            (&[1][..], "top", "outside 1 items"),
            (&[0, 0][..], "top", "duplicate index 0"),
            (&[0][..], "bottom", "require top-aligned"),
        ] {
            let error = decode_virtual_collection(virtual_config(sticky, alignment)).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn virtual_collection_content_padding_is_optional_finite_and_bounded() {
        let config = virtual_config(&[], "top");
        assert_eq!(
            decode_virtual_collection(config.clone())
                .unwrap()
                .content_padding,
            [0., 0.]
        );
        let mut padded = config.clone();
        padded.insert("content_padding_top".into(), Dynamic::from_int(18));
        padded.insert("content_padding_bottom".into(), Dynamic::from_float(20.5));
        assert_eq!(
            decode_virtual_collection(padded.clone())
                .unwrap()
                .content_padding,
            [18., 20.5]
        );
        for wrong in [
            Dynamic::from_float(-1.),
            Dynamic::from_float(f64::NAN),
            Dynamic::from_float(f64::INFINITY),
            Dynamic::from_int(513),
            Dynamic::from("24px"),
        ] {
            padded.insert("content_padding_top".into(), wrong);
            assert!(decode_virtual_collection(padded.clone()).is_err());
        }
    }

    #[test]
    fn virtual_collection_reveal_key_is_known_and_has_one_scroll_owner() {
        let mut config = virtual_config(&[], "top");
        config.insert("reveal_key".into(), Dynamic::from("header"));
        let decoded = decode_virtual_collection(config).unwrap();
        assert_eq!(decoded.reveal_key.as_deref(), Some("header"));

        let mut unknown = virtual_config(&[], "top");
        unknown.insert("reveal_key".into(), Dynamic::from("missing"));
        let error = decode_virtual_collection(unknown).unwrap_err();
        assert!(error.to_string().contains("is not present"), "{error}");

        let mut competing = virtual_config(&[], "top");
        competing.insert("reveal_key".into(), Dynamic::from("header"));
        competing.insert("follow_tail".into(), Dynamic::from(true));
        let error = decode_virtual_collection(competing).unwrap_err();
        assert!(error.to_string().contains("must not combine"), "{error}");
    }

    #[test]
    fn script_builds_a_declarative_tree() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    fn view() {
                        column([
                            text("Hello").with_key("greeting"),
                            text("from Rhai")
                        ])
                    }
                "#,
            )
            .expect("script should compile");

        let root = runtime.render(&compiled).expect("view should render");
        assert_eq!(
            root.source().map(|source| source.module.as_str()),
            Some("ui/main.rhai")
        );
        let crate::UiNodeKind::Box { children } = root.kind() else {
            panic!("column must render a box");
        };
        assert_eq!(children.len(), 2);
        assert_eq!(
            children[0].key().map(crate::NodeKey::as_str),
            Some("greeting")
        );
        assert!(children.iter().all(|child| child.source().is_some()));
    }

    #[test]
    fn runtime_emits_official_rhai_language_server_definitions() {
        let runtime = RuntimeEngine::new();
        let definitions = runtime.definition_source();
        assert!(definitions.starts_with("module static;"));
        assert!(definitions.contains("fn box"));
        assert!(definitions.contains("fn timeout"));
        assert!(definitions.contains("fn canvas_fill_path"));
        assert!(definitions.contains("UiNode"));
    }

    #[test]
    fn retained_callbacks_reject_capturing_functions_and_non_data_curry() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(r#"fn view() { text("x").on_click(|| ()) }"#)
            .unwrap();
        let error = runtime.render(&compiled).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("anonymous or capturing functions")
        );

        let mut callback = FnPtr::new("clicked").unwrap();
        callback.add_curry(Dynamic::from(UiNode::text("not durable data")));
        assert!(matches!(
            ScriptCallback::try_from_fn_ptr(callback, ScriptGeneration::initial()),
            Err(ScriptCallbackDefinitionError::InvalidCurry { index: 0, .. })
        ));
    }

    #[test]
    fn node_factory_marker_preserves_curry_and_compares_callback_environments() {
        let captures = Rc::new(RefCell::new(Vec::new()));
        let sink = captures.clone();
        let context = UiContext::new(
            Rc::new(RefCell::new(crate::UiRuntimeState::new())),
            ComponentInstancePath::root("Factory", "root"),
            None,
            crate::ExecutionPhase::Render,
            BTreeMap::new(),
        );
        let mut engine = Engine::new();
        engine.register_fn(
            "capture_factory",
            move |call: rhai::NativeCallContext<'_>, function: FnPtr| {
                let bound = ScriptCallback::bind_node_factory(function, &context, &call);
                // Forwarding through an ordinary callback prop cannot discard
                // the explicit factory marker or its original environment.
                let mut forwarded = Dynamic::from(bound);
                bind_component_callback_value(
                    &crate::ValueSchema::Callback,
                    &mut forwarded,
                    &caller_component_binding(&call, &context),
                );
                let callback = ScriptCallback::try_from_fn_ptr(
                    forwarded.cast::<FnPtr>(),
                    ScriptGeneration::initial(),
                )
                .unwrap();
                sink.borrow_mut().push(callback);
            },
        );
        let source = r#"
            fn make(length, ctx, detail) { length }
            capture_factory(Fn("make").curry("short"));
            capture_factory(Fn("make").curry("short"));
        "#;
        engine.eval::<()>(source).unwrap();
        // Recompiling gives the same function name, owner and curry a new
        // script library, as switching between helper-module factories does.
        engine.eval::<()>(source).unwrap();
        let captures = captures.borrow();
        let first = &captures[0];
        assert!(first.is_node_factory);
        assert_eq!(first.curry, vec![UiValue::String("short".to_owned())]);
        assert_eq!(first.function.iter_curry().count(), 1);
        assert_eq!(first, &captures[1]);
        assert_ne!(first, &captures[2]);

        let mut event_before = first.clone();
        let mut event_after = captures[2].clone();
        event_before.is_node_factory = false;
        event_after.is_node_factory = false;
        assert_ne!(
            event_before, event_after,
            "event equality must also distinguish lexical environments"
        );
    }

    #[test]
    fn replay_hydrates_formal_subtrees_inside_nested_dynamic_node_shapes() {
        let root = ComponentInstancePath::root("View", "main");
        let outer = root.child("Outer", "outer");
        let inner = root.child("Inner", "inner");
        let inner_snapshot = crate::node::ComponentOwnedSnapshot::default();
        let mut current_inner = UiNode::text("current")
            .with_component_root_snapshot(inner.clone(), inner_snapshot.reference());
        current_inner.activate_component_snapshots();
        let outer_snapshot = crate::node::ComponentOwnedSnapshot::default();
        let mut current_outer = UiNode::box_node(vec![
            UiNode::text("outer"),
            UiNode::text("stale-inner")
                .with_component_root_snapshot(inner, inner_snapshot.reference()),
        ])
        .with_component_root_snapshot(outer.clone(), outer_snapshot.reference());
        current_outer.activate_component_snapshots();
        let stale = UiNode::box_node(vec![
            UiNode::text("stale-outer")
                .with_component_root_snapshot(outer, outer_snapshot.reference())
                .with_attribute("presentation", UiValue::Bool(true)),
        ]);
        let mut nested = Map::new();
        nested.insert(
            "object".into(),
            Dynamic::from_map(Map::from_iter([(
                "nodes".into(),
                Dynamic::from_array(vec![Dynamic::from(stale)]),
            )])),
        );
        let mut value = Dynamic::from_map(nested);

        hydrate_replayed_node_value(&mut value);

        let nested = value.cast::<Map>();
        let object = nested["object"].clone_cast::<Map>();
        let nodes = object["nodes"].clone_cast::<Array>();
        let node = nodes[0].clone_cast::<UiNode>();
        let crate::UiNodeKind::Box { children } = node.kind() else {
            panic!("nested node shape must preserve its raw wrapper");
        };
        assert_eq!(
            children[0].attributes().get("presentation"),
            Some(&UiValue::Bool(true))
        );
        let crate::UiNodeKind::Box { children } = children[0].kind() else {
            panic!("outer component must hydrate its owned snapshot");
        };
        assert!(
            matches!(children[1].kind(), crate::UiNodeKind::Text { text } if text == "current")
        );
    }

    #[test]
    fn final_component_api_registers_render_once_and_invokes_by_id() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    define_component(#{
                        metadata: #{
                            id: "components/message", "export": "Message", version: "0.1.0",
                            runtime_api: #{ min_inclusive: 3, max_exclusive: 4 },
                            dependencies: [], capabilities: #{}
                        },
                        schema: #{ props: #{}, state: #{ fields: #{} }, events: #{}, slots: #{}, parts: [] },
                        render: Fn("render_Message")
                    });
                    fn Message(props) { render_component("components/message", props) }
                    fn render_Message(ctx, props) { text("final component api") }
                    fn view() { Message(#{ key: "message" }) }
                "#,
            )
            .unwrap();
        let root = runtime.render(&compiled).unwrap();
        assert!(matches!(
            root.kind(),
            crate::UiNodeKind::Text { text } if text == "final component api"
        ));
        let recipe = runtime.component_invocations().next().unwrap();
        assert_eq!(recipe.render_name(), "render_Message");
    }

    #[test]
    fn self_contained_compile_rejects_dynamic_imports_before_evaluation() {
        let mut runtime = RuntimeEngine::new();
        assert!(matches!(
            runtime.compile_self_contained_named(
                "ui/dynamic_import.rhai",
                "let path = \"components/button\"; import path as button;",
            ),
            Err(RuntimeError::Import(_))
        ));
    }

    #[test]
    fn script_builds_an_error_boundary() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    fn view() {
                        error_boundary(text("content"), text("fallback"))
                    }
                "#,
            )
            .unwrap();
        let root = runtime.render(&compiled).unwrap();
        assert!(matches!(
            root.kind(),
            crate::UiNodeKind::ErrorBoundary { .. }
        ));
    }

    #[test]
    fn lazy_error_boundary_catches_rhai_evaluation_failure() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    fn broken() { throw "boom"; }
                    fn fallback() { text("fallback") }
                    fn view() { error_boundary_lazy(Fn("broken"), Fn("fallback")) }
                "#,
            )
            .unwrap();
        let root = runtime.render(&compiled).unwrap();
        assert!(matches!(root.kind(), crate::UiNodeKind::Text { text } if text == "fallback"));
        assert!(matches!(
            root.attributes().get("boundary_error"),
            Some(crate::UiValue::String(message)) if message.contains("boom")
        ));
    }

    #[test]
    fn script_builds_a_typed_controlled_overlay() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    fn changed(ctx, open) { () }
                    fn view() {
                        overlay(
                            text("trigger"),
                            text("content"),
                            #{
                                id: "account",
                                kind: "popover",
                                placement: "bottom",
                                open: true,
                                gap: 6
                            }
                        ).on_open_change(Fn("changed"))
                    }
                "#,
            )
            .unwrap();
        let root = runtime.render(&compiled).unwrap();
        assert!(matches!(
            root.kind(),
            crate::UiNodeKind::Overlay { spec, .. }
                if spec.id.as_str() == "account"
                    && spec.open
                    && (spec.gap - 6.0).abs() < f64::EPSILON
                    && spec.placement == crate::OverlayPlacement::Bottom
        ));
        assert_eq!(
            root.handler("open_change")
                .unwrap()
                .as_script()
                .unwrap()
                .generation(),
            compiled.generation()
        );
    }

    #[test]
    fn click_handlers_can_carry_typed_semantic_payloads() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    fn changed(ctx, value) { () }
                    fn view() {
                        text("toggle").on_click_value(
                            Fn("changed"), #{ checked: true, source: "pointer" }
                        )
                    }
                "#,
            )
            .unwrap();
        let root = runtime.render(&compiled).unwrap();
        assert_eq!(
            root.event_handlers("click")[0].value(),
            Some(&crate::UiValue::Map(BTreeMap::from([
                ("checked".to_owned(), crate::UiValue::Bool(true)),
                (
                    "source".to_owned(),
                    crate::UiValue::String("pointer".to_owned()),
                ),
            ])))
        );
        assert!(root.handlers().contains_key("click"));
    }

    #[test]
    fn rhai_nodes_retain_ordered_handlers_for_all_event_phases() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    fn first(ctx, event) { event_response().prevent_default() }
                    fn second(ctx, event) { event_response().stop_immediate() }
                    fn capture(ctx, event) { propagate() }
                    fn view() {
                        text("drag")
                            .on_capture("pointer_down", Fn("capture"))
                            .on("pointer_down", Fn("first"))
                            .on("pointer_down", Fn("second"))
                    }
                "#,
            )
            .unwrap();
        let root = runtime.render(&compiled).unwrap();
        let bindings = root.event_handlers("pointer_down");
        assert_eq!(bindings.len(), 3);
        assert_eq!(bindings[0].phase(), crate::EventPhase::Capture);
        assert_eq!(bindings[1].phase(), crate::EventPhase::Target);
        assert_eq!(bindings[2].phase(), crate::EventPhase::Target);
        assert_eq!(bindings[2].handler().as_script().unwrap().name(), "second");
    }

    #[test]
    fn rhai_nodes_attach_only_registered_schema_checked_native_handlers() {
        let mut runtime = RuntimeEngine::new();
        let id = crate::NativeHandlerId::parse("timeline.drag").unwrap();
        runtime
            .register_native_handler(
                crate::NativeHandlerDescriptor::new(
                    id,
                    BTreeMap::from([("pointer_down".to_owned(), crate::ValueSchema::UiValue)]),
                )
                .unwrap(),
                |_, _, _, _| Ok(crate::EventResponse::new().capture_pointer()),
            )
            .unwrap();
        let compiled = runtime
            .compile(
                r#"
                    fn view() {
                        text("drag").on(
                            "pointer_down", native_handler("timeline.drag")
                        )
                    }
                "#,
            )
            .unwrap();
        let root = runtime.render(&compiled).unwrap();
        assert!(matches!(
            root.handler("pointer_down"),
            Some(crate::UiEventHandler::Native(reference))
                if reference.descriptor().id.as_str() == "timeline.drag"
        ));

        let input = runtime
            .compile(
                r#"
                    fn view() {
                        gpui_rhai::TextInputPrimitive(#{
                            key: "native-input", value: "", placeholder: "Edit",
                            disabled: false, read_only: false, typography: "body",
                            on_change: native_handler("timeline.drag")
                        })
                    }
                "#,
            )
            .unwrap();
        assert!(
            runtime.render(&input).is_ok(),
            "native handlers must cross formal component and primitive callback props"
        );

        let missing = runtime
            .compile(
                "fn view() { text(\"x\").on(\"pointer_down\", native_handler(\"app.missing\")) }",
            )
            .unwrap();
        assert!(runtime.render(&missing).is_err());
    }

    #[test]
    fn final_box_and_fragment_atoms_are_distinct_snapshots() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    fn view() {
                        box([text("a"), fragment([text("b"), text("c")])])
                    }
                "#,
            )
            .unwrap();
        let root = runtime.render(&compiled).unwrap();
        let crate::UiNodeKind::Box { children } = root.kind() else {
            panic!("root must be the final Box atom");
        };
        assert!(matches!(
            children[1].kind(),
            crate::UiNodeKind::Fragment { children } if children.len() == 2
        ));
    }

    #[test]
    fn text_accepts_typed_inline_span_runs() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    fn view() {
                        text([
                            span("Hello ").bold(),
                            span("world").color(rgb(0x22cc88)).italic()
                        ])
                    }
                "#,
            )
            .unwrap();
        let root = runtime.render(&compiled).unwrap();
        let crate::UiNodeKind::RichText { text, spans } = root.kind() else {
            panic!("typed spans must produce rich text");
        };
        assert_eq!(text.as_str(), "Hello world");
        assert_eq!(spans.len(), 2);
        assert!(spans[0].is_bold());
        assert!(spans[1].is_italic());
    }

    #[test]
    fn canvas_scene_is_keyed_validated_and_script_constructible() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    fn view() {
                        canvas(canvas_scene([
                            canvas_rect("panel", 0.0, 0.0, 100.0, 40.0, rgb(0x112233)),
                            canvas_circle("dot", 20.0, 20.0, 8.0, rgb(0xffcc00)),
                            canvas_line("axis", 0.0, 39.0, 100.0, 39.0, 1.0, rgb(0xffffff))
                        ]))
                    }
                "#,
            )
            .unwrap();
        let root = runtime.render(&compiled).unwrap();
        assert!(matches!(
            root.kind(),
            crate::UiNodeKind::Canvas { scene } if scene.commands().len() == 3
        ));
    }

    #[test]
    fn inline_svg_atom_is_bounded_and_self_contained() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    fn view() {
                        svg("<svg viewBox='0 0 10 10'><path fill='currentColor' d='M0 0L10 10'/></svg>")
                    }
                "#,
            )
            .unwrap();
        let root = runtime.render(&compiled).unwrap();
        assert!(matches!(
            root.kind(),
            crate::UiNodeKind::Svg { source } if source.as_str().contains("currentColor")
        ));

        let rejected = runtime
            .compile(r#"fn view() { svg("<svg><image href='https://example.com/a.png'/></svg>") }"#)
            .unwrap();
        assert!(runtime.render(&rejected).is_err());
    }

    #[test]
    fn recompilation_invalidates_previous_generation() {
        let mut runtime = RuntimeEngine::new();
        let first = runtime.compile("fn view() { text(\"first\") }").unwrap();
        runtime.render(&first).unwrap();
        let second = runtime.compile("fn view() { text(\"second\") }").unwrap();

        assert!(runtime.is_current(first.generation()));
        assert!(!runtime.is_current(second.generation()));
        runtime.render(&second).unwrap();
        assert!(!runtime.is_current(first.generation()));
        assert!(runtime.is_current(second.generation()));
    }

    #[test]
    fn callbacks_are_rejected_after_reload() {
        let mut runtime = RuntimeEngine::new();
        let first = runtime
            .compile(
                r#"
                    fn view() { text("first") }
                    fn add_suffix(value) { value + "!" }
                "#,
            )
            .unwrap();
        runtime.render(&first).unwrap();
        let callback = runtime.callback(&first, "add_suffix").unwrap();

        let value = runtime
            .invoke_callback(&first, &callback, ("hello",))
            .unwrap();
        assert_eq!(value.into_immutable_string().unwrap(), "hello!");

        let second = runtime.compile("fn view() { text(\"second\") }").unwrap();
        runtime.render(&second).unwrap();
        assert!(matches!(
            runtime.invoke_callback(&second, &callback, ("hello",)),
            Err(RuntimeError::StaleCallback { .. })
        ));
    }

    #[test]
    fn failed_candidate_keeps_last_good_generation_active() {
        let mut runtime = RuntimeEngine::new();
        let active = runtime
            .compile(
                r#"
                    fn view() { text("active") }
                    fn action(value) { value }
                "#,
            )
            .unwrap();
        runtime.render(&active).unwrap();
        let callback = runtime.callback(&active, "action").unwrap();

        let candidate = runtime
            .compile("fn view() { throw \"render failed\"; }")
            .unwrap();
        assert!(runtime.render(&candidate).is_err());
        assert!(runtime.is_current(active.generation()));
        let _ = runtime
            .invoke_callback(&active, &callback, ("still active",))
            .unwrap();
    }

    #[test]
    fn failed_nested_component_records_the_deepest_component_path() {
        let mut runtime = RuntimeEngine::new();
        let compiled = runtime
            .compile(
                r#"
                    define_component(#{
                        metadata: #{ id: "components/broken", "export": "Broken",
                            version: "0.1.3",
                            runtime_api: #{ min_inclusive: 3, max_exclusive: 4 },
                            dependencies: [], capabilities: #{} },
                        schema: #{ props: #{}, state: #{ fields: #{} }, events: #{},
                            slots: #{}, parts: [] },
                        render: Fn("render_Broken")
                    });
                    fn Broken(props) { render_component("components/broken", props) }
                    fn render_Broken(ctx, props) { throw "nested failure"; }
                    fn view() { Broken(#{ key: "inner" }) }
                "#,
            )
            .unwrap();

        assert!(runtime.render(&compiled).is_err());
        assert_eq!(
            runtime
                .last_failed_component()
                .as_ref()
                .map(ToString::to_string),
            Some("/App[root]/Broken[inner]".to_owned())
        );
        assert!(runtime.last_failed_timing().is_some());

        let recovered = runtime
            .compile("fn view() { text(\"recovered\") }")
            .unwrap();
        runtime.render(&recovered).unwrap();
        assert_eq!(runtime.last_failed_component(), None);
        assert_eq!(runtime.last_failed_timing(), None);
    }

    #[test]
    fn execution_timings_cover_compile_and_render() {
        let mut runtime = RuntimeEngine::new();
        runtime.set_slow_threshold(Duration::ZERO);
        let compiled = runtime
            .compile(
                r#"
                    fn view() { text("timed") }
                    fn counted() { let total = 0; for value in 0..100 { total += value; } total }
                "#,
            )
            .unwrap();
        runtime.render(&compiled).unwrap();
        let callback = runtime.callback(&compiled, "counted").unwrap();
        let _ = runtime.invoke_callback(&compiled, &callback, ()).unwrap();
        let timings = runtime.take_timings();
        assert_eq!(timings.len(), 3);
        assert_eq!(timings[0].operation, ExecutionOperation::Compile);
        assert_eq!(timings[1].operation, ExecutionOperation::Render);
        assert_eq!(
            timings[2].operation,
            ExecutionOperation::Callback("counted".to_owned())
        );
        assert_eq!(timings[0].operations, 0);
        assert!(timings[1].operations > 0);
        assert!(timings[2].operations > timings[1].operations);
        assert!(timings.iter().all(|timing| timing.slow && timing.succeeded));
    }

    #[test]
    fn independent_candidates_never_share_callback_authority() {
        let mut runtime = RuntimeEngine::new();
        let first = runtime
            .compile("fn view() { text(\"first\") } fn action() { 1 }")
            .unwrap();
        let callback = runtime.callback(&first, "action").unwrap();
        let second = runtime
            .compile("fn view() { text(\"second\") } fn action() { 2 }")
            .unwrap();
        assert_ne!(first.generation(), second.generation());
        runtime.render(&second).unwrap();
        assert!(matches!(
            runtime.invoke_callback(&second, &callback, ()),
            Err(RuntimeError::StaleCallback { .. })
        ));
    }

    #[test]
    fn callbacks_cannot_cross_runtime_engines() {
        let mut first_engine = RuntimeEngine::new();
        let first = first_engine
            .compile("fn view() { text(\"first\") } fn action() { 1 }")
            .unwrap();
        first_engine.render(&first).unwrap();
        let callback = first_engine.callback(&first, "action").unwrap();

        let mut second_engine = RuntimeEngine::new();
        let second = second_engine
            .compile("fn view() { text(\"second\") } fn action() { 2 }")
            .unwrap();
        second_engine.render(&second).unwrap();
        assert!(matches!(
            second_engine.invoke_callback(&second, &callback, ()),
            Err(RuntimeError::StaleCallback { .. })
        ));
    }

    #[test]
    fn one_program_preparation_shares_identity_across_module_and_entry_compilation() {
        let mut runtime = RuntimeEngine::new();
        let (module, entry) = runtime
            .with_program_preparation(|runtime| {
                Ok::<_, RuntimeError>((
                    runtime.compile_named("module", "fn helper() { 1 }")?,
                    runtime.compile_named("entry", "fn view() { text(\"entry\") }")?,
                ))
            })
            .unwrap();
        assert_eq!(module.generation(), entry.generation());
        let next = runtime.compile("fn view() { text(\"next\") }").unwrap();
        assert_ne!(entry.generation(), next.generation());
    }

    #[test]
    fn unsafe_const_container_assignment_is_rejected_before_evaluation() {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            RuntimeEngine::new()
                .compile("fn view() { const m = #{ x: 1 }; m.x = 2; text(\"done\") }")
        }));
        assert!(matches!(
            result,
            Ok(Err(RuntimeError::InvalidAssignmentTarget(_)))
        ));
    }

    #[test]
    fn default_runtime_rejects_filesystem_imports() {
        let directory = tempfile::tempdir().unwrap();
        let module = directory.path().join("external.rhai");
        std::fs::write(&module, "fn value() { \"external\" }").unwrap();
        let mut runtime = RuntimeEngine::new();
        let source = format!(
            "import {:?} as external; fn view() {{ text(external::value()) }}",
            module.with_extension("").to_string_lossy()
        );
        let compiled = runtime.compile(&source).unwrap();
        assert!(runtime.render(&compiled).is_err());
    }

    #[test]
    fn nested_component_work_consumes_one_shared_operation_budget() {
        let module = r#"
            define_component(#{
                metadata: #{ id: "components/heavy", "export": "Heavy", version: "0.1.1",
                    runtime_api: #{ min_inclusive: 3, max_exclusive: 4 }, dependencies: [], capabilities: #{} },
                schema: #{ props: #{}, state: #{ fields: #{} }, events: #{}, slots: #{}, parts: ["root"] },
                render: Fn("render_Heavy")
            });
            fn Heavy(props) { render_component("components/heavy", props) }
            fn render_Heavy(ctx, props) {
                let n = 0;
                for i in 0..200000 { n += 1; }
                text(`${n}`)
            }
        "#;
        let mut resolver = crate::RestrictedModuleResolver::new();
        resolver.insert("components/heavy", module).unwrap();
        let mut runtime = RuntimeEngine::new();
        runtime.set_module_resolver(resolver);
        let compiled = runtime
            .compile_self_contained_named(
                "budget",
                r#"import "components/heavy" as h;
                    fn view() { column([h::Heavy(#{}), h::Heavy(#{}), h::Heavy(#{}), h::Heavy(#{} )]) }"#,
            )
            .unwrap();
        let result = runtime.render(&compiled);
        assert!(result.is_err(), "nested work must exceed the shared budget");
        assert!(
            runtime
                .take_timings()
                .iter()
                .any(|timing| timing.operations > DEFAULT_SCRIPT_OPERATION_LIMIT)
        );
    }

    #[test]
    fn operation_limit_is_host_configurable() {
        let heavy = r"fn view() { let n = 0; for i in 0..400000 { n += 1; } text(`${n}`) }";
        let mut runtime = RuntimeEngine::new();
        assert_eq!(runtime.operation_limit(), DEFAULT_SCRIPT_OPERATION_LIMIT);
        let compiled = runtime
            .compile_self_contained_named("limit", heavy)
            .unwrap();
        assert!(
            runtime.render(&compiled).is_err(),
            "this finite workload actually exceeds the default budget"
        );
        assert!(runtime.last_failed_timing().unwrap().operations > DEFAULT_SCRIPT_OPERATION_LIMIT);

        runtime.set_operation_limit(10_000);
        let compiled = runtime
            .compile_self_contained_named("limit-low", heavy)
            .unwrap();
        assert!(
            runtime.render(&compiled).is_err(),
            "a lowered budget rejects the same script"
        );

        runtime.set_operation_limit(50_000_000);
        let compiled = runtime
            .compile_self_contained_named("limit-high", heavy)
            .unwrap();
        assert!(
            runtime.render(&compiled).is_ok(),
            "a raised budget admits heavier one-shot work"
        );
    }

    #[test]
    fn a_keyword_used_as_a_name_is_named_in_the_parse_error() {
        let mut runtime = RuntimeEngine::new();
        for (source, expected) in [
            (
                "import \"components/switch\" as switch;\nfn view(ctx) { text(\"\") }",
                "`switch` is a Rhai keyword and cannot name a variable or an import alias",
            ),
            (
                "fn view(ctx) { let loop = 1; text(\"\") }",
                "`loop` is a Rhai keyword and cannot name a variable or an import alias",
            ),
            (
                "fn switch() { 1 }\nfn view(ctx) { text(\"\") }",
                "`switch` is a Rhai keyword and cannot name a function",
            ),
            (
                "fn view(ctx) { let options = #{ switch: 1 }; text(\"\") }",
                "`switch` is a Rhai keyword and cannot be a bare map key; quote it as `\"switch\"`",
            ),
            (
                "fn view(ctx) { let options = #{}; text(`${options.switch}`) }",
                "`switch` is a Rhai keyword and cannot name a property; index it as `[\"switch\"]`",
            ),
        ] {
            let error = runtime
                .compile_named("ui/main.rhai", source)
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains(expected), "{source}: {error}");
        }
        let error = runtime
            .compile_named("ui/main.rhai", "fn view(ctx) { let a = 1 else 2; a }")
            .err()
            .unwrap()
            .to_string();
        assert!(!error.contains("keyword"), "{error}");
    }

    #[test]
    fn host_policies_are_independent_and_reload_candidates_do_not_share_mutable_quota() {
        let mut engine = RuntimeEngine::new();
        assert_eq!(engine.expression_depth_limits(), (64, 64));
        engine.set_operation_limit(2_000_000);
        engine.set_expression_depth_limits(80, 64);
        assert_eq!(engine.engine().max_call_levels(), 64);
        assert_eq!(engine.engine().max_array_size(), RHAI_MAX_ARRAY_SIZE);
        #[cfg(feature = "dev-reload")]
        {
            let mut candidate = engine.candidate_engine();
            assert_eq!(candidate.operation_limit(), 2_000_000);
            assert_eq!(candidate.expression_depth_limits(), (80, 64));
            candidate.set_operation_limit(10);
            candidate.set_expression_depth_limits(20, 10);
            assert_eq!(engine.operation_limit(), 2_000_000);
            assert_eq!(engine.expression_depth_limits(), (80, 64));
        }
        engine.set_operation_limit(0);
        engine.set_expression_depth_limits(0, 0);
        assert_eq!(engine.operation_limit(), 1);
        assert_eq!(engine.expression_depth_limits(), (1, 1));
    }

    #[test]
    fn retained_component_budget_ignores_parent_history_without_resetting_session_total() {
        let module = r#"
            define_component(#{
                metadata: #{ id: "components/probe", "export": "Probe", version: "0.1.1",
                    runtime_api: #{ min_inclusive: 3, max_exclusive: 4 }, dependencies: [], capabilities: #{} },
                schema: #{ props: #{ key: #{ schema: #{ type: "string" }, required: true, sensitive: false } },
                    state: #{ fields: #{ heavy: #{ schema: #{ type: "bool" }, "default": #{ type: "bool", value: false } } } },
                    events: #{}, slots: #{}, parts: ["root"] },
                render: Fn("render_Probe")
            });
            fn Probe(props) { render_component("components/probe", props) }
            fn render_Probe(ctx, props) {
                let n = 0;
                if ctx.get_state("heavy") { for i in 0..100000 { n += 1; } }
                text(`${n}`)
            }
        "#;
        let mut measured = Vec::new();
        for parent_work in [0, 250_000] {
            let mut resolver = crate::RestrictedModuleResolver::new();
            resolver.insert("components/probe", module).unwrap();
            let mut engine = RuntimeEngine::new();
            engine.set_module_resolver(resolver);
            let source = format!(
                r#"import "components/probe" as probe;
                    fn view(ctx) {{
                        let n = 0;
                        for i in 0..{parent_work} {{ n += 1; }}
                        probe::Probe(#{{ key: "probe" }})
                    }}"#
            );
            let compiled = engine
                .compile_self_contained_named("incremental-budget", &source)
                .unwrap();
            let runtime = Rc::new(RefCell::new(crate::UiRuntimeState::new()));
            let mut lifecycle = crate::ScriptLifecycle::new(
                compiled,
                Rc::clone(&runtime),
                ComponentInstancePath::root("App", "budget"),
                None,
                BTreeMap::new(),
                &ComponentStateSchema::default(),
            )
            .unwrap();
            lifecycle.start(&mut engine).unwrap();
            let owner = engine
                .component_invocations()
                .next()
                .unwrap()
                .path()
                .clone();
            let _ = engine.take_timings();
            runtime
                .borrow_mut()
                .set_component_state_from_host(&owner, "heavy", UiValue::Bool(true))
                .unwrap();
            assert!(lifecycle.render_dirty(&mut engine).unwrap());
            let operations = engine
                .take_timings()
                .into_iter()
                .filter(|timing| timing.operation == ExecutionOperation::Render)
                .map(|timing| timing.operations)
                .sum::<u64>();
            assert!(
                operations < DEFAULT_SCRIPT_OPERATION_LIMIT / 2,
                "{operations}"
            );
            measured.push(operations);
        }
        assert_eq!(measured[0], measured[1]);
    }

    #[test]
    fn multiple_dirty_components_share_one_incremental_budget() {
        let module = r#"
            define_component(#{
                metadata: #{ id: "components/probe", "export": "Probe", version: "0.1.1",
                    runtime_api: #{ min_inclusive: 3, max_exclusive: 4 }, dependencies: [], capabilities: #{} },
                schema: #{ props: #{ key: #{ schema: #{ type: "string" }, required: true, sensitive: false } },
                    state: #{ fields: #{ heavy: #{ schema: #{ type: "bool" }, "default": #{ type: "bool", value: false } } } },
                    events: #{}, slots: #{}, parts: ["root"] }, render: Fn("render_Probe") }
            );
            fn Probe(props) { render_component("components/probe", props) }
            fn render_Probe(ctx, props) {
                let n = 0;
                if ctx.get_state("heavy") { for i in 0..200000 { n += 1; } }
                text(`${n}`)
            }
        "#;
        let mut resolver = crate::RestrictedModuleResolver::new();
        resolver.insert("components/probe", module).unwrap();
        let mut engine = RuntimeEngine::new();
        engine.set_module_resolver(resolver);
        let compiled = engine
            .compile_self_contained_named(
                "incremental-aggregate-budget",
                r#"import "components/probe" as probe;
                    fn view(ctx) {
                        column([
                            probe::Probe(#{ key: "first" }),
                            probe::Probe(#{ key: "second" }),
                        ])
                    }"#,
            )
            .unwrap();
        let runtime = Rc::new(RefCell::new(crate::UiRuntimeState::new()));
        let mut lifecycle = crate::ScriptLifecycle::new(
            compiled,
            Rc::clone(&runtime),
            ComponentInstancePath::root("App", "budget"),
            None,
            BTreeMap::new(),
            &ComponentStateSchema::default(),
        )
        .unwrap();
        lifecycle.start(&mut engine).unwrap();
        let owners = engine
            .component_invocations()
            .map(|recipe| recipe.path().clone())
            .collect::<Vec<_>>();
        assert_eq!(owners.len(), 2);
        for owner in owners {
            runtime
                .borrow_mut()
                .set_component_state_from_host(&owner, "heavy", UiValue::Bool(true))
                .unwrap();
        }
        assert!(lifecycle.render_dirty(&mut engine).is_err());
    }

    #[test]
    fn retained_virtual_renderer_budget_ignores_parent_history() {
        let mut measured = Vec::new();
        for parent_work in [0, 250_000] {
            let mut engine = RuntimeEngine::new();
            let source = format!(
                r#"
                    fn render_item(ctx, payload) {{
                        let n = 0;
                        if payload.item.heavy {{ for i in 0..100000 {{ n += 1; }} }}
                        text(`${{n}}`).with_key(payload.key)
                    }}
                    fn view(ctx) {{
                        let n = 0;
                        for i in 0..{parent_work} {{ n += 1; }}
                        let data = [];
                        for index in 0..32 {{
                            data.push(#{{ key: `row-${{index}}`, heavy: index == 31 }});
                        }}
                        virtual_collection(#{{
                            key: "rows", label: "Rows", data: data,
                            estimated_height: 24, height: 24, overdraw_pixels: 0,
                            alignment: "top", follow_tail: false,
                        }}, Fn("render_item"))
                    }}
                "#
            );
            let compiled = engine.compile_named("virtual-budget", &source).unwrap();
            let runtime = Rc::new(RefCell::new(crate::UiRuntimeState::new()));
            let root_path = ComponentInstancePath::root("App", "budget");
            let mut lifecycle = crate::ScriptLifecycle::new(
                compiled,
                Rc::clone(&runtime),
                root_path.clone(),
                None,
                BTreeMap::new(),
                &ComponentStateSchema::default(),
            )
            .unwrap();
            lifecycle.start(&mut engine).unwrap();
            let id = engine
                .virtual_collection_ids_in_scope(&root_path)
                .into_iter()
                .next()
                .unwrap();
            let _ = engine.take_timings();
            runtime.borrow().virtual_requests.request(id, [31]);
            assert!(lifecycle.realize_virtual_requests(&mut engine).unwrap());
            let operations = engine
                .take_timings()
                .into_iter()
                .filter(|timing| {
                    matches!(timing.operation, ExecutionOperation::VirtualCollection(_))
                })
                .map(|timing| timing.operations)
                .sum::<u64>();
            assert!(
                operations < DEFAULT_SCRIPT_OPERATION_LIMIT / 2,
                "{operations}"
            );
            measured.push(operations);
        }
        assert_eq!(measured[0], measured[1]);
    }

    #[test]
    fn retained_virtual_renderer_replays_curried_node_presentation() {
        let mut engine = RuntimeEngine::new();
        let compiled = engine
            .compile_named(
                "virtual-rich-presentation",
                r#"
                    fn render_item(content, ctx, payload) {
                        content[payload.key]
                    }
                    fn view(ctx) {
                        let data = [];
                        let content = #{};
                        for index in 0..32 {
                            let key = `row-${index}`;
                            data.push(#{ key: key });
                            content[key] = text(`Rich ${index}`);
                        }
                        virtual_collection(#{
                            key: "rows", label: "Rows", data: data,
                            estimated_height: 24, height: 24, overdraw_pixels: 0,
                            alignment: "top", follow_tail: false,
                        }, Fn("render_item").curry(content))
                    }
                "#,
            )
            .unwrap();
        let runtime = Rc::new(RefCell::new(crate::UiRuntimeState::new()));
        let root_path = ComponentInstancePath::root("App", "rich");
        let mut lifecycle = crate::ScriptLifecycle::new(
            compiled,
            Rc::clone(&runtime),
            root_path.clone(),
            None,
            BTreeMap::new(),
            &ComponentStateSchema::default(),
        )
        .unwrap();
        lifecycle.start(&mut engine).unwrap();
        let id = engine
            .virtual_collection_ids_in_scope(&root_path)
            .into_iter()
            .next()
            .unwrap();
        runtime.borrow().virtual_requests.request(id, [31]);
        assert!(lifecycle.realize_virtual_requests(&mut engine).unwrap());
        let crate::UiNodeKind::VirtualCollection { spec } = lifecycle.root().unwrap().kind() else {
            unreachable!()
        };
        assert!(matches!(
            spec.realized[&31].kind(),
            crate::UiNodeKind::Text { text } if text == "Rich 31"
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn virtual_row_formal_component_preserves_the_real_callback_owner() {
        let mut engine = RuntimeEngine::new();
        let compiled = engine
            .compile_named(
                "virtual-callback-owner",
                r#"
                    define_component(#{
                        metadata: #{ id: "test/action", "export": "Action", version: "0.1.8",
                            runtime_api: #{ min_inclusive: 3, max_exclusive: 4 },
                            dependencies: [], capabilities: #{} },
                        schema: #{ props: #{
                                key: #{ schema: #{ type: "string" }, required: true, sensitive: false },
                                on_action: #{ schema: #{ type: "callback" }, required: true, sensitive: false },
                            }, state: #{ fields: #{} }, events: #{}, slots: #{}, parts: [] },
                        render: Fn("render_Action")
                    });
                    fn Action(props) { render_component("test/action", props) }
                    fn render_Action(ctx, props) { text("Action").on_click(props.on_action) }
                    fn increment(ctx, payload) { ctx.set_state("count", ctx.get_state("count") + 1); }
                    fn render_item(ctx, payload) {
                        Action(#{ key: payload.key, on_action: Fn("increment") })
                    }
                    fn view(ctx) {
                        let data=[];for index in 0..32 {data.push(#{key:`row-${index}`});}
                        virtual_collection(#{
                            key: "rows", label: "Rows", data: data,
                            estimated_height: 24, height: 24, overdraw_pixels: 0,
                            alignment: "top", follow_tail: false,
                        }, Fn("render_item"))
                    }
                "#,
            )
            .unwrap();
        let runtime = Rc::new(RefCell::new(crate::UiRuntimeState::new()));
        let root_path = ComponentInstancePath::root("App", "virtual-callback");
        let schema = ComponentStateSchema::new(BTreeMap::from([(
            "count".to_owned(),
            crate::StateField::new(
                crate::ValueSchema::Integer {
                    min: None,
                    max: None,
                },
                UiValue::Integer(0),
            ),
        )]))
        .unwrap();
        let mut lifecycle = crate::ScriptLifecycle::new(
            compiled,
            Rc::clone(&runtime),
            root_path.clone(),
            None,
            BTreeMap::new(),
            &schema,
        )
        .unwrap();
        lifecycle.start(&mut engine).unwrap();
        let crate::UiNodeKind::VirtualCollection { spec } = lifecycle.root().unwrap().kind() else {
            unreachable!()
        };
        let crate::UiEventHandler::Script(callback) =
            spec.realized[&0].handlers()["click"][0].handler()
        else {
            panic!("formal row component must retain its callback");
        };
        let _ = lifecycle
            .invoke_callback_transactional(&engine, callback, UiValue::Null)
            .unwrap();
        assert_eq!(
            runtime.borrow().component_state.get(&root_path, "count"),
            Some(&UiValue::Integer(1))
        );
        let id = engine
            .virtual_collection_ids_in_scope(&root_path)
            .into_iter()
            .next()
            .unwrap();
        assert!(
            !lifecycle
                .root()
                .unwrap()
                .virtual_collection_items(&id)
                .unwrap()
                .contains_key(&31)
        );
        runtime.borrow().virtual_requests.request(id.clone(), [31]);
        lifecycle.realize_virtual_requests(&mut engine).unwrap();
        let callback = lifecycle
            .root()
            .unwrap()
            .virtual_collection_items(&id)
            .unwrap()[&31]
            .handler("click")
            .unwrap()
            .as_script()
            .unwrap();
        let _ = lifecycle
            .invoke_callback_transactional(&engine, callback, UiValue::Null)
            .unwrap();
        assert_eq!(
            runtime.borrow().component_state.get(&root_path, "count"),
            Some(&UiValue::Integer(2))
        );
    }

    #[test]
    fn plain_state_defaults_take_their_types_from_the_schema() {
        let mut engine = RuntimeEngine::new();
        let compiled = engine
            .compile(
                r#"
            fn state_schema() { #{ fields: #{
                count: #{ schema: #{ type: "integer" }, "default": 0 },
                ratio: #{ schema: #{ type: "float" }, "default": 1 },
                tags: #{ schema: #{ type: "array", items: #{ type: "string" } }, "default": ["a", "b"] },
                theme: #{ schema: #{ type: "object", fields: #{
                    family: #{ schema: #{ type: "string" }, required: true },
                    scale: #{ schema: #{ type: "float" }, required: true } } },
                    "default": #{ family: "Default", scale: 2 } },
                picked: #{ schema: #{ type: "optional", value: #{ type: "string" } }, "default": () },
                tagged: #{ schema: #{ type: "integer" }, "default": #{ type: "integer", value: 7 } },
            } } }
            fn view(ctx) { text("view") }
        "#,
            )
            .unwrap();
        let schema = engine.root_state_schema(&compiled).unwrap();
        let default = |name: &str| schema.field(name).unwrap().default.clone();
        assert_eq!(default("count"), UiValue::Integer(0));
        assert_eq!(default("ratio"), UiValue::Float(1.0));
        assert_eq!(
            default("tags"),
            UiValue::Array(vec![
                UiValue::String("a".to_owned()),
                UiValue::String("b".to_owned())
            ])
        );
        assert_eq!(
            default("theme"),
            UiValue::Map(BTreeMap::from([
                ("family".to_owned(), UiValue::String("Default".to_owned())),
                ("scale".to_owned(), UiValue::Float(2.0)),
            ]))
        );
        assert_eq!(default("picked"), UiValue::Null);
        assert_eq!(default("tagged"), UiValue::Integer(7));

        let compiled = engine
            .compile(
                r#"
            fn state_schema() { #{ fields: #{ count: #{ schema: #{ type: "integer" }, "default": "zero" } } } }
            fn view(ctx) { text("view") }
        "#,
            )
            .unwrap();
        let error = engine.root_state_schema(&compiled).unwrap_err().to_string();
        assert!(
            error.contains("state_schema.fields.count.default")
                && error.contains("expected integer"),
            "{error}"
        );
    }

    #[test]
    fn a_component_takes_plain_state_defaults() {
        let module = r#"
            define_component(#{
                metadata: #{ id: "components/probe", "export": "Probe", version: "0.1.1",
                    runtime_api: #{ min_inclusive: 3, max_exclusive: 4 }, dependencies: [], capabilities: #{} },
                schema: #{ props: #{ key: #{ schema: #{ type: "string" }, required: true, sensitive: false } },
                    state: #{ fields: #{ widths: #{ schema: #{ type: "map", values: #{ type: "float" } },
                        "default": #{ name: 120, size: 80.5 } } } },
                    events: #{}, slots: #{}, parts: ["root"] },
                render: Fn("render_Probe")
            });
            fn Probe(props) { render_component("components/probe", props) }
            fn render_Probe(ctx, props) { text(`${ctx.get_state("widths").name}`) }
        "#;
        let mut resolver = crate::RestrictedModuleResolver::new();
        resolver.insert("components/probe", module).unwrap();
        let mut engine = RuntimeEngine::new();
        engine.set_module_resolver(resolver);
        let compiled = engine
            .compile_self_contained_named(
                "plain-defaults",
                r#"import "components/probe" as probe;
                    fn view(ctx) { probe::Probe(#{ key: "probe" }) }"#,
            )
            .unwrap();
        let runtime = Rc::new(RefCell::new(crate::UiRuntimeState::new()));
        let mut lifecycle = crate::ScriptLifecycle::new(
            compiled,
            Rc::clone(&runtime),
            ComponentInstancePath::root("App", "plain"),
            None,
            BTreeMap::new(),
            &ComponentStateSchema::default(),
        )
        .unwrap();
        lifecycle.start(&mut engine).unwrap();
        let owner = engine
            .component_invocations()
            .next()
            .unwrap()
            .path()
            .clone();
        assert_eq!(
            runtime.borrow().component_state.get(&owner, "widths"),
            Some(&UiValue::Map(BTreeMap::from([
                ("name".to_owned(), UiValue::Float(120.0)),
                ("size".to_owned(), UiValue::Float(80.5)),
            ])))
        );
    }

    #[test]
    fn invalid_state_default_reports_the_field_and_tagged_encoding() {
        let mut engine = RuntimeEngine::new();
        let compiled = engine.compile(r#"
            fn state_schema() {#{fields:#{current_theme:#{schema:#{type:"map",values:#{type:"ui_value"}},
                "default":#{type:"map",value:#{family:"Default"}}}}}}
            fn view(ctx) {text("view")}
        "#).unwrap();
        let error = engine.root_state_schema(&compiled).unwrap_err().to_string();
        assert!(
            error.contains("state_schema.fields.current_theme.default"),
            "{error}"
        );
        assert!(error.contains("recursively tagged UiValue"), "{error}");
    }

    #[test]
    fn delayed_component_callback_starts_with_a_fresh_operation_budget() {
        let module = r#"
            define_component(#{
                metadata: #{ id: "components/counter", "export": "Counter", version: "0.1.1",
                    runtime_api: #{ min_inclusive: 3, max_exclusive: 4 }, dependencies: [], capabilities: #{} },
                schema: #{ props: #{}, state: #{ fields: #{} }, events: #{}, slots: #{}, parts: ["root"] },
                render: Fn("render_Counter")
            });
            fn Counter(props) { render_component("components/counter", props) }
            fn render_Counter(ctx, props) { text("counter").on_click(Fn("clicked")) }
            fn clicked(ctx, payload) {
                let n = 0;
                for i in 0..100000 { n += 1; }
                n
            }
        "#;
        let mut resolver = crate::RestrictedModuleResolver::new();
        resolver.insert("components/counter", module).unwrap();
        let mut engine = RuntimeEngine::new();
        engine.set_module_resolver(resolver);
        let compiled = engine
            .compile_self_contained_named(
                "callback-budget",
                r#"import "components/counter" as c;
                    fn view(ctx) {
                        let n = 0;
                        for i in 0..250000 { n += 1; }
                        c::Counter(#{} )
                    }"#,
            )
            .unwrap();
        let runtime = Rc::new(RefCell::new(UiRuntimeState::new()));
        let mut lifecycle = crate::ScriptLifecycle::new(
            compiled,
            runtime,
            ComponentInstancePath::root("App", "budget"),
            None,
            BTreeMap::new(),
            &ComponentStateSchema::default(),
        )
        .unwrap();
        let root = lifecycle.start(&mut engine).unwrap();
        let crate::UiEventHandler::Script(callback) = root.handlers()["click"][0].handler() else {
            panic!("component must expose a script click callback");
        };
        let callback = callback.clone();
        assert!(
            lifecycle
                .invoke_callback_transactional(&engine, &callback, UiValue::Null)
                .is_ok()
        );
    }

    #[test]
    fn old_component_handles_cannot_target_a_same_key_remount() {
        let module = r#"
            define_component(#{
                metadata: #{ id: "components/incarnation", "export": "Counter", version: "0.1.1",
                    runtime_api: #{ min_inclusive: 3, max_exclusive: 4 }, dependencies: [], capabilities: #{} },
                schema: #{ props: #{ key: #{ schema: #{ type: "string" }, required: true, sensitive: false } },
                    state: #{ fields: #{ count: #{ schema: #{ type: "integer" }, "default": #{ type: "integer", value: 0 } } } },
                    events: #{}, slots: #{}, parts: ["root"] }, render: Fn("render_Counter")
            });
            fn Counter(props) { render_component("components/incarnation", props) }
            fn increment(ctx, payload) { ctx.set_state("count", ctx.get_state("count") + 1); }
            fn render_Counter(ctx, props) {
                let progress = signal("progress", 0.0);
                text(`${ctx.get_state("count")}`).bind_signal("opacity", progress).on_click(Fn("increment"))
            }
        "#;
        let mut resolver = crate::RestrictedModuleResolver::new();
        resolver.insert("components/incarnation", module).unwrap();
        let mut engine = RuntimeEngine::new();
        engine.set_module_resolver(resolver);
        let compiled = engine
            .compile_self_contained_named(
                "incarnation",
                r#"import "components/incarnation" as c;
                    fn view(ctx) {
                        if ctx.get_state("visible") { c::Counter(#{ key: "same" }) }
                        else { text("hidden") }
                    }"#,
            )
            .unwrap();
        let runtime = Rc::new(RefCell::new(UiRuntimeState::new()));
        let root_path = ComponentInstancePath::root("App", "incarnation");
        let schema = ComponentStateSchema::new(BTreeMap::from([(
            "visible".to_owned(),
            crate::StateField::new(crate::ValueSchema::Bool, UiValue::Bool(true)),
        )]))
        .unwrap();
        let mut lifecycle = crate::ScriptLifecycle::new(
            compiled,
            Rc::clone(&runtime),
            root_path.clone(),
            None,
            BTreeMap::new(),
            &schema,
        )
        .unwrap();
        lifecycle.start(&mut engine).unwrap();
        let component = engine
            .component_invocations()
            .next()
            .unwrap()
            .path()
            .clone();
        let crate::UiEventHandler::Script(old_callback) =
            lifecycle.root().unwrap().handlers()["click"][0].handler()
        else {
            panic!("component must expose its callback");
        };
        let old_callback = old_callback.clone();
        let old_signal = runtime
            .borrow()
            .signals
            .resolve(&component, "progress")
            .unwrap();
        runtime
            .borrow_mut()
            .set_component_state_from_host(&root_path, "visible", UiValue::Bool(false))
            .unwrap();
        lifecycle.render_dirty(&mut engine).unwrap();
        runtime
            .borrow_mut()
            .set_component_state_from_host(&root_path, "visible", UiValue::Bool(true))
            .unwrap();
        lifecycle.render_dirty(&mut engine).unwrap();
        assert!(matches!(
            lifecycle.invoke_callback_transactional(&engine, &old_callback, UiValue::Null),
            Err(crate::LifecycleError::Runtime(
                RuntimeError::StaleComponentCallback { .. }
            ))
        ));
        assert!(matches!(
            runtime
                .borrow_mut()
                .signals
                .write(&old_signal, crate::SignalValue::Float(0.5)),
            Err(crate::SignalError::Stale(_))
        ));
    }
}
