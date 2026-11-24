//! Runtime foundations for building GPUI applications from Rhai source.

#[cfg(all(feature = "gpui-pre", feature = "gpui-fast"))]
compile_error!("features `gpui-pre` and `gpui-fast` are mutually exclusive");
#[cfg(not(any(feature = "gpui-pre", feature = "gpui-fast")))]
compile_error!("enable exactly one GPUI backend feature: `gpui-pre` or `gpui-fast`");
#[cfg(all(feature = "vendor-gpui", not(target_os = "macos")))]
compile_error!("the vendored compositor is currently validated for macOS");
#[cfg(feature = "gpui-fast")]
pub extern crate gpui_fast as gpui;
#[cfg(feature = "gpui-fast")]
pub extern crate gpui_fast_platform as gpui_platform;

mod billing_schedule;
pub mod column_resize;
pub mod component;
pub mod component_styles;
pub mod composition_audit;
mod conflict_radar;
pub mod context;
mod context_capacity;
mod context_partition;
mod cost_waterfall;
pub mod date;
mod delimited_preview;
pub mod dependency;
pub mod devtools;
pub mod diagnostic;
mod diagnostic_document;
mod diff_timeline;
pub mod document;
pub mod document_view;
pub mod drag_drop;
pub mod draggable;
pub mod effect;
pub mod element_ref;
mod element_transform;
mod embedded_ui;
pub mod engine;
mod environment_dependency;
pub mod event;
mod fallback_chain;
mod fan_out;
mod inline_link;
mod inline_prose;
mod judge_bracket;
mod memory_panel;
mod native_shortcut;
mod plan_vs_actual;
mod prompt_template;
mod rate_limit_planner;
mod root_cause_tree;
mod site_domain;
mod trace_waterfall;
pub use element_transform::ElementTransform;
mod focus_ring;
pub mod font;
pub mod geometry;
mod handle_state;
pub mod host_slot;
mod hover_card;
mod inherited_text;
pub mod inline_svg;
mod interaction;
mod intrinsic;
mod key_legend;
mod svg_context;
pub use key_legend::{KeyLegend, KeyLegendError, KeyLegendPlatform};
mod invocation;
pub mod lifecycle;
pub mod locale;
mod markdown;
mod markdown_preparation;
pub mod markdown_view;
mod schedule_capacity;
pub mod system;
pub use markdown_preparation::{
    MarkdownPreparation, MarkdownPreparationCache, MarkdownPreparationKey, PreparedMarkdown,
};
pub use markdown_view::{
    MarkdownViewerPrimitiveHandler, init_markdown_view, markdown_viewer_primitive_descriptor,
};
mod image_element;
pub mod native_collection;
pub mod native_handler;
pub mod node;
pub mod overlay;
mod overlay_element;
mod paint_motion;
mod presentation_backend;
/// Whether the build includes the alternate GPUI composition extensions.
pub const EXTENDED_RENDERING: bool = cfg!(feature = "vendor-gpui");
pub mod pan_zoom;
mod presentation_diagnostic;
pub mod primitive;
pub use presentation_diagnostic::PresentationDiagnostic;
pub mod range_input;
pub mod range_slider;
mod read_dependency;
pub mod reload;
pub mod renderer;
pub mod resizable;
pub mod responsive;
pub mod retained;
mod retained_page;
pub mod rotatable;
pub mod schema;
pub mod script_docs;
mod script_lint;
pub mod script_source;
pub mod scrollbar;
pub mod selection_area;
pub mod signal;
mod slot_runtime;
pub mod sortable;
pub mod source;
pub mod split_resize;
pub mod state;
pub mod store;
pub mod style;
mod style_fill;
pub use style_fill::{
    BackgroundFill, FillBox, GradientError, GradientLayer, GradientStop, LayeredGradient,
};
mod segmented_entry;
mod segmented_motion;
mod table_layout;
pub mod text_anchors;
pub mod text_area;
mod text_edit;
pub mod text_geometry;
pub mod text_input;
pub mod theme;
mod theme_export;
mod theme_source;
pub mod time;
pub mod timer;
pub mod token;
pub mod value;
pub mod virtual_list;
mod virtual_list_element;
pub mod window;

#[cfg(feature = "charts")]
pub mod chart;

pub mod accessibility;
pub mod action;
mod auto_grid;
mod overflow_row;
pub use auto_grid::AutoGridColumns;
pub mod app;
pub mod asset;
pub mod async_runtime;
pub mod automation;
mod backend;
#[cfg(feature = "experimental-backend")]
pub use backend::{ExperimentalCompiledScript, ExperimentalScriptBackend};
mod baseline;
pub mod budget;
pub mod canvas;
pub mod capability;
pub mod clock;
mod collection_projection;
mod island;
pub mod motion;
pub mod number_motion;
#[cfg(any(feature = "offscreen-pre", feature = "offscreen-fast"))]
pub mod offscreen;

#[cfg(feature = "gpui-pre")]
pub use gpui;
#[cfg(feature = "gpui-pre")]
pub use gpui_platform;
pub use retained_page::NavigationStackInfo;
/// The Rhai crate the runtime is built on, for `RuntimeEngine::engine` and
/// `ScriptViewExtension::configure_rhai_engine`.
pub use rhai;

pub use embedded_ui::EmbeddedUi;

/// The crate's `ui/` directory as a [`ScriptView`], so a Host writes one
/// mount for every build: a debug build reads the files (with hot reload
/// under the `dev-reload` feature, and `GPUI_RHAI_UI=<dir>` reads another
/// tree); a release build reads the copy that `gpui-rhai-build` embedded from
/// the crate's `build.rs`.
#[macro_export]
macro_rules! script_view {
    () => {{
        #[cfg(debug_assertions)]
        let view = $crate::ScriptView::files(concat!(env!("CARGO_MANIFEST_DIR"), "/ui"))
            .ui_override_env("GPUI_RHAI_UI");
        #[cfg(not(debug_assertions))]
        let view = {
            static UI: $crate::EmbeddedUi =
                $crate::EmbeddedUi::new(include!(concat!(env!("OUT_DIR"), "/gpui_rhai_ui.rs")));
            $crate::ScriptView::embedded(&UI)
        };
        view
    }};
}

pub use accessibility::{
    AccessibilityError, AccessibilityNode, AccessibilityTree, CommittedSemanticFrame,
};
pub use action::{
    ActionError, ActionId, ActionInvocation, ActionRegistry, ActionShortcut, DispatchScriptAction,
    KeyBindingSpec, KeyChord,
};
pub use app::{
    FocusIndicators, NavigateBack, PreparedScriptView, ScriptApplication, ScriptErrorDomain,
    ScriptErrorReport, ScriptView, ScriptViewConfig, ScriptViewError, ScriptViewExtension,
    ScriptViewFrameDigest, ScriptViewHandle, ScriptViewHost, ScriptViewPerformanceSnapshot,
    ScriptViewRenderStatistics, ScriptViewState, ThemeHandle, install,
};
pub use asset::{
    AssetData, AssetError, AssetId, AssetProvider, AssetRegistry, DirectoryAssetProvider,
    ImageDecodeHandle, ImageHandle, InMemoryAssetProvider, SvgCacheStats,
};
pub use async_runtime::{
    AsyncDelivery, AsyncRuntimeError, AsyncScope, SubscriptionCloseReason,
    SubscriptionDeliveryPolicy, SubscriptionEmitter, SubscriptionHandle, SubscriptionOptions,
    SubscriptionRegistration, SubscriptionRegistry, TaskCancellation, TaskHandle, TaskRegistry,
};
pub use automation::{
    AutomationBounds, AutomationCommand, AutomationDispatchReport, AutomationError,
    AutomationFailure, AutomationLocator, AutomationNode, AutomationRequest, AutomationResponse,
    AutomationResult, AutomationSnapshot, handle_automation_json_line, run_automation_json_lines,
};
pub use budget::{RuntimeBudgetError, RuntimeBudgets};
pub use canvas::{
    CanvasClipRect, CanvasCommand, CanvasError, CanvasFill, CanvasLineCap, CanvasLineJoin,
    CanvasPathSample, CanvasPathSegment, CanvasPeakRoute, CanvasScene, CanvasStrokeDash,
    CanvasStrokeStyle, CanvasTransform, PaintColor,
};
pub use capability::{
    AppManifest, AsyncCapabilityHandler, CapabilityDescriptor, CapabilityError, CapabilityHandler,
    CapabilityId, CapabilityMethod, CapabilityRegistry, InvocationContext, InvocationOrigin,
    SubscriptionCapabilityHandler, SubscriptionWork, TaskWork,
};
#[cfg(feature = "charts")]
pub use chart::*;
pub use clock::{ManualRuntimeClock, RuntimeClock, RuntimeClockSource};
pub use column_resize::{ColumnResizePrimitiveHandler, column_resize_primitive_descriptor};
pub use component::{
    ComponentDefinition, ComponentError, ComponentExportCollector, ComponentExportError,
    ComponentHeaderError, ComponentInvocation, ComponentMetadata, ComponentPropConversionError,
    ComponentPropValue, ComponentProps, ComponentRegistry, ComponentRegistryError, ComponentSchema,
    EventSchema, RuntimeApiRange, SlotSchema, parse_component_header,
};
pub use component_styles::{ComponentStyleError, ComponentStyleSheet, load_component_styles};
pub use composition_audit::{
    AuditContrastEvidence, AuditFinding, AuditRule, AuditRules, Profile, STATIC_RULES,
    load_profile_source,
};
pub use context::{
    ComponentIncarnation, ExecutionPhase, PendingEvent, SemanticDispatchOwner, UiContext,
    UiContextError, UiMutationBatch, UiRuntimeState, UiStateSnapshot, UiTransactionError,
};
pub use date::{CalendarClock, CalendarClockSource, DateError, GregorianDate, Weekday};
pub use dependency::{
    DependencyError, ModuleCompileCache, ModuleDependencyGraph, ModuleRefreshReport,
    extract_imports,
};
#[cfg(feature = "dev-reload")]
pub use dependency::{FileChangeBatch, FileWatcher, WatcherError};
pub use devtools::{
    InspectorComponent, InspectorEffect, InspectorElementRef, InspectorMotion, InspectorNode,
    InspectorSignal, InspectorSnapshot, InspectorTimeline, InspectorTimer, RuntimeTrace,
    RuntimeTraceKind, TraceBuffer,
};
pub use diagnostic::{
    Diagnostic, DiagnosticCode, DiagnosticContext, DiagnosticContextError, DiagnosticErrorKind,
    DiagnosticExecutionTiming, DiagnosticFrame, DiagnosticOperationBudget, DiagnosticSeverity,
    DiagnosticStateSnapshot,
};
pub use document::{
    DiffAlignedRow, DiffDisplayRow, DiffRowKind, DiffViewMode, DiffWhitespace, DocumentDescriptor,
    DocumentError, DocumentLimits, DocumentLine, DocumentRuntimeConfig, DocumentSource,
    DocumentWrap, MarkdownPreparationStats, NativeTextDocument, NativeTextDocumentRegistry,
    PreparedDiff, PreparedDocument, SyntaxRegistry, SyntaxSpan, SyntaxTokenKind, prepare_diff,
    prepare_diff_with_limits, prepare_document, prepare_document_with_limits,
};
pub use document_view::{
    CodeViewerPrimitiveHandler, DiffSide, DiffViewerPrimitiveHandler, RevealDocumentLine,
    code_viewer_primitive_descriptor, diff_viewer_primitive_descriptor, init_document_view,
};
pub use drag_drop::{
    DragSourcePrimitiveHandler, DropZonePrimitiveHandler, DroppedFiles,
    drag_source_primitive_descriptor, drop_zone_primitive_descriptor,
};
pub use draggable::{DraggablePrimitiveHandler, draggable_primitive_descriptor};
pub use effect::{EffectDescriptor, EffectError, EffectId, EffectRegistry};
pub use element_ref::{ElementRef, ElementRefError, ElementRefId, ElementRefRegistry};
pub use engine::{
    CompiledUi, ComponentInvocationRecipe, DEFAULT_SCRIPT_OPERATION_LIMIT, ExecutionOperation,
    ExecutionTiming, OPERATION_SEMANTICS_VERSION, RuntimeEngine, RuntimeError, ScriptCallback,
    ScriptCallbackDefinitionError, ScriptGeneration,
};
pub use event::{
    EventDispatchReport, EventModifiers, EventPhase, EventPropagation, EventResponse, EventRouter,
    HostCallback, LogicalPoint, PointerCaptureDirective, PointerCaptureRegistry, PointerEventData,
    PropagationControl, UiEvent, UiEventBinding, UiEventHandler, WheelEventData,
};
pub use font::{FontError, FontSource, validate_font_sources};
pub use geometry::{
    Affine2D, ElementGeometry, GeometryBounds, GeometryError, GeometryRegistry, PresentedGeometry,
};
pub use host_slot::{HostSlotError, HostSlotRegistry};
pub use inline_svg::{InlineSvg, InlineSvgError};
pub use lifecycle::{LifecycleError, LifecycleState, ScriptLifecycle};
pub use locale::{
    CalendarMetadata, CalendarNames, DatePatterns, DateStyle, LocaleBundle, LocaleError,
    LocaleManager, NumberFormatOptions, NumberMetadata, TextDirection, format_date_with_metadata,
    format_integer_with_metadata, format_number_with_metadata, load_locale_source,
    parse_number_with_metadata,
};
pub use motion::{
    MotionEasing, MotionError, MotionFrame, MotionHandle, MotionInertia, MotionIntent, MotionKey,
    MotionKeyframe, MotionKeyframes, MotionPlaybackState, MotionPreference, MotionProgressBinding,
    MotionProgressDriver, MotionProperty, MotionQuality, MotionResourceUsage, MotionRuntime,
    MotionSignalTrigger, MotionSnapshot, MotionSource, MotionSpring, MotionTimeline,
    MotionTimelineEvent, MotionTimelineEventKind, MotionTimelineSnapshot, MotionTimelineStep,
    MotionTrack, MotionTransition,
};
pub use native_collection::{
    NativeCollection, NativeCollectionError, NativeCollectionRegistry, VirtualCollectionData,
};
pub use native_handler::{
    NativeEvent, NativeHandlerDescriptor, NativeHandlerError, NativeHandlerId, NativeHandlerRef,
    NativeHandlerRegistry,
};
pub use node::{
    ImageFallbackError, ImageSourceSpec, LayerNodeSpec, LayerPlacement, LeadingFloatError, NodeKey,
    OverlayDismissPolicy, OverlayInitialFocus, OverlayNodeSpec, OverlayWidthPolicy, SourceLocation,
    Span, TextExclusionError, TooltipDelays, UiNode, UiNodeKind, UiNodeKindTag,
};
pub use overlay::{
    DismissReport, FocusToken, OpenOverlay, OverlayAlign, OverlayBounds, OverlayError, OverlayId,
    OverlayKind, OverlayLookupError, OverlayManager, OverlayPlacement, OverlaySpec,
    PlacementResult, TooltipScheduler, TooltipTransition,
};
pub use paint_motion::LayoutSizeAxis;
pub use pan_zoom::{PanZoomPrimitiveHandler, pan_zoom_primitive_descriptor};
pub use primitive::{
    EffectPrimitiveDescriptor, PrimitiveAccessibilityProjection, PrimitiveContext,
    PrimitiveDescriptor, PrimitiveError, PrimitiveHandler, PrimitiveId, PrimitiveInstance,
    PrimitiveInstanceId, PrimitiveNode, PrimitivePlatform, PrimitiveProps, PrimitiveRegistry,
    PrimitiveResourceError, PrimitiveResourceHandle, PrimitiveResourceScope,
    PrimitiveSemanticProposal, PrimitiveTheme, PrimitiveValue,
};
pub use range_input::{RangeInputPrimitiveHandler, range_input_primitive_descriptor};
pub use range_slider::{RangeSliderPrimitiveHandler, range_slider_primitive_descriptor};
pub use reload::{LiveScript, ReloadOutcome};
pub use renderer::{
    ColorResolver, GpuiNodeRenderer, LiteralColorResolver, NodeEventDispatcher, StaticUiView,
    StaticUiViewError,
};
pub use resizable::{ResizablePrimitiveHandler, resizable_primitive_descriptor};
pub use responsive::{ResponsiveError, ResponsiveRuntime, ViewportBreakpoints, ViewportClass};
pub use retained::{
    NodeId, ReconcileError, ReconcileMetrics, ReconcileReport, RetainedChildLink, RetainedNode,
    RetainedUiTree,
};
pub use rotatable::{RotatablePrimitiveHandler, rotatable_primitive_descriptor};
pub use schema::{
    ObjectField, SchemaDefinitionError, SchemaIssue, SchemaValidationError, ValueSchema,
};
pub use script_lint::{
    HostFunction, HostFunctionError, KnownCallDiagnostic, KnownCallLintError, LiteralArguments,
    ShadowedBuiltin,
};
pub use script_source::{
    EmbeddedScriptSource, FileScriptSource, ScriptAsset, ScriptSource, ScriptSourceError,
};
pub use scrollbar::{
    SCROLLBAR_TRACK_WIDTH, ScrollbarContext, ScrollbarSource, ScrollbarSourceHandle, ScrollbarSpec,
    ScrollbarVisibility,
};
pub use selection_area::{SelectionAreaPrimitiveHandler, selection_area_primitive_descriptor};
pub use signal::{
    NativeSignal, SignalError, SignalId, SignalKind, SignalProperty, SignalRegistry,
    SignalSnapshot, SignalValue, SignalWriter,
};
pub use sortable::{SortablePrimitiveHandler, sortable_primitive_descriptor};
pub use source::{ModuleId, ModuleIdError, RestrictedModuleResolver};
pub use split_resize::{SplitResizePrimitiveHandler, split_resize_primitive_descriptor};
pub use state::{
    ComponentInstancePath, ComponentStateSchema, RenderStateTransaction, StateError, StateField,
    StateInstanceSnapshot, StateReconcileReport, StateStore, StateValueSnapshot,
};
pub use store::{StoreError, StoreId, StoreReadSession, StoreRegistry, StoreScope, StoreSnapshot};
pub use style::{
    Align, AutoLength, BorderLineStyle, BottomFade, ColorParseError, ColorValue, CornerLengths,
    CursorKind, DisplayMode, EdgeFadeAxis, EdgeLengths, FlexDirection, FlexWrapMode, FocusRingSpec,
    FontSlant, GlyphSweep, HitTestBehavior, InteractionState, Justify, LayoutEdgeLengths,
    LayoutLength, Length, LengthError, LetterSpacing, LinearGradientSpec, OverflowMode,
    OverflowPriority, PaintRevealX, PositionMode, PseudoState, Rgba8, ShadowSpec, SignedLength,
    Style, StyleProperties, StyleValueError, TextAlignMode, WhiteSpaceMode,
};
pub use text_area::{TextAreaPrimitiveHandler, init_text_area, text_area_primitive_descriptor};
pub use text_input::{
    TextBuffer, TextInputPrimitiveHandler, init_text_input, text_input_primitive_descriptor,
};
pub use theme::{
    ResolvedTheme, ResolvedTypography, SCALE_ENVIRONMENT, SCALE_STEPS, SystemAppearance,
    ThemeError, ThemeFamily, ThemeLength, ThemeManager, ThemeMode, ThemeMotion,
    ThemeMotionOverrides, ThemeMotionSpring, ThemePreference, ThemeSelection, ThemeSnapshot,
    ThemeTokenOverrides, ThemeTokenValue, ThemeTokens, ThemeTypography, ThemeTypographyOverrides,
    ThemeVariant, ThemeVariantInfo, TokenLayer, TypographyRole, TypographyToken, contrast_ratio,
    load_theme_source, load_theme_with_layers, load_token_base,
};
pub use theme_export::export_theme_source;
pub use theme_source::EnvTableSource;
pub use time::{
    TimeError, TimeMetadata, TimeParts, TimeRange, TimeZone, WallClock, WallClockSource,
};
pub use timer::{TimerDescriptor, TimerError, TimerId, TimerRegistry, TimerSnapshot};
pub use token::{
    EnvTable, Environment, EnvironmentDeclaration, EnvironmentDeclarations, LengthToken, Symbol,
    TokenError, Variable,
};
pub use value::{
    OpaqueHandle, UiValue, UiValueError, UiValuePath, UiValuePathError, UiValuePathSegment,
};
pub use virtual_list::{
    DEFAULT_VIRTUAL_BATCH_ITEMS, DEFAULT_VIRTUAL_RETAIN_ITEMS, MAX_VIRTUAL_BATCH_ITEMS,
    MAX_VIRTUAL_OVERSCAN_ITEMS, MAX_VIRTUAL_RETAIN_ITEMS, VariableListSpec, VariableListState,
    VariableListWindow, VirtualCollectionFollowStatus, VirtualCollectionId,
    VirtualCollectionMetrics, VirtualCollectionNodeSpec, VirtualCollectionPolicy,
    VirtualCollectionScrollHandle, VirtualListError, VirtualRequestRegistry,
};
pub use window::{
    QueuedWindowCommand, ScriptWindowSpec, WindowCommand, WindowCommandError, WindowCommandPolicy,
    WindowCommandRegistry,
};

/// The runtime API generation understood by component source. Generation 3
/// adds component token and environment declarations.
pub const RUNTIME_API_VERSION: u32 = 3;
