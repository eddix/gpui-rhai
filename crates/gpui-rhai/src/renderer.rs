#[cfg(not(feature = "vendor-gpui"))]
use crate::presentation_backend::PublicWindowExt as _;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use gpui::{
    AlignSelf as GpuiAlignSelf, AnyElement, App, Background, Bounds, BoxShadow, ClickEvent,
    ContentMask, Context, CursorStyle, Div, Element, ElementId, FocusHandle, FontFallbacks,
    FontFeatures, FontStyle, FontWeight, GlobalElementId, HighlightStyle, InspectorElementId,
    InteractiveElement, IntoElement, LayoutId, Modifiers, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, ScrollEvent, ScrollHandle,
    SharedString, Stateful, StatefulInteractiveElement, Styled, StyledText, TextAlign, Window,
    auto, div, linear_color_stop, linear_gradient, point, px, relative, rems, rgba,
};

use crate::inline_prose::{InlineProjection, InlineProse, InlineSource, InlineTarget};
use crate::motion::NativeProgressScope;
use crate::overlay_element::{ScriptLayerElement, ScriptOverlayElement, WindowOverlayCoordinator};
use crate::slot_runtime::NodeSlotRuntime;
use crate::virtual_list_element::VirtualListEntityElement;
use crate::{
    Align, AssetRegistry, ColorValue, CursorKind, DisplayMode, EventPropagation, EventResponse,
    FlexDirection, FlexWrapMode, FontSlant, HitTestBehavior, ImageSourceSpec, InteractionState,
    Justify, LayoutLength, Length, MotionKey, MotionProperty, NodeId, OverflowMode,
    OverlayNodeSpec, PositionMode, PrimitiveRegistry, PseudoState, RetainedUiTree, Rgba8,
    ScriptCallback, SignedLength, Style, StyleProperties, TextAlignMode, TextDirection,
    UiEventHandler, UiNode, UiNodeKind, UiValue, WhiteSpaceMode,
};

/// A script callback for one UI event: the callback, the event name, the
/// payload and the target's bounds.
type DispatchFn = dyn Fn(
    ScriptCallback,
    &str,
    UiValue,
    Option<crate::GeometryBounds>,
    &mut Window,
    &mut App,
) -> EventResponse;
type NativeDispatchFn = dyn Fn(
    crate::NativeHandlerRef,
    String,
    UiValue,
    Option<crate::GeometryBounds>,
    &mut Window,
    &mut App,
) -> EventResponse;
type SignalWriteFn = dyn Fn(
    Vec<(crate::NativeSignal, crate::SignalValue)>,
    &mut App,
) -> Result<bool, crate::SignalError>;
type SignalReadFn =
    dyn Fn(&crate::NativeSignal, &App) -> Result<crate::SignalValue, crate::SignalError>;
type ElementGeometryFn = dyn Fn(&crate::ElementRef, &App) -> Option<crate::PresentedGeometry>;
type CanvasGeometryFn =
    dyn Fn(&crate::ElementRef, &App) -> Option<crate::geometry::CanvasDrawableGeometry>;
type CanvasLocalPointFn = dyn Fn(&crate::ElementRef, (f64, f64), &App) -> Option<(f64, f64)>;
type ElementHitboxFn = dyn Fn(&crate::ElementRef, &App) -> Option<gpui::HitboxId>;
type ScriptOwnerCheck = dyn Fn(&ScriptCallback, &App) -> bool;
type RepeatClickFn =
    dyn Fn(&crate::interaction::InteractionOwner, &App) -> Option<RepeatClickRoute>;

pub(crate) struct RepeatClickRoute {
    pub(crate) bindings: Vec<crate::UiEventBinding>,
    pub(crate) payload: UiValue,
}

#[derive(Clone)]
struct RepeatClickBinding {
    notify: gpui::EntityId,
    read: Rc<RepeatClickFn>,
}
pub(crate) type PaintMotionFn = dyn Fn(
    &str,
    NodeId,
    &mut crate::presentation_backend::ComputedPaint,
    crate::paint_motion::PaintTransition,
    Instant,
    &mut Window,
);
#[cfg(not(feature = "vendor-gpui"))]
pub(crate) type PaintTextSampleFn =
    dyn Fn(&str, gpui::Hsla, Instant) -> Option<crate::paint_motion::TextPaintSample>;
pub(crate) type LayoutSizeMotionFn = dyn Fn(
    &str,
    NodeId,
    Option<f64>,
    crate::paint_motion::LayoutSizeTransition<'_>,
    Instant,
    &Window,
) -> Option<(f64, f64)>;
pub(crate) type NativeProgressFn =
    dyn Fn(&NativeProgressScope, u8, Option<crate::motion::NativeProgressRequest>, &Window) -> f64;

#[derive(Clone)]
pub(crate) struct NativeNodeMotion {
    scope: NativeProgressScope,
    sample: Rc<NativeProgressFn>,
}

impl NativeNodeMotion {
    pub(crate) fn sample(
        &self,
        lane: u8,
        request: Option<crate::motion::NativeProgressRequest>,
        window: &Window,
    ) -> f32 {
        f64_to_f32((self.sample)(&self.scope, lane, request, window).clamp(0., 1.))
    }
}

#[derive(Clone)]
pub struct NodeEventDispatcher {
    presentation: Option<crate::presentation_diagnostic::PresentationSink>,
    paint_motion: Option<Rc<PaintMotionFn>>,
    #[cfg(not(feature = "vendor-gpui"))]
    paint_text_sample: Option<Rc<PaintTextSampleFn>>,
    size_motion: Option<Rc<LayoutSizeMotionFn>>,
    native_progress: Option<Rc<NativeProgressFn>>,
    script: Rc<DispatchFn>,
    script_owner: Option<Rc<ScriptOwnerCheck>>,
    native: Rc<NativeDispatchFn>,
    signal_write: Rc<SignalWriteFn>,
    signal_read: Rc<SignalReadFn>,
    element_geometry: Rc<ElementGeometryFn>,
    element_hitbox: Rc<ElementHitboxFn>,
    repeat_click: Option<RepeatClickBinding>,
    canvas_geometry: Rc<CanvasGeometryFn>,
    canvas_local_point: Rc<CanvasLocalPointFn>,
}

impl NodeEventDispatcher {
    #[must_use]
    pub fn new<R>(
        dispatch: impl Fn(
            ScriptCallback,
            UiValue,
            Option<crate::GeometryBounds>,
            &mut Window,
            &mut App,
        ) -> R
        + 'static,
    ) -> Self
    where
        R: Into<EventResponse>,
    {
        Self::with_event_names(move |callback, _, payload, target, window, app| {
            dispatch(callback, payload, target, window, app)
        })
    }

    /// A dispatcher whose script callback also receives the UI event name.
    #[must_use]
    pub(crate) fn with_event_names<R>(
        dispatch: impl Fn(
            ScriptCallback,
            &str,
            UiValue,
            Option<crate::GeometryBounds>,
            &mut Window,
            &mut App,
        ) -> R
        + 'static,
    ) -> Self
    where
        R: Into<EventResponse>,
    {
        Self {
            presentation: None,
            paint_motion: None,
            #[cfg(not(feature = "vendor-gpui"))]
            paint_text_sample: None,
            size_motion: None,
            native_progress: None,
            script: Rc::new(move |callback, event, payload, target, window, app| {
                dispatch(callback, event, payload, target, window, app).into()
            }),
            script_owner: None,
            native: Rc::new(|_, _, _, _, _, _| EventResponse::new().stop()),
            signal_write: Rc::new(|updates, _| {
                updates.first().map_or(Ok(false), |(signal, _)| {
                    Err(crate::SignalError::Stale(signal.id().clone()))
                })
            }),
            signal_read: Rc::new(|signal, _| Err(crate::SignalError::Stale(signal.id().clone()))),
            element_geometry: Rc::new(|_, _| None),
            element_hitbox: Rc::new(|_, _| None),
            repeat_click: None,
            canvas_geometry: Rc::new(|_, _| None),
            canvas_local_point: Rc::new(|_, _, _| None),
        }
    }

    pub(crate) fn with_presentation_sink(
        mut self,
        sink: crate::presentation_diagnostic::PresentationSink,
    ) -> Self {
        self.presentation = Some(sink);
        self
    }

    pub(crate) fn with_paint_motion(
        mut self,
        driver: impl Fn(
            &str,
            NodeId,
            &mut crate::presentation_backend::ComputedPaint,
            crate::paint_motion::PaintTransition,
            Instant,
            &mut Window,
        ) + 'static,
    ) -> Self {
        self.paint_motion = Some(Rc::new(driver));
        self
    }

    pub(crate) fn with_size_motion(mut self, driver: Rc<LayoutSizeMotionFn>) -> Self {
        self.size_motion = Some(driver);
        self
    }

    #[cfg(not(feature = "vendor-gpui"))]
    pub(crate) fn with_paint_text_sample(mut self, sample: Rc<PaintTextSampleFn>) -> Self {
        self.paint_text_sample = Some(sample);
        self
    }

    pub(crate) fn with_native_progress(mut self, driver: Rc<NativeProgressFn>) -> Self {
        self.native_progress = Some(driver);
        self
    }

    #[must_use]
    pub fn with_native<R>(
        mut self,
        dispatch: impl Fn(
            crate::NativeHandlerRef,
            String,
            UiValue,
            Option<crate::GeometryBounds>,
            &mut Window,
            &mut App,
        ) -> R
        + 'static,
    ) -> Self
    where
        R: Into<EventResponse>,
    {
        self.native = Rc::new(move |handler, event, payload, target, window, app| {
            dispatch(handler, event, payload, target, window, app).into()
        });
        self
    }

    pub(crate) fn with_signal_write(
        mut self,
        write: impl Fn(
            Vec<(crate::NativeSignal, crate::SignalValue)>,
            &mut App,
        ) -> Result<bool, crate::SignalError>
        + 'static,
    ) -> Self {
        self.signal_write = Rc::new(write);
        self
    }

    pub(crate) fn with_signal_read(
        mut self,
        read: impl Fn(&crate::NativeSignal, &App) -> Result<crate::SignalValue, crate::SignalError>
        + 'static,
    ) -> Self {
        self.signal_read = Rc::new(read);
        self
    }

    pub(crate) fn with_element_geometry(
        mut self,
        read: impl Fn(&crate::ElementRef, &App) -> Option<crate::PresentedGeometry> + 'static,
    ) -> Self {
        self.element_geometry = Rc::new(read);
        self
    }

    pub(crate) fn with_element_hitbox(
        mut self,
        read: impl Fn(&crate::ElementRef, &App) -> Option<gpui::HitboxId> + 'static,
    ) -> Self {
        self.element_hitbox = Rc::new(read);
        self
    }

    pub(crate) fn with_repeat_click(
        mut self,
        notify: gpui::EntityId,
        read: impl Fn(&crate::interaction::InteractionOwner, &App) -> Option<RepeatClickRoute> + 'static,
    ) -> Self {
        self.repeat_click = Some(RepeatClickBinding {
            notify,
            read: Rc::new(read),
        });
        self
    }

    pub(crate) fn with_canvas_local_point(
        mut self,
        read: impl Fn(&crate::ElementRef, (f64, f64), &App) -> Option<(f64, f64)> + 'static,
    ) -> Self {
        self.canvas_local_point = Rc::new(read);
        self
    }

    pub(crate) fn with_canvas_geometry(
        mut self,
        read: impl Fn(&crate::ElementRef, &App) -> Option<crate::geometry::CanvasDrawableGeometry>
        + 'static,
    ) -> Self {
        self.canvas_geometry = Rc::new(read);
        self
    }

    pub(crate) fn canvas_geometry(
        &self,
        reference: &crate::ElementRef,
        app: &App,
    ) -> Option<crate::geometry::CanvasDrawableGeometry> {
        (self.canvas_geometry)(reference, app)
    }

    pub(crate) fn dispatch(
        &self,
        callback: ScriptCallback,
        event: &str,
        payload: UiValue,
        target: Option<crate::GeometryBounds>,
        window: &mut Window,
        cx: &mut App,
    ) -> EventResponse {
        (self.script)(callback, event, payload, target, window, cx)
    }

    pub(crate) fn with_script_owner(
        mut self,
        check: impl Fn(&ScriptCallback, &App) -> bool + 'static,
    ) -> Self {
        self.script_owner = Some(Rc::new(check));
        self
    }

    pub(crate) fn script_owner_is_current(&self, callback: &ScriptCallback, app: &App) -> bool {
        self.script_owner
            .as_ref()
            .is_none_or(|check| check(callback, app))
    }

    pub(crate) fn dispatch_native(
        &self,
        handler: crate::NativeHandlerRef,
        event: String,
        payload: UiValue,
        target: Option<crate::GeometryBounds>,
        window: &mut Window,
        app: &mut App,
    ) -> EventResponse {
        (self.native)(handler, event, payload, target, window, app)
    }

    pub(crate) fn write_signal(
        &self,
        signal: crate::NativeSignal,
        value: crate::SignalValue,
        app: &mut App,
    ) -> Result<bool, crate::SignalError> {
        self.write_signals(vec![(signal, value)], app)
    }

    pub(crate) fn write_signals(
        &self,
        updates: Vec<(crate::NativeSignal, crate::SignalValue)>,
        app: &mut App,
    ) -> Result<bool, crate::SignalError> {
        if updates.is_empty() {
            return Ok(false);
        }
        (self.signal_write)(updates, app)
    }

    pub(crate) fn read_signal(
        &self,
        signal: &crate::NativeSignal,
        app: &App,
    ) -> Result<crate::SignalValue, crate::SignalError> {
        (self.signal_read)(signal, app)
    }

    pub(crate) fn element_geometry(
        &self,
        reference: &crate::ElementRef,
        app: &App,
    ) -> Option<crate::PresentedGeometry> {
        (self.element_geometry)(reference, app)
    }

    pub(crate) fn element_hitbox(
        &self,
        reference: &crate::ElementRef,
        app: &App,
    ) -> Option<gpui::HitboxId> {
        (self.element_hitbox)(reference, app)
    }

    pub(crate) fn canvas_local_point(
        &self,
        reference: &crate::ElementRef,
        point: (f64, f64),
        app: &App,
    ) -> Option<(f64, f64)> {
        (self.canvas_local_point)(reference, point, app)
    }
}

fn dispatch_ui_event(
    handler: &UiEventHandler,
    event: &str,
    payload: UiValue,
    target: Option<crate::GeometryBounds>,
    window: &mut Window,
    app: &mut App,
    script_dispatcher: Option<&NodeEventDispatcher>,
) -> EventResponse {
    match handler {
        UiEventHandler::Script(callback) => script_dispatcher.map_or_else(
            || EventResponse::new().stop(),
            |dispatcher| dispatcher.dispatch(callback.clone(), event, payload, target, window, app),
        ),
        UiEventHandler::Host(callback) => callback.invoke(payload, window, app),
        UiEventHandler::Native(reference) => script_dispatcher.map_or_else(
            || EventResponse::new().stop(),
            |dispatcher| {
                dispatcher.dispatch_native(
                    reference.clone(),
                    event.to_owned(),
                    payload,
                    target,
                    window,
                    app,
                )
            },
        ),
    }
}

fn dispatch_ui_handlers(
    bindings: &[crate::UiEventBinding],
    event: &str,
    payload: &UiValue,
    target: Option<crate::GeometryBounds>,
    window: &mut Window,
    app: &mut App,
    script_dispatcher: Option<&NodeEventDispatcher>,
) -> EventResponse {
    dispatch_ui_handler_phases(
        bindings,
        event,
        &[crate::EventPhase::Target],
        payload,
        EventRoute::new(target, script_dispatcher),
        window,
        app,
    )
}

#[derive(Clone, Copy)]
struct EventRoute<'a> {
    target: Option<crate::GeometryBounds>,
    dispatcher: Option<&'a NodeEventDispatcher>,
}

impl<'a> EventRoute<'a> {
    const fn new(
        target: Option<crate::GeometryBounds>,
        dispatcher: Option<&'a NodeEventDispatcher>,
    ) -> Self {
        Self { target, dispatcher }
    }
}

/// A handler declared with its own value receives that value; the others
/// receive the event's payload.
fn dispatch_ui_handler_phases(
    bindings: &[crate::UiEventBinding],
    event: &str,
    phases: &[crate::EventPhase],
    payload: &UiValue,
    route: EventRoute<'_>,
    window: &mut Window,
    app: &mut App,
) -> EventResponse {
    dispatch_ui_handler_phases_with(
        bindings,
        event,
        phases,
        |binding| binding.value().unwrap_or(payload).clone(),
        route,
        window,
        app,
    )
}

fn dispatch_ui_handler_phases_with(
    bindings: &[crate::UiEventBinding],
    event: &str,
    phases: &[crate::EventPhase],
    payload: impl Fn(&crate::UiEventBinding) -> UiValue,
    route: EventRoute<'_>,
    window: &mut Window,
    app: &mut App,
) -> EventResponse {
    let mut combined = EventResponse::new();
    for phase in phases {
        let mut stop_route = false;
        for binding in bindings.iter().filter(|binding| binding.phase() == *phase) {
            let response = dispatch_ui_event(
                binding.handler(),
                event,
                payload(binding),
                route.target,
                window,
                app,
                route.dispatcher,
            );
            combined.merge(response);
            if matches!(
                response.propagation(),
                crate::PropagationControl::StopImmediate
            ) {
                return combined;
            }
            stop_route |= matches!(response.propagation(), crate::PropagationControl::Stop);
        }
        if stop_route {
            return combined;
        }
    }
    combined
}

fn apply_event_response(response: EventResponse, window: &mut Window, app: &mut App) {
    if response.default_prevented() {
        window.prevent_default();
    }
    if response.stops_propagation() {
        app.stop_propagation();
    }
}

fn apply_pointer_response(
    response: EventResponse,
    node: Option<NodeId>,
    pointer_id: u64,
    captures: &crate::PointerCaptureRegistry,
    window: &mut Window,
    app: &mut App,
) {
    match response.pointer_capture() {
        crate::PointerCaptureDirective::Capture => {
            if let Some(node) = node {
                captures.capture(pointer_id, node);
            }
        }
        crate::PointerCaptureDirective::Release => {
            captures.release(pointer_id);
        }
        crate::PointerCaptureDirective::None => {}
    }
    apply_event_response(response, window, app);
}

/// The handler a key press reaches, in every phase: a modifier-qualified name
/// (`shift+f6`) wins. `plain+f6` only matches an unmodified press; the
/// backwards-compatible unqualified handler can still match any modifiers.
fn key_handler_for<'a, V>(
    handlers: &'a BTreeMap<String, V>,
    keystroke: &gpui::Keystroke,
    direction: TextDirection,
) -> Option<&'a V> {
    let key = logical_keyboard_key(keystroke.key.as_str(), direction);
    let modifiers = &keystroke.modifiers;
    let qualified = if modifiers.modified() {
        crate::node::canonical_key_name(
            [
                modifiers.control,
                modifiers.alt,
                modifiers.shift,
                modifiers.platform,
            ],
            key,
        )
    } else {
        format!("plain+{key}")
    };
    handlers
        .get(qualified.as_str())
        .or_else(|| handlers.get(key))
}

fn key_handler_bindings(
    node: &UiNode,
    disabled: bool,
) -> BTreeMap<String, (Vec<crate::UiEventBinding>, UiValue)> {
    if disabled {
        return BTreeMap::new();
    }
    node.handlers()
        .iter()
        .filter_map(|(event, bindings)| {
            event.strip_prefix("key:").map(|key| {
                (
                    key.to_owned(),
                    (
                        bindings.clone(),
                        node.node_payload(event).cloned().unwrap_or(UiValue::Null),
                    ),
                )
            })
        })
        .collect()
}

pub(crate) fn node_scrollable(node: &UiNode) -> bool {
    matches!(node.style().base.overflow_x, Some(OverflowMode::Scroll))
        || matches!(node.style().base.overflow_y, Some(OverflowMode::Scroll))
}

fn scroll_handles_for_node(
    tree: Option<&RetainedUiTree>,
    node: Option<NodeId>,
    handles: &BTreeMap<NodeId, ScrollHandle>,
) -> Vec<ScrollHandle> {
    let (Some(tree), Some(mut node)) = (tree, node) else {
        return Vec::new();
    };
    let mut resolved = Vec::new();
    while let Some(retained) = tree.node(node) {
        if retained.scrollable()
            && let Some(handle) = handles.get(&node)
        {
            resolved.push(handle.clone());
        }
        let Some(parent) = retained.parent() else {
            break;
        };
        node = parent;
    }
    resolved
}

/// Whether a node stays on the uncached spine rather than inside a cached
/// island: what it draws or registers each frame depends on more than its
/// committed subtree and the context it inherits. Collections, overlays,
/// layers, primitives, canvases, images and boundaries; Table layout; scroll
/// containers; nodes with motion, signal-driven style, an element ref, raw
/// pointer handlers or a window drag area.
pub(crate) fn island_hot(node: &UiNode) -> bool {
    if node
        .attributes()
        .contains_key(crate::node::INLINE_TARGET_RANGES)
    {
        return true;
    }
    match node.kind() {
        UiNodeKind::VirtualCollection { .. }
        | UiNodeKind::Overlay { .. }
        | UiNodeKind::Layer { .. }
        | UiNodeKind::Canvas { .. }
        | UiNodeKind::Custom { .. }
        | UiNodeKind::Image { .. }
        | UiNodeKind::DirectionalImage { .. }
        | UiNodeKind::Svg { .. }
        | UiNodeKind::ErrorBoundary { .. } => return true,
        UiNodeKind::RichText { spans, .. }
            if spans.iter().any(|span| !span.motions().is_empty()) =>
        {
            return true;
        }
        _ => {}
    }
    node.table_layout().is_some()
        || node.number_motion_binding().is_some()
        || node
            .attributes()
            .contains_key(crate::node::LEADING_FLOAT_ATTRIBUTE)
        || node.table_column().is_some()
        || node_scrollable(node)
        || !node.motions().is_empty()
        || !node.exit_motions().is_empty()
        || !node.progress_motions().is_empty()
        || !node.timelines().is_empty()
        || crate::paint_motion::transition(node).is_some()
        || crate::paint_motion::layout_size(node).is_some()
        || node
            .attributes()
            .keys()
            .any(|key| key.starts_with("layout_motion") || key.starts_with("shared_layout"))
        || node.signal_bindings().next().is_some()
        || node.signal_style().is_some()
        || node.element_ref().is_some()
        || node_has_raw_pointer_handlers(node)
        || is_window_drag_area(node)
}

fn node_has_raw_pointer_handlers(node: &UiNode) -> bool {
    ["pointer_down", "pointer_up", "pointer_move", "wheel"]
        .into_iter()
        .any(|event| !node.event_handlers(event).is_empty())
}

#[derive(Clone)]
struct PointerPayloadContext {
    node: Option<NodeId>,
    geometry: crate::GeometryRegistry,
    canvas: Option<crate::CanvasScene>,
    scroll_handles: Vec<ScrollHandle>,
}

#[derive(Clone)]
struct EventTargetContext {
    node: Option<NodeId>,
    geometry: crate::GeometryRegistry,
}

impl EventTargetContext {
    fn new(node: Option<NodeId>, geometry: crate::GeometryRegistry) -> Self {
        Self { node, geometry }
    }

    fn snapshot(&self) -> Option<crate::GeometryBounds> {
        self.node
            .and_then(|node| self.geometry.get(node))
            .map(|geometry| geometry.visual)
    }
}

/// The capture-phase key handlers (`on_capture("key:…")`) of one ancestor of
/// a native element. A native editor binds its keys as GPUI actions, which run
/// before any raw key listener and consume the key, so the ancestors' capture
/// listeners would never see it; the editor runs these first instead.
#[derive(Clone)]
pub(crate) struct KeyCaptureScope {
    handlers: Rc<KeyHandlers>,
    target: EventTargetContext,
    dispatcher: Option<NodeEventDispatcher>,
    direction: TextDirection,
}

type KeyHandlers = BTreeMap<String, (Vec<crate::UiEventBinding>, UiValue)>;

impl KeyCaptureScope {
    /// Runs the capture-phase handlers of `scopes`, outermost first, for
    /// `keystroke`; true when one prevented the default or stopped the key,
    /// and then the editor does nothing with it.
    pub(crate) fn take(
        scopes: &[Self],
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        for scope in scopes {
            let Some((bindings, payload)) =
                key_handler_for(&scope.handlers, keystroke, scope.direction)
            else {
                continue;
            };
            let response = dispatch_ui_handler_phases(
                bindings,
                "key",
                &[crate::EventPhase::Capture],
                payload,
                EventRoute::new(scope.target.snapshot(), scope.dispatcher.as_ref()),
                window,
                cx,
            );
            if response.default_prevented() || response.stops_propagation() {
                return true;
            }
        }
        false
    }
}

impl PointerPayloadContext {
    fn target_bounds(&self) -> Option<crate::GeometryBounds> {
        self.node
            .and_then(|node| self.geometry.get(node))
            .map(|geometry| geometry.visual)
    }

    fn new(
        node: &UiNode,
        retained_id: Option<NodeId>,
        geometry: crate::GeometryRegistry,
        scroll_handles: Vec<ScrollHandle>,
    ) -> Self {
        let canvas = match node.kind() {
            UiNodeKind::Canvas { scene } => Some(scene.clone()),
            _ => None,
        };
        Self {
            node: retained_id,
            geometry,
            canvas,
            scroll_handles,
        }
    }

    fn retained(
        node: NodeId,
        geometry: crate::GeometryRegistry,
        canvas: Option<crate::CanvasScene>,
        scroll_handles: Vec<ScrollHandle>,
    ) -> Self {
        Self {
            node: Some(node),
            geometry,
            canvas,
            scroll_handles,
        }
    }

    fn enrich(&self, payload: UiValue) -> UiValue {
        let UiValue::Map(mut payload) = payload else {
            return payload;
        };
        let geometry = self.node.and_then(|node| self.geometry.get(node));
        payload.insert(
            "target".to_owned(),
            geometry.map_or(UiValue::Null, |geometry| geometry.visual.into_value()),
        );
        let window = payload.get("window").and_then(value_point);
        let local = geometry.and_then(|geometry| {
            window.map(|(x, y)| (x - geometry.visual.x, y - geometry.visual.y))
        });
        if let Some((x, y)) = local {
            payload.insert("local".to_owned(), logical_point_value(x, y));
            let offset = self
                .scroll_handles
                .iter()
                .map(ScrollHandle::offset)
                .fold(point(px(0.0), px(0.0)), |total, offset| {
                    point(total.x + offset.x, total.y + offset.y)
                });
            payload.insert(
                "content".to_owned(),
                logical_point_value(x - f64::from(offset.x), y - f64::from(offset.y)),
            );
            payload.insert(
                "canvas_key".to_owned(),
                self.canvas
                    .as_ref()
                    .and_then(|scene| {
                        let (window_x, window_y) = window?;
                        let (geometry, (x, y)) = if let Some(drawable) = self
                            .node
                            .and_then(|node| self.geometry.canvas_drawable(node))
                        {
                            (drawable.bounds, drawable.local_point((window_x, window_y))?)
                        } else {
                            let bounds = geometry?;
                            (
                                bounds,
                                (window_x - bounds.visual.x, window_y - bounds.visual.y),
                            )
                        };
                        let transform = self
                            .node
                            .map_or_default(|node| self.geometry.canvas_transform(node));
                        scene.hit_test_presented(
                            x,
                            y,
                            geometry.layout.width,
                            geometry.layout.height,
                            transform,
                        )
                    })
                    .map_or(UiValue::Null, |key| UiValue::String(key.to_owned())),
            );
        }
        UiValue::Map(payload)
    }
}

fn value_point(value: &UiValue) -> Option<(f64, f64)> {
    let UiValue::Map(point) = value else {
        return None;
    };
    match (point.get("x"), point.get("y")) {
        (Some(UiValue::Float(x)), Some(UiValue::Float(y))) => Some((*x, *y)),
        _ => None,
    }
}

fn logical_point_value(x: f64, y: f64) -> UiValue {
    UiValue::Map(BTreeMap::from([
        ("x".to_owned(), UiValue::Float(x)),
        ("y".to_owned(), UiValue::Float(y)),
    ]))
}

fn apply_scroll_behavior(
    mut element: Stateful<Div>,
    node: &UiNode,
    retained_id: Option<NodeId>,
    handles: &BTreeMap<NodeId, ScrollHandle>,
    anchors: &BTreeMap<NodeId, gpui::ScrollAnchor>,
) -> Stateful<Div> {
    let scrolls_x = matches!(node.style().base.overflow_x, Some(OverflowMode::Scroll));
    let scrolls_y = matches!(node.style().base.overflow_y, Some(OverflowMode::Scroll));
    if scrolls_x {
        element = element.overflow_x_scroll();
    }
    if scrolls_y {
        element = element.overflow_y_scroll();
    }
    // GPUI translates an unsupported wheel axis onto the one scrollable axis
    // by default. Ordinary one-axis UI containers promise a stricter contract;
    // two-axis canvases retain GPUI's native gesture handling, and a node can ask
    // for the translation (`.translate_wheel()`, a horizontal tab strip).
    let translate = node.attributes().get("translate_wheel") == Some(&UiValue::Bool(true));
    if scrolls_x ^ scrolls_y && !translate {
        element = element.restrict_scroll_to_axis();
    }
    if let Some(handle) = retained_id.and_then(|node| handles.get(&node)) {
        element = element.track_scroll(handle);
    }
    if let Some(anchor) = retained_id.and_then(|node| anchors.get(&node)) {
        element = element.anchor_scroll(Some(anchor.clone()));
    }
    element
}

fn apply_raw_pointer_handlers(
    element: Stateful<Div>,
    node: &UiNode,
    dispatcher: Option<&NodeEventDispatcher>,
    retained_id: Option<NodeId>,
    captures: &crate::PointerCaptureRegistry,
    geometry: &crate::GeometryRegistry,
    scroll_handles: Vec<ScrollHandle>,
) -> Stateful<Div> {
    let payload = PointerPayloadContext::new(node, retained_id, geometry.clone(), scroll_handles);
    let element =
        apply_pointer_down_handlers(element, node, dispatcher, retained_id, captures, &payload);
    let element =
        apply_pointer_up_handlers(element, node, dispatcher, retained_id, captures, &payload);
    apply_pointer_motion_handlers(
        element,
        node,
        dispatcher.cloned(),
        retained_id,
        captures.clone(),
        &payload,
    )
}

/// The element's one hover listener (GPUI takes one per element): it runs the
/// node's `hover_change` handlers and drives its `motion_hover` motions.
fn apply_hover_handler(
    element: Stateful<Div>,
    hover: Option<(Vec<crate::UiEventBinding>, Option<UiValue>)>,
    dispatcher: Option<NodeEventDispatcher>,
    target: EventTargetContext,
    motion: Option<(NodeId, crate::GeometryRegistry)>,
) -> Stateful<Div> {
    element.on_hover(move |hovered, window, cx| {
        if let Some((node, geometry)) = &motion {
            geometry.set_motion_trigger(*node, crate::MotionProgressDriver::Hover, *hovered);
            // A pointer event is outside any draw, so the frame is requested
            // from the window rather than from a view being drawn.
            window.refresh();
        }
        if let Some((bindings, value)) = &hover {
            // A handler with a value, its own or the node's, receives
            // `#{ hovered, value }`; a plain handler receives the bool.
            let payload = |binding: &crate::UiEventBinding| {
                binding.value().or(value.as_ref()).map_or_else(
                    || UiValue::Bool(*hovered),
                    |value| {
                        UiValue::Map(BTreeMap::from([
                            ("hovered".to_owned(), UiValue::Bool(*hovered)),
                            ("value".to_owned(), value.clone()),
                        ]))
                    },
                )
            };
            let response = dispatch_ui_handler_phases_with(
                bindings,
                "hover_change",
                &[crate::EventPhase::Target],
                payload,
                EventRoute::new(target.snapshot(), dispatcher.as_ref()),
                window,
                cx,
            );
            apply_event_response(response, window, cx);
        }
    })
}

/// Drives the node's `motion_press` motions; `motion_hover` runs from the
/// hover listener ([`apply_hover_handler`]).
fn apply_press_motion_handlers(
    mut element: Stateful<Div>,
    node: Option<NodeId>,
    bindings: &[crate::MotionProgressBinding],
    geometry: &crate::GeometryRegistry,
) -> Stateful<Div> {
    let Some(node) = node else {
        return element;
    };
    if bindings
        .iter()
        .any(|binding| binding.driver == crate::MotionProgressDriver::Press)
    {
        // Pointer events are outside any draw, so they ask the window for the
        // next frame rather than a view being drawn.
        let down_geometry = geometry.clone();
        element = element.on_any_mouse_down(move |_, window, _| {
            if down_geometry.set_motion_trigger(node, crate::MotionProgressDriver::Press, true) {
                window.refresh();
            }
        });
        let up_geometry = geometry.clone();
        element = element.capture_any_mouse_up(move |_, window, _| {
            if up_geometry.set_motion_trigger(node, crate::MotionProgressDriver::Press, false) {
                window.refresh();
            }
        });
        for button in MouseButton::all() {
            let up_geometry = geometry.clone();
            element = element.on_mouse_up_out(button, move |_, window, _| {
                if up_geometry.set_motion_trigger(node, crate::MotionProgressDriver::Press, false) {
                    window.refresh();
                }
            });
        }
    }
    element
}

fn apply_pointer_down_handlers(
    mut element: Stateful<Div>,
    node: &UiNode,
    dispatcher: Option<&NodeEventDispatcher>,
    retained_id: Option<NodeId>,
    captures: &crate::PointerCaptureRegistry,
    payload_context: &PointerPayloadContext,
) -> Stateful<Div> {
    let pointer_down = node.event_handlers("pointer_down").to_vec();
    if pointer_down
        .iter()
        .any(|binding| binding.phase() == crate::EventPhase::Capture)
    {
        let bindings = pointer_down.clone();
        let dispatcher = dispatcher.cloned();
        let captures = captures.clone();
        let payload_context = (*payload_context).clone();
        element = element.capture_any_mouse_down(move |event, window, app| {
            let payload = payload_context.enrich(mouse_down_payload(event));
            let response = dispatch_ui_handler_phases(
                &bindings,
                "pointer_down",
                &[crate::EventPhase::Capture],
                &payload,
                EventRoute::new(payload_context.target_bounds(), dispatcher.as_ref()),
                window,
                app,
            );
            apply_pointer_response(response, retained_id, 0, &captures, window, app);
        });
    }
    if pointer_down.iter().any(|binding| {
        matches!(
            binding.phase(),
            crate::EventPhase::Target | crate::EventPhase::Bubble
        )
    }) {
        let bindings = pointer_down;
        let dispatcher = dispatcher.cloned();
        let captures = captures.clone();
        let payload_context = (*payload_context).clone();
        element = element.on_any_mouse_down(move |event, window, app| {
            let payload = payload_context.enrich(mouse_down_payload(event));
            let response = dispatch_ui_handler_phases(
                &bindings,
                "pointer_down",
                &[crate::EventPhase::Target, crate::EventPhase::Bubble],
                &payload,
                EventRoute::new(payload_context.target_bounds(), dispatcher.as_ref()),
                window,
                app,
            );
            apply_pointer_response(response, retained_id, 0, &captures, window, app);
        });
    }
    element
}

fn apply_pointer_up_handlers(
    mut element: Stateful<Div>,
    node: &UiNode,
    dispatcher: Option<&NodeEventDispatcher>,
    retained_id: Option<NodeId>,
    captures: &crate::PointerCaptureRegistry,
    payload_context: &PointerPayloadContext,
) -> Stateful<Div> {
    let pointer_up = node.event_handlers("pointer_up").to_vec();
    if pointer_up
        .iter()
        .any(|binding| binding.phase() == crate::EventPhase::Capture)
    {
        let bindings = pointer_up.clone();
        let dispatcher = dispatcher.cloned();
        let captures = captures.clone();
        let payload_context = (*payload_context).clone();
        element = element.capture_any_mouse_up(move |event, window, app| {
            let payload = payload_context.enrich(mouse_up_payload(event));
            let response = dispatch_ui_handler_phases(
                &bindings,
                "pointer_up",
                &[crate::EventPhase::Capture],
                &payload,
                EventRoute::new(payload_context.target_bounds(), dispatcher.as_ref()),
                window,
                app,
            );
            apply_pointer_response(response, retained_id, 0, &captures, window, app);
            captures.release(0);
        });
    }
    if pointer_up.iter().any(|binding| {
        matches!(
            binding.phase(),
            crate::EventPhase::Target | crate::EventPhase::Bubble
        )
    }) {
        for button in MouseButton::all() {
            let bindings = pointer_up.clone();
            let dispatcher = dispatcher.cloned();
            let captures = captures.clone();
            let payload_context = (*payload_context).clone();
            element = element.on_mouse_up(button, move |event, window, app| {
                let payload = payload_context.enrich(mouse_up_payload(event));
                let response = dispatch_ui_handler_phases(
                    &bindings,
                    "pointer_up",
                    &[crate::EventPhase::Target, crate::EventPhase::Bubble],
                    &payload,
                    EventRoute::new(payload_context.target_bounds(), dispatcher.as_ref()),
                    window,
                    app,
                );
                apply_pointer_response(response, retained_id, 0, &captures, window, app);
                captures.release(0);
            });
        }
    }
    element
}

fn apply_pointer_motion_handlers(
    mut element: Stateful<Div>,
    node: &UiNode,
    dispatcher: Option<NodeEventDispatcher>,
    retained_id: Option<NodeId>,
    captures: crate::PointerCaptureRegistry,
    payload_context: &PointerPayloadContext,
) -> Stateful<Div> {
    let pointer_move = node.event_handlers("pointer_move").to_vec();
    if !pointer_move.is_empty() {
        let dispatcher = dispatcher.clone();
        let captures = captures.clone();
        let payload_context = (*payload_context).clone();
        let last_pointer = Rc::new(RefCell::new(None::<(crate::LogicalPoint, f64)>));
        element = element.on_mouse_move(move |event, window, app| {
            let payload = pointer_motion_payload(
                mouse_move_payload(event),
                logical_point(event.position),
                &last_pointer,
            );
            let payload = payload_context.enrich(payload);
            let response = dispatch_ui_handler_phases(
                &pointer_move,
                "pointer_move",
                &[crate::EventPhase::Target, crate::EventPhase::Bubble],
                &payload,
                EventRoute::new(payload_context.target_bounds(), dispatcher.as_ref()),
                window,
                app,
            );
            apply_pointer_response(response, retained_id, 0, &captures, window, app);
        });
    }

    let wheel = node.event_handlers("wheel").to_vec();
    if !wheel.is_empty() {
        let payload_context = (*payload_context).clone();
        element = element.on_scroll(move |event, window, app| {
            let payload = payload_context.enrich(wheel_payload(event));
            let response = dispatch_ui_handler_phases(
                &wheel,
                "wheel",
                &[crate::EventPhase::Target, crate::EventPhase::Bubble],
                &payload,
                EventRoute::new(payload_context.target_bounds(), dispatcher.as_ref()),
                window,
                app,
            );
            apply_pointer_response(response, retained_id, 0, &captures, window, app);
        });
    }
    element
}

fn pointer_motion_payload(
    payload: UiValue,
    position: crate::LogicalPoint,
    last: &Rc<RefCell<Option<(crate::LogicalPoint, f64)>>>,
) -> UiValue {
    let UiValue::Map(mut payload) = payload else {
        return payload;
    };
    let timestamp = event_timestamp_ms();
    let previous = last.borrow_mut().replace((position, timestamp));
    let (movement, velocity) = previous.map_or_else(
        || {
            (
                crate::LogicalPoint::default(),
                crate::LogicalPoint::default(),
            )
        },
        |(previous, previous_timestamp)| {
            let movement = crate::LogicalPoint {
                x: position.x - previous.x,
                y: position.y - previous.y,
            };
            let elapsed = (timestamp - previous_timestamp).max(0.001) / 1_000.0;
            (
                movement,
                crate::LogicalPoint {
                    x: movement.x / elapsed,
                    y: movement.y / elapsed,
                },
            )
        },
    );
    payload.insert(
        "movement".to_owned(),
        logical_point_value(movement.x, movement.y),
    );
    payload.insert(
        "velocity".to_owned(),
        logical_point_value(velocity.x, velocity.y),
    );
    payload.insert("timestamp_ms".to_owned(), UiValue::Float(timestamp));
    UiValue::Map(payload)
}

fn mouse_down_payload(event: &MouseDownEvent) -> UiValue {
    pointer_payload(
        event.position,
        Some(event.button),
        vec![event.button],
        event.modifiers,
        event.click_count,
        false,
    )
}

fn mouse_up_payload(event: &MouseUpEvent) -> UiValue {
    mouse_up_payload_with_capture(event, false)
}

fn mouse_up_payload_with_capture(event: &MouseUpEvent, captured: bool) -> UiValue {
    pointer_payload(
        event.position,
        Some(event.button),
        Vec::new(),
        event.modifiers,
        event.click_count,
        captured,
    )
}

fn mouse_move_payload(event: &MouseMoveEvent) -> UiValue {
    mouse_move_payload_with_capture(event, false)
}

fn mouse_move_payload_with_capture(event: &MouseMoveEvent, captured: bool) -> UiValue {
    pointer_payload(
        event.position,
        None,
        event.pressed_button.into_iter().collect(),
        event.modifiers,
        0,
        captured,
    )
}

fn pointer_payload(
    position: Point<Pixels>,
    button: Option<MouseButton>,
    buttons: Vec<MouseButton>,
    modifiers: Modifiers,
    click_count: usize,
    captured: bool,
) -> UiValue {
    let position = logical_point(position);
    crate::PointerEventData {
        pointer_id: 0,
        pointer_type: "mouse".to_owned(),
        window: position,
        local: position,
        content: position,
        movement: crate::LogicalPoint::default(),
        velocity: crate::LogicalPoint::default(),
        button: button.map(mouse_button_name),
        buttons: buttons.into_iter().map(mouse_button_name).collect(),
        modifiers: event_modifiers(modifiers),
        click_count,
        timestamp_ms: event_timestamp_ms(),
        captured,
        target: None,
    }
    .into_value()
}

fn wheel_payload(event: &ScrollEvent) -> UiValue {
    let position = logical_point(event.position);
    let delta = event.delta.pixel_delta(px(16.0));
    crate::WheelEventData {
        window: position,
        local: position,
        content: position,
        delta: logical_point(delta),
        precise: event.delta.precise(),
        modifiers: event_modifiers(event.modifiers),
        timestamp_ms: event_timestamp_ms(),
        target: None,
    }
    .into_value()
}

fn logical_point(point: Point<Pixels>) -> crate::LogicalPoint {
    crate::LogicalPoint {
        x: f64::from(point.x),
        y: f64::from(point.y),
    }
}

fn event_modifiers(modifiers: Modifiers) -> crate::EventModifiers {
    crate::EventModifiers {
        control: modifiers.control,
        alt: modifiers.alt,
        shift: modifiers.shift,
        platform: modifiers.platform,
        function: modifiers.function,
    }
}

fn mouse_button_name(button: MouseButton) -> String {
    match button {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
        MouseButton::Navigate(gpui::NavigationDirection::Back) => "back",
        MouseButton::Navigate(gpui::NavigationDirection::Forward) => "forward",
    }
    .to_owned()
}

fn event_timestamp_ms() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1_000.0
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn pointer_capture_router_element(
    child: AnyElement,
    view_id: &str,
    tree: &RetainedUiTree,
    dispatcher: &NodeEventDispatcher,
    captures: &crate::PointerCaptureRegistry,
    geometry: &crate::GeometryRegistry,
    scroll_handles: &BTreeMap<NodeId, ScrollHandle>,
    interactions: crate::interaction::WindowInteractionCoordinator,
) -> AnyElement {
    let move_handlers = retained_handlers(tree, "pointer_move");
    let up_handlers = retained_handlers(tree, "pointer_up");
    // A route reads a payload context only for the captured node's own
    // handlers, so only nodes with `pointer_move` or `pointer_up` need one.
    let payload_contexts = move_handlers
        .keys()
        .chain(up_handlers.keys())
        .filter_map(|id| tree.node(*id))
        .map(|node| {
            (
                node.id(),
                PointerPayloadContext::retained(
                    node.id(),
                    geometry.clone(),
                    node.canvas_scene().cloned(),
                    scroll_handles_for_node(Some(tree), Some(node.id()), scroll_handles),
                ),
            )
        })
        .collect();
    PointerCaptureRouterElement {
        child: Some(child),
        interactions,
        routes: Some(PointerCaptureRoutes {
            view_id: view_id.to_owned(),
            move_handlers,
            up_handlers,
            dispatcher: dispatcher.clone(),
            captures: captures.clone(),
            payload_contexts,
        }),
    }
    .into_any_element()
}

struct PointerCaptureRoutes {
    view_id: String,
    move_handlers: BTreeMap<NodeId, Vec<crate::UiEventBinding>>,
    up_handlers: BTreeMap<NodeId, Vec<crate::UiEventBinding>>,
    dispatcher: NodeEventDispatcher,
    captures: crate::PointerCaptureRegistry,
    payload_contexts: BTreeMap<NodeId, PointerPayloadContext>,
}

impl PointerCaptureRoutes {
    fn register(self, interactions: &crate::interaction::WindowInteractionCoordinator) {
        let Self {
            view_id,
            move_handlers,
            up_handlers,
            dispatcher,
            captures,
            payload_contexts,
        } = self;
        let move_dispatcher = dispatcher.clone();
        let up_dispatcher = dispatcher;
        let move_captures = captures.clone();
        let up_captures = captures;
        let move_payload_contexts = payload_contexts.clone();
        interactions.set_pointer_routes(
            view_id,
            move |event: &MouseMoveEvent, window, app| {
                let Some(node) = move_captures.captured(0) else {
                    return false;
                };
                let Some(bindings) = move_handlers.get(&node) else {
                    return false;
                };
                let payload = move_payload_contexts.get(&node).map_or_else(
                    || mouse_move_payload_with_capture(event, true),
                    |context| context.enrich(mouse_move_payload_with_capture(event, true)),
                );
                let target = move_payload_contexts
                    .get(&node)
                    .and_then(PointerPayloadContext::target_bounds);
                let response = dispatch_ui_handler_phases(
                    bindings,
                    "pointer_move",
                    &[crate::EventPhase::Target, crate::EventPhase::Bubble],
                    &payload,
                    EventRoute::new(target, Some(&move_dispatcher)),
                    window,
                    app,
                );
                apply_pointer_response(response, Some(node), 0, &move_captures, window, app);
                true
            },
            move |event: &MouseUpEvent, window, app| {
                let Some(node) = up_captures.captured(0) else {
                    return false;
                };
                if let Some(bindings) = up_handlers.get(&node) {
                    let payload = payload_contexts.get(&node).map_or_else(
                        || mouse_up_payload_with_capture(event, true),
                        |context| context.enrich(mouse_up_payload_with_capture(event, true)),
                    );
                    let target = payload_contexts
                        .get(&node)
                        .and_then(PointerPayloadContext::target_bounds);
                    let response = dispatch_ui_handler_phases(
                        bindings,
                        "pointer_up",
                        &[crate::EventPhase::Target, crate::EventPhase::Bubble],
                        &payload,
                        EventRoute::new(target, Some(&up_dispatcher)),
                        window,
                        app,
                    );
                    apply_pointer_response(response, Some(node), 0, &up_captures, window, app);
                }
                up_captures.release(0);
                true
            },
        );
    }
}

struct PointerCaptureRouterElement {
    child: Option<AnyElement>,
    routes: Option<PointerCaptureRoutes>,
    interactions: crate::interaction::WindowInteractionCoordinator,
}

impl Element for PointerCaptureRouterElement {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut child = self.child.take().expect("pointer router renders once");
        let layout = child.request_layout(window, cx);
        (layout, child)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.routes
            .take()
            .expect("pointer router paints once")
            .register(&self.interactions);
        child.paint(window, cx);
    }
}

#[cfg(feature = "vendor-gpui")]
impl IntoElement for PointerCaptureRouterElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

fn retained_handlers(
    tree: &RetainedUiTree,
    event: &str,
) -> BTreeMap<NodeId, Vec<crate::UiEventBinding>> {
    tree.nodes()
        .filter_map(|node| {
            let handlers = node.event_handlers(event);
            (!handlers.is_empty()).then(|| (node.id(), handlers.to_vec()))
        })
        .collect()
}

/// Resolves symbolic style values against a theme.
///
/// Implementors provide token leaves; expressions, environment variants and
/// scaled lengths are handled by the provided methods.
pub trait ColorResolver {
    /// Look up one color token by name or `namespace.name` path.
    fn resolve_token(&self, token: &str) -> Option<Rgba8>;

    /// Color mode of the active theme, used by `by_mode(...)` expressions.
    fn theme_mode(&self) -> crate::ThemeMode {
        crate::ThemeMode::Light
    }

    /// Resolve a color value, evaluating expressions over token leaves.
    fn resolve(&self, color: &ColorValue) -> Option<Rgba8> {
        color.resolve_with_mode(self.theme_mode(), &mut |token| self.resolve_token(token))
    }

    /// Every color token this resolver knows, for snapshot capture.
    fn color_snapshot(&self) -> BTreeMap<String, Rgba8> {
        BTreeMap::new()
    }

    /// The environment this resolver is bound to.
    fn environment(&self) -> crate::Environment {
        crate::Environment::EMPTY
    }

    /// Resolve a length token against an explicit environment.
    fn resolve_length_in(
        &self,
        length: Length,
        _environment: &crate::Environment,
    ) -> Option<Length> {
        (!length.is_theme_token()).then_some(length)
    }

    /// Resolve a length token against the bound environment.
    fn resolve_length(&self, length: Length) -> Option<Length> {
        self.resolve_length_in(length, &self.environment())
    }

    /// Resolve a typography role against an explicit environment.
    fn resolve_typography_in(
        &self,
        _role: &str,
        _environment: &crate::Environment,
    ) -> Option<crate::ResolvedTypography> {
        None
    }

    /// Resolve a typography role against the bound environment.
    fn resolve_typography(&self, role: &str) -> Option<crate::ResolvedTypography> {
        self.resolve_typography_in(role, &self.environment())
    }

    /// The complete token set, when the resolver is backed by one. Snapshots
    /// keep it so nested environments can still resolve variants.
    fn token_set(&self) -> Option<std::sync::Arc<crate::ThemeTokens>> {
        None
    }

    fn resolve_motion(&self) -> crate::ThemeMotion {
        crate::ThemeMotion::default()
    }
}

/// Whether two subtrees render in the same local theme (`None`: the view's).
fn same_theme(a: Option<&crate::ThemeVariant>, b: Option<&crate::ThemeVariant>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => std::ptr::eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// A resolver bound to the environment inherited by one rendered subtree, and
/// to its local theme when a component above set one.
#[derive(Clone, Copy)]
pub(crate) struct EnvironmentScoped<'a, C: ?Sized> {
    inner: &'a C,
    environment: crate::Environment,
    local: Option<&'a crate::ThemeVariant>,
}

impl<'a, C: ColorResolver + ?Sized> EnvironmentScoped<'a, C> {
    pub(crate) const fn new(inner: &'a C, environment: crate::Environment) -> Self {
        Self {
            inner,
            environment,
            local: None,
        }
    }

    const fn with_local(mut self, local: Option<&'a crate::ThemeVariant>) -> Self {
        self.local = local;
        self
    }
}

impl<C: ColorResolver + ?Sized> ColorResolver for EnvironmentScoped<'_, C> {
    fn resolve_token(&self, token: &str) -> Option<Rgba8> {
        match self.local {
            Some(local) => local.resolve_token(token),
            None => self.inner.resolve_token(token),
        }
    }

    fn theme_mode(&self) -> crate::ThemeMode {
        match self.local {
            Some(local) => local.theme_mode(),
            None => self.inner.theme_mode(),
        }
    }

    fn color_snapshot(&self) -> BTreeMap<String, Rgba8> {
        match self.local {
            Some(local) => local.color_snapshot(),
            None => self.inner.color_snapshot(),
        }
    }

    fn environment(&self) -> crate::Environment {
        self.environment
    }

    fn resolve_length_in(
        &self,
        length: Length,
        environment: &crate::Environment,
    ) -> Option<Length> {
        match self.local {
            Some(local) => local.resolve_length_in(length, environment),
            None => self.inner.resolve_length_in(length, environment),
        }
    }

    fn resolve_typography_in(
        &self,
        role: &str,
        environment: &crate::Environment,
    ) -> Option<crate::ResolvedTypography> {
        match self.local {
            Some(local) => local.resolve_typography_in(role, environment),
            None => self.inner.resolve_typography_in(role, environment),
        }
    }

    fn token_set(&self) -> Option<std::sync::Arc<crate::ThemeTokens>> {
        match self.local {
            Some(local) => local.token_set(),
            None => self.inner.token_set(),
        }
    }

    fn resolve_motion(&self) -> crate::ThemeMotion {
        match self.local {
            Some(local) => local.resolve_motion(),
            None => self.inner.resolve_motion(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LiteralColorResolver;

impl ColorResolver for LiteralColorResolver {
    fn resolve_token(&self, _token: &str) -> Option<Rgba8> {
        None
    }
}

/// An owned theme capture for deferred rendering boundaries (slot runtimes,
/// canvas, overlay backdrops). It keeps the full token set when available so
/// environment variants still resolve inside the boundary.
#[derive(Clone, Debug)]
pub(crate) struct OwnedColorResolver {
    tokens: Option<std::sync::Arc<crate::ThemeTokens>>,
    colors: BTreeMap<String, Rgba8>,
    mode: crate::ThemeMode,
    environment: crate::Environment,
    motion: crate::ThemeMotion,
}

impl Default for OwnedColorResolver {
    fn default() -> Self {
        Self {
            tokens: None,
            colors: BTreeMap::new(),
            mode: crate::ThemeMode::Light,
            environment: crate::Environment::EMPTY,
            motion: crate::ThemeMotion::default(),
        }
    }
}

impl OwnedColorResolver {
    pub(crate) fn capture(colors: &(impl ColorResolver + ?Sized)) -> Self {
        let tokens = colors.token_set();
        Self {
            colors: if tokens.is_some() {
                BTreeMap::new()
            } else {
                colors.color_snapshot()
            },
            tokens,
            mode: colors.theme_mode(),
            environment: colors.environment(),
            motion: colors.resolve_motion(),
        }
    }
}

impl OwnedColorResolver {
    /// Whether both captures share the same token set.
    pub(crate) fn same_tokens(&self, other: &Self) -> bool {
        match (&self.tokens, &other.tokens) {
            (Some(left), Some(right)) => std::sync::Arc::ptr_eq(left, right),
            (None, None) => self.colors == other.colors,
            _ => false,
        }
    }
}

impl ColorResolver for OwnedColorResolver {
    fn resolve_token(&self, token: &str) -> Option<Rgba8> {
        match &self.tokens {
            Some(tokens) => tokens.color(token),
            None => self.colors.get(token).copied(),
        }
    }

    fn theme_mode(&self) -> crate::ThemeMode {
        self.mode
    }

    fn color_snapshot(&self) -> BTreeMap<String, Rgba8> {
        match &self.tokens {
            Some(tokens) => tokens.color_snapshot(),
            None => self.colors.clone(),
        }
    }

    fn environment(&self) -> crate::Environment {
        self.environment
    }

    fn resolve_length_in(
        &self,
        length: Length,
        environment: &crate::Environment,
    ) -> Option<Length> {
        match &self.tokens {
            Some(tokens) => tokens.resolve_length(length, environment),
            None => (!length.is_theme_token()).then_some(length),
        }
    }

    fn resolve_typography_in(
        &self,
        role: &str,
        environment: &crate::Environment,
    ) -> Option<crate::ResolvedTypography> {
        self.tokens
            .as_ref()
            .and_then(|tokens| tokens.resolve_typography(role, environment))
    }

    fn token_set(&self) -> Option<std::sync::Arc<crate::ThemeTokens>> {
        self.tokens.clone()
    }

    fn resolve_motion(&self) -> crate::ThemeMotion {
        self.motion.clone()
    }
}

/// Converts stable runtime nodes into short-lived GPUI elements.
#[derive(Clone, Copy, Debug, Default)]
pub struct GpuiNodeRenderer;

#[derive(Clone, Copy, Default)]
struct NodeFocus {
    /// The nearest focus owner ancestor-or-self holds focus.
    owner: bool,
    /// This node or a descendant holds focus.
    within: bool,
}

fn repeat_press_owner<C>(
    node: &UiNode,
    retained: NodeId,
    environment: &RenderEnvironment<'_, C>,
) -> Option<crate::interaction::InteractionOwner> {
    if environment.inherited_disabled
        || !node.repeats_press()
        || environment.dispatcher?.repeat_click.is_none()
    {
        return None;
    }
    Some(
        crate::interaction::InteractionOwner::new(environment.view_id, "repeat-press")
            .with_retained(retained)
            .with_live_click_payload(),
    )
}

fn attach_repeat_press<C>(
    element: Stateful<Div>,
    owner: crate::interaction::InteractionOwner,
    retained: NodeId,
    environment: &RenderEnvironment<'_, C>,
) -> Stateful<Div> {
    let coordinator = environment.interactions.clone();
    let Some(dispatcher) = environment.dispatcher.cloned() else {
        return element;
    };
    let Some(binding) = dispatcher.repeat_click.clone() else {
        return element;
    };
    let geometry = environment.geometry.clone();
    let activation_geometry = geometry.clone();
    let activation_owner = owner.clone();
    let read = Rc::clone(&binding.read);
    let activate = Rc::new(
        move |owner: &crate::interaction::InteractionOwner, window: &mut Window, cx: &mut App| {
            let Some(route) = read(owner, cx) else {
                return false;
            };
            let target = activation_geometry
                .get(retained)
                .map(|geometry| geometry.visual);
            let response = dispatch_ui_handlers(
                &route.bindings,
                "click",
                &route.payload,
                target,
                window,
                cx,
                Some(&dispatcher),
            );
            apply_event_response(response, window, cx);
            true
        },
    );
    let a11y = Rc::clone(&activate);
    element
        .on_a11y_action(gpui::AccessibleAction::Click, move |_, window, cx| {
            a11y(&activation_owner, window, cx);
        })
        .on_mouse_down(MouseButton::Left, move |event, window, cx| {
            let pointer_is_over = move |geometry: &crate::GeometryRegistry, window: &Window| {
                geometry
                    .hitbox(retained)
                    .is_some_and(|hitbox| hitbox.is_hovered(window))
            };
            if !pointer_is_over(&geometry, window) {
                return;
            }
            let move_geometry = geometry.clone();
            let action_geometry = geometry.clone();
            let activate = Rc::clone(&activate);
            coordinator.begin_repeat_press(
                crate::interaction::RepeatPressStart {
                    owner: owner.clone(),
                    origin: event.position,
                    notify: binding.notify,
                },
                move |window| pointer_is_over(&move_geometry, window),
                move |owner, window, cx| {
                    pointer_is_over(&action_geometry, window) && activate(owner, window, cx)
                },
                window,
                cx,
            );
            window.prevent_default();
            cx.stop_propagation();
        })
}

#[derive(Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
struct RenderEnvironment<'a, C> {
    /// The paragraph excludes inline fragments; a target owns only its own.
    inline_projection: Option<(&'a InlineProjection, Option<usize>)>,
    now: Instant,
    clock: &'a crate::RuntimeClock,
    motion_preference: crate::MotionPreference,
    motion_quality: crate::MotionQuality,
    colors: &'a C,
    /// The frame's local themes (`ctx.set_local_theme`), by component.
    theme_scopes: Option<&'a crate::theme::LocalThemes>,
    /// The local theme this subtree renders in, which takes over from `colors`.
    local_theme: Option<&'a crate::ThemeVariant>,
    /// A local theme starts at this node: unless it sets a text color, it takes
    /// the theme's `text_primary`, which its text inherits.
    theme_text_pending: bool,
    interaction: &'a InteractionState,
    primitives: &'a PrimitiveRegistry,
    dispatcher: Option<&'a NodeEventDispatcher>,
    assets: Option<&'a AssetRegistry>,
    overlays: &'a WindowOverlayCoordinator,
    interactions: &'a crate::interaction::WindowInteractionCoordinator,
    motions: &'a BTreeMap<MotionKey, f64>,
    number_motion: Option<&'a Rc<crate::number_motion::NumberMotionFrame>>,
    signals: &'a crate::SignalRegistry,
    geometry: &'a crate::GeometryRegistry,
    table_resize_viewport: Option<&'a crate::table_layout::TableResizeViewport>,
    pointer_capture: &'a crate::PointerCaptureRegistry,
    focus_handles: &'a BTreeMap<NodeId, FocusHandle>,
    /// For slot content rendered without its retained tree: the focus owner of
    /// each node (its nearest focus-styled ancestor), consulted only by native
    /// controls that share their owner's focus. Other nodes track only their
    /// own handle.
    focus_owners: &'a BTreeMap<NodeId, FocusHandle>,
    scroll_handles: &'a BTreeMap<NodeId, ScrollHandle>,
    scroll_anchors: &'a BTreeMap<NodeId, gpui::ScrollAnchor>,
    wheel_parents: &'a [crate::scrollbar::ScrollWheelSource],
    /// The ancestors with capture-phase key handlers, outermost first.
    key_captures: &'a [KeyCaptureScope],
    intrinsic_size: Option<&'a crate::intrinsic::IntrinsicSizeInvalidator>,
    virtual_requests: &'a crate::VirtualRequestRegistry,
    text_selection: &'a TextSelectionRegistry,
    host_focus: Option<&'a FocusHandle>,
    direction: TextDirection,
    locale: &'a str,
    number: Option<&'a crate::NumberMetadata>,
    ambient_text_color: Option<Rgba8>,
    /// Environment values inherited from ancestors (`.env(...)`).
    environment: crate::Environment,
    /// Whether an ancestor is disabled.
    inherited_disabled: bool,
    /// The retained node whose focus handle has keyboard focus this frame,
    /// followed by its ancestors.
    focus_path: &'a [NodeId],
    /// Focus state seen by `group_focus` and `focus_within` styles.
    focus: NodeFocus,
    /// Whether focus styles paint: off while the view's `FocusIndicators`
    /// policy hides them, and `focus`, `group_focus` and `focus_within` then
    /// paint nothing.
    focus_indicators: bool,
    view_id: &'a str,
    retained: Option<&'a RetainedUiTree>,
    retained_links: Option<&'a BTreeMap<NodeId, Vec<crate::RetainedChildLink>>>,
    semantics: Option<&'a crate::CommittedSemanticFrame>,
    a11y_active: bool,
    /// The Host lets window drag areas in this view move the window.
    window_drag: bool,
    /// The parent stacks its children vertically and stretches them: a child
    /// without a width of its own is as wide as the parent, and in an RTL view a
    /// child with a definite width sits on the start (right) edge.
    stretch_parent: bool,
    /// This node stretches its own children, by its resolved style (interaction
    /// states included), so the hint follows what is actually laid out.
    stretch_children: bool,
    /// The parent is a row, so this node's cross axis is vertical and
    /// `self_start`/`self_end` keep their place in RTL; elsewhere they swap.
    row_parent: bool,
    /// This node lays its children out in a row.
    row_children: bool,
    /// The parent is an `items_baseline` row: a text node sets its first baseline on
    /// the row's.
    baseline_parent: bool,
    /// This node is an `items_baseline` row.
    baseline_children: bool,
    /// The overlays whose content this node is in, innermost first, so a
    /// `parent` key names the nearest enclosing overlay with that key.
    overlay_scope: Option<&'a OverlayScope<'a>>,
    /// The nearest ancestor declaring a `hover` style: its GPUI group drives
    /// `group_hover` paint below it.
    hover_group: Option<NodeId>,
    /// What a cache island below this node inherits, and the frame's islands.
    island: IslandContext<'a>,
}

/// The context a cache island's root inherits beyond the render environment,
/// accumulated as the tree is walked.
#[derive(Clone, Copy)]
struct IslandContext<'a> {
    /// The frame's islands; none inside an island or outside a view's tree.
    islands: Option<&'a crate::island::IslandFrame>,
    /// The product of the ancestors' opacity.
    opacity: f32,
    /// An ancestor is invisible.
    invisible: bool,
    /// The parent's content width, identified when it does not depend on the
    /// content below it.
    width_anchor: Option<u64>,
    /// The parent lays its children out in a flex column without wrapping.
    parent_flex_column: bool,
    /// The island root being rendered into a cached view, and the width its
    /// view was laid out at.
    root_width: Option<(NodeId, Pixels)>,
    /// The parent is a block box, where a child with an auto width takes the
    /// parent's: the view root's.
    block_parent: bool,
    /// A flex row's one child that grows into the room its siblings leave,
    /// and that room's anchor ([`row_room`]); on the row's environment.
    row_room: Option<(usize, u64)>,
    /// This node is that child: the anchor of its width.
    room: Option<u64>,
}

impl IslandContext<'_> {
    const NONE: Self = Self {
        islands: None,
        opacity: 1.0,
        invisible: false,
        width_anchor: None,
        parent_flex_column: false,
        root_width: None,
        block_parent: false,
        row_room: None,
        room: None,
    };
}

/// An overlay whose content is being rendered: its script key and its
/// window-wide id, linked to the overlay around it.
struct OverlayScope<'a> {
    local: &'a crate::OverlayId,
    id: crate::OverlayId,
    outer: Option<&'a OverlayScope<'a>>,
}

impl OverlayScope<'_> {
    fn find(&self, local: &crate::OverlayId) -> Option<&crate::OverlayId> {
        let mut cursor = Some(self);
        while let Some(scope) = cursor {
            if scope.local == local {
                return Some(&scope.id);
            }
            cursor = scope.outer;
        }
        None
    }
}

impl<'a, C: ColorResolver> RenderEnvironment<'a, C> {
    /// The environment of a node's own content: its resolved text color, and
    /// no stretch hint (a Box sets that again for its own children).
    fn below(&self, style: &StyleProperties) -> Self {
        Self {
            stretch_parent: false,
            stretch_children: style.direction != Some(FlexDirection::Row)
                && matches!(style.align, None | Some(Align::Stretch)),
            row_parent: false,
            row_children: style.direction == Some(FlexDirection::Row),
            // A node's own content still sits in its parent's baseline row.
            baseline_parent: self.baseline_parent,
            baseline_children: style.direction == Some(FlexDirection::Row)
                && style.align == Some(Align::Baseline),
            theme_text_pending: false,
            ..self.with_resolved_text_color(style)
        }
    }

    /// The theme resolver bound to this subtree's inherited environment and
    /// local theme.
    fn resolver(&self) -> EnvironmentScoped<'a, C> {
        EnvironmentScoped::new(self.colors, self.environment).with_local(self.local_theme)
    }

    /// The local theme a node starts: that of the innermost component it is the
    /// root of, when that component set one; else the inherited one.
    fn local_theme_of(&self, node: &UiNode) -> Option<&'a crate::ThemeVariant> {
        let Some(scopes) = self.theme_scopes.filter(|scopes| !scopes.is_empty()) else {
            return self.local_theme;
        };
        node.forwarded_components()
            .into_iter()
            .flat_map(|forwarded| forwarded.iter())
            .chain(node.component_root())
            .find_map(|component| scopes.get(component))
            .or(self.local_theme)
    }

    /// Apply a node's own environment overrides and disabled state; the
    /// result is the scope of the node itself and of its descendants.
    fn with_node_scope(&self, node: &UiNode) -> Self {
        let mut environment = self.environment;
        if let Some(UiValue::Map(values)) = node.attributes().get("environment") {
            for (name, value) in values {
                if let UiValue::String(value) = value {
                    environment = environment
                        .with(crate::Symbol::intern(name), crate::Symbol::intern(value))
                        .unwrap_or(environment);
                }
            }
        }
        let local_theme = self.local_theme_of(node);
        Self {
            environment,
            inherited_disabled: self.inherited_disabled || is_disabled(node),
            local_theme,
            theme_text_pending: self.theme_text_pending
                || !same_theme(local_theme, self.local_theme),
            ..*self
        }
    }

    /// A focusable node that declares a focus style owns the focus state seen
    /// by `group_focus` styles in its subtree; `tab_stop(false)` children of a
    /// roving group leave ownership with the group. `focus_within` is per node.
    fn with_focus_scope(mut self, node: &UiNode, retained_id: Option<NodeId>) -> Self {
        // Hidden focus indicators leave both states off, so no focus style paints.
        self.focus.within =
            self.focus_indicators && retained_id.is_some_and(|id| self.focus_path.contains(&id));
        if let Some(id) = retained_id
            && node.style().focus.is_some()
            && node_tab_stop(node)
            && self.focus_handles.contains_key(&id)
        {
            self.focus.owner = self.focus_indicators && self.focus_path.first() == Some(&id);
        }
        self
    }

    fn with_resolved_text_color(&self, style: &StyleProperties) -> Self {
        Self {
            ambient_text_color: resolve_ambient_text_color(
                style,
                &self.resolver(),
                self.ambient_text_color,
            ),
            ..*self
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
pub(crate) struct WindowRenderResources<'a> {
    pub now: Instant,
    pub clock: &'a crate::RuntimeClock,
    pub motion_preference: crate::MotionPreference,
    pub motion_quality: crate::MotionQuality,
    pub assets: &'a AssetRegistry,
    pub dispatcher: &'a NodeEventDispatcher,
    pub overlays: &'a WindowOverlayCoordinator,
    pub interactions: &'a crate::interaction::WindowInteractionCoordinator,
    pub motions: &'a BTreeMap<MotionKey, f64>,
    pub number_motion: Option<&'a Rc<crate::number_motion::NumberMotionFrame>>,
    pub signals: &'a crate::SignalRegistry,
    pub geometry: &'a crate::GeometryRegistry,
    pub table_resize_viewport: Option<&'a crate::table_layout::TableResizeViewport>,
    pub pointer_capture: &'a crate::PointerCaptureRegistry,
    pub focus_handles: &'a BTreeMap<NodeId, FocusHandle>,
    pub focus_owners: &'a BTreeMap<NodeId, FocusHandle>,
    pub scroll_handles: &'a BTreeMap<NodeId, ScrollHandle>,
    pub scroll_anchors: &'a BTreeMap<NodeId, gpui::ScrollAnchor>,
    pub wheel_parents: &'a [crate::scrollbar::ScrollWheelSource],
    pub key_captures: &'a [KeyCaptureScope],
    pub intrinsic_size: Option<&'a crate::intrinsic::IntrinsicSizeInvalidator>,
    pub virtual_requests: &'a crate::VirtualRequestRegistry,
    pub text_selection: &'a TextSelectionRegistry,
    pub host_focus: Option<&'a FocusHandle>,
    pub direction: TextDirection,
    pub locale: &'a str,
    pub number: Option<&'a crate::NumberMetadata>,
    pub ambient_text_color: Option<Rgba8>,
    pub environment: crate::Environment,
    pub inherited_disabled: bool,
    pub focus_path: &'a [NodeId],
    /// Whether focus styles paint (`ScriptViewConfig::focus_indicators`).
    pub focus_indicators: bool,
    pub owner_focused: bool,
    pub root_path: &'a str,
    pub view_id: &'a str,
    pub semantics: &'a crate::CommittedSemanticFrame,
    pub a11y_active: bool,
    /// Whether `window_drag_area()` nodes move the window
    /// (`ScriptViewConfig::window_drag_areas`).
    pub window_drag: bool,
    /// The view's cache islands this frame; only the view's own tree has them.
    pub islands: Option<&'a crate::island::IslandFrame>,
    /// The frame's local themes (`ctx.set_local_theme`), by component.
    pub theme_scopes: Option<&'a crate::theme::LocalThemes>,
}

#[derive(Clone, Copy)]
pub(crate) struct RetainedSubtree<'a> {
    pub root: Option<NodeId>,
    pub links: &'a BTreeMap<NodeId, Vec<crate::RetainedChildLink>>,
}

impl GpuiNodeRenderer {
    #[must_use]
    pub fn render(node: &UiNode) -> AnyElement {
        Self::render_with_primitives(
            node,
            &LiteralColorResolver,
            &InteractionState::default(),
            &PrimitiveRegistry::new(),
        )
    }

    #[must_use]
    pub fn render_with(
        node: &UiNode,
        colors: &impl ColorResolver,
        interaction: &InteractionState,
    ) -> AnyElement {
        Self::render_with_primitives(node, colors, interaction, &PrimitiveRegistry::new())
    }

    #[must_use]
    pub fn render_with_primitives(
        node: &UiNode,
        colors: &impl ColorResolver,
        interaction: &InteractionState,
        primitives: &PrimitiveRegistry,
    ) -> AnyElement {
        let overlays = WindowOverlayCoordinator::default();
        let interactions = crate::interaction::WindowInteractionCoordinator::default();
        let motions = BTreeMap::new();
        let signals = crate::SignalRegistry::new();
        let geometry = crate::GeometryRegistry::new();
        let pointer_capture = crate::PointerCaptureRegistry::new();
        let focus_handles = BTreeMap::new();
        let scroll_handles = BTreeMap::new();
        let scroll_anchors = BTreeMap::new();
        let virtual_requests = crate::VirtualRequestRegistry::new();
        let text_selection = TextSelectionRegistry::default();
        let environment = RenderEnvironment {
            now: Instant::now(),
            clock: &crate::RuntimeClock::default(),
            motion_preference: crate::MotionPreference::Normal,
            motion_quality: crate::MotionQuality::High,
            colors,
            theme_scopes: None,
            local_theme: None,
            theme_text_pending: false,
            interaction,
            primitives,
            dispatcher: None,
            assets: None,
            overlays: &overlays,
            interactions: &interactions,
            motions: &motions,
            number_motion: None,
            signals: &signals,
            geometry: &geometry,
            table_resize_viewport: None,
            pointer_capture: &pointer_capture,
            focus_handles: &focus_handles,
            focus_owners: &focus_handles,
            scroll_handles: &scroll_handles,
            scroll_anchors: &scroll_anchors,
            wheel_parents: &[],
            key_captures: &[],
            intrinsic_size: None,
            virtual_requests: &virtual_requests,
            text_selection: &text_selection,
            host_focus: None,
            direction: TextDirection::LeftToRight,
            locale: "en",
            number: None,
            ambient_text_color: None,
            environment: colors.environment(),
            inherited_disabled: false,
            inline_projection: None,
            focus_path: &[],
            focus_indicators: true,
            focus: NodeFocus::default(),
            view_id: "standalone",
            retained: None,
            retained_links: None,
            semantics: None,
            a11y_active: false,
            window_drag: false,
            stretch_parent: false,
            stretch_children: false,
            row_parent: false,
            row_children: false,
            baseline_parent: false,
            baseline_children: false,
            overlay_scope: None,
            hover_group: None,
            island: IslandContext::NONE,
        };
        Self::render_internal(node, &environment, None, "root", None)
    }

    #[must_use]
    pub fn render_retained_with_primitives(
        tree: &RetainedUiTree,
        colors: &impl ColorResolver,
        interaction: &InteractionState,
        primitives: &PrimitiveRegistry,
    ) -> AnyElement {
        match crate::CommittedSemanticFrame::from_retained(tree) {
            Ok(semantics) => Self::render_retained_with_committed_semantics(
                tree,
                &semantics,
                false,
                colors,
                interaction,
                primitives,
            ),
            Err(error) => div()
                .child(format!("Invalid accessibility semantics: {error}"))
                .into_any_element(),
        }
    }

    fn render_retained_with_committed_semantics(
        tree: &RetainedUiTree,
        semantics: &crate::CommittedSemanticFrame,
        a11y_active: bool,
        colors: &impl ColorResolver,
        interaction: &InteractionState,
        primitives: &PrimitiveRegistry,
    ) -> AnyElement {
        let overlays = WindowOverlayCoordinator::default();
        let interactions = crate::interaction::WindowInteractionCoordinator::default();
        let motions = BTreeMap::new();
        let signals = crate::SignalRegistry::new();
        let geometry = crate::GeometryRegistry::new();
        let pointer_capture = crate::PointerCaptureRegistry::new();
        let focus_handles = BTreeMap::new();
        let scroll_handles = BTreeMap::new();
        let scroll_anchors = BTreeMap::new();
        let virtual_requests = crate::VirtualRequestRegistry::new();
        let text_selection = TextSelectionRegistry::default();
        let environment = RenderEnvironment {
            now: Instant::now(),
            clock: &crate::RuntimeClock::default(),
            motion_preference: crate::MotionPreference::Normal,
            motion_quality: crate::MotionQuality::High,
            colors,
            theme_scopes: None,
            local_theme: None,
            theme_text_pending: false,
            interaction,
            primitives,
            dispatcher: None,
            assets: None,
            overlays: &overlays,
            interactions: &interactions,
            motions: &motions,
            number_motion: None,
            signals: &signals,
            geometry: &geometry,
            table_resize_viewport: None,
            pointer_capture: &pointer_capture,
            focus_handles: &focus_handles,
            focus_owners: &focus_handles,
            scroll_handles: &scroll_handles,
            scroll_anchors: &scroll_anchors,
            wheel_parents: &[],
            key_captures: &[],
            intrinsic_size: None,
            virtual_requests: &virtual_requests,
            text_selection: &text_selection,
            host_focus: None,
            direction: TextDirection::LeftToRight,
            locale: "en",
            number: None,
            ambient_text_color: None,
            environment: colors.environment(),
            inherited_disabled: false,
            inline_projection: None,
            focus_path: &[],
            focus_indicators: true,
            focus: NodeFocus::default(),
            view_id: "standalone",
            retained: Some(tree),
            retained_links: None,
            semantics: Some(semantics),
            a11y_active,
            window_drag: false,
            stretch_parent: false,
            stretch_children: false,
            row_parent: false,
            row_children: false,
            baseline_parent: false,
            baseline_children: false,
            overlay_scope: None,
            hover_group: None,
            island: IslandContext::NONE,
        };
        tree.root().map_or_else(
            || {
                div()
                    .child("Retained UI tree has no root")
                    .into_any_element()
            },
            |root| Self::render_internal(root, &environment, None, "root", tree.root_id()),
        )
    }

    #[must_use]
    pub fn render_retained_with_dispatcher(
        tree: &RetainedUiTree,
        colors: &impl ColorResolver,
        interaction: &InteractionState,
        primitives: &PrimitiveRegistry,
        dispatcher: &NodeEventDispatcher,
    ) -> AnyElement {
        let semantics = match crate::CommittedSemanticFrame::from_retained(tree) {
            Ok(semantics) => semantics,
            Err(error) => {
                return div()
                    .child(format!("Invalid accessibility semantics: {error}"))
                    .into_any_element();
            }
        };
        let overlays = WindowOverlayCoordinator::default();
        let interactions = crate::interaction::WindowInteractionCoordinator::default();
        let motions = BTreeMap::new();
        let signals = crate::SignalRegistry::new();
        let geometry = crate::GeometryRegistry::new();
        let pointer_capture = crate::PointerCaptureRegistry::new();
        let focus_handles = BTreeMap::new();
        let scroll_handles = BTreeMap::new();
        let scroll_anchors = BTreeMap::new();
        let virtual_requests = crate::VirtualRequestRegistry::new();
        let text_selection = TextSelectionRegistry::default();
        let environment = RenderEnvironment {
            now: Instant::now(),
            clock: &crate::RuntimeClock::default(),
            motion_preference: crate::MotionPreference::Normal,
            motion_quality: crate::MotionQuality::High,
            colors,
            theme_scopes: None,
            local_theme: None,
            theme_text_pending: false,
            interaction,
            primitives,
            dispatcher: Some(dispatcher),
            assets: None,
            overlays: &overlays,
            interactions: &interactions,
            motions: &motions,
            number_motion: None,
            signals: &signals,
            geometry: &geometry,
            table_resize_viewport: None,
            pointer_capture: &pointer_capture,
            focus_handles: &focus_handles,
            focus_owners: &focus_handles,
            scroll_handles: &scroll_handles,
            scroll_anchors: &scroll_anchors,
            wheel_parents: &[],
            key_captures: &[],
            intrinsic_size: None,
            virtual_requests: &virtual_requests,
            text_selection: &text_selection,
            host_focus: None,
            direction: TextDirection::LeftToRight,
            locale: "en",
            number: None,
            ambient_text_color: None,
            environment: colors.environment(),
            inherited_disabled: false,
            inline_projection: None,
            focus_path: &[],
            focus_indicators: true,
            focus: NodeFocus::default(),
            view_id: "standalone",
            retained: Some(tree),
            retained_links: None,
            semantics: Some(&semantics),
            a11y_active: false,
            window_drag: false,
            stretch_parent: false,
            stretch_children: false,
            row_parent: false,
            row_children: false,
            baseline_parent: false,
            baseline_children: false,
            overlay_scope: None,
            hover_group: None,
            island: IslandContext::NONE,
        };
        tree.root().map_or_else(
            || {
                div()
                    .child("Retained UI tree has no root")
                    .into_any_element()
            },
            |root| Self::render_internal(root, &environment, None, "root", tree.root_id()),
        )
    }

    #[must_use]
    pub fn render_with_dispatcher(
        node: &UiNode,
        colors: &impl ColorResolver,
        interaction: &InteractionState,
        primitives: &PrimitiveRegistry,
        dispatcher: &NodeEventDispatcher,
    ) -> AnyElement {
        let overlays = WindowOverlayCoordinator::default();
        let interactions = crate::interaction::WindowInteractionCoordinator::default();
        let motions = BTreeMap::new();
        let signals = crate::SignalRegistry::new();
        let geometry = crate::GeometryRegistry::new();
        let pointer_capture = crate::PointerCaptureRegistry::new();
        let focus_handles = BTreeMap::new();
        let scroll_handles = BTreeMap::new();
        let scroll_anchors = BTreeMap::new();
        let virtual_requests = crate::VirtualRequestRegistry::new();
        let text_selection = TextSelectionRegistry::default();
        let environment = RenderEnvironment {
            now: Instant::now(),
            clock: &crate::RuntimeClock::default(),
            motion_preference: crate::MotionPreference::Normal,
            motion_quality: crate::MotionQuality::High,
            colors,
            theme_scopes: None,
            local_theme: None,
            theme_text_pending: false,
            interaction,
            primitives,
            dispatcher: Some(dispatcher),
            assets: None,
            overlays: &overlays,
            interactions: &interactions,
            motions: &motions,
            number_motion: None,
            signals: &signals,
            geometry: &geometry,
            table_resize_viewport: None,
            pointer_capture: &pointer_capture,
            focus_handles: &focus_handles,
            focus_owners: &focus_handles,
            scroll_handles: &scroll_handles,
            scroll_anchors: &scroll_anchors,
            wheel_parents: &[],
            key_captures: &[],
            intrinsic_size: None,
            virtual_requests: &virtual_requests,
            text_selection: &text_selection,
            host_focus: None,
            direction: TextDirection::LeftToRight,
            locale: "en",
            number: None,
            ambient_text_color: None,
            environment: colors.environment(),
            inherited_disabled: false,
            inline_projection: None,
            focus_path: &[],
            focus_indicators: true,
            focus: NodeFocus::default(),
            view_id: "standalone",
            retained: None,
            retained_links: None,
            semantics: None,
            a11y_active: false,
            window_drag: false,
            stretch_parent: false,
            stretch_children: false,
            row_parent: false,
            row_children: false,
            baseline_parent: false,
            baseline_children: false,
            overlay_scope: None,
            hover_group: None,
            island: IslandContext::NONE,
        };
        Self::render_internal(node, &environment, None, "root", None)
    }

    #[must_use]
    pub fn render_with_runtime(
        node: &UiNode,
        colors: &impl ColorResolver,
        interaction: &InteractionState,
        primitives: &PrimitiveRegistry,
        assets: &AssetRegistry,
        dispatcher: &NodeEventDispatcher,
    ) -> AnyElement {
        let overlays = WindowOverlayCoordinator::default();
        let interactions = crate::interaction::WindowInteractionCoordinator::default();
        let motions = BTreeMap::new();
        let signals = crate::SignalRegistry::new();
        let geometry = crate::GeometryRegistry::new();
        let pointer_capture = crate::PointerCaptureRegistry::new();
        let focus_handles = BTreeMap::new();
        let scroll_handles = BTreeMap::new();
        let scroll_anchors = BTreeMap::new();
        let virtual_requests = crate::VirtualRequestRegistry::new();
        let text_selection = TextSelectionRegistry::default();
        let resources = WindowRenderResources {
            theme_scopes: None,
            now: Instant::now(),
            clock: &crate::RuntimeClock::default(),
            motion_preference: crate::MotionPreference::Normal,
            motion_quality: crate::MotionQuality::High,
            assets,
            dispatcher,
            overlays: &overlays,
            interactions: &interactions,
            motions: &motions,
            number_motion: None,
            signals: &signals,
            geometry: &geometry,
            table_resize_viewport: None,
            pointer_capture: &pointer_capture,
            focus_handles: &focus_handles,
            focus_owners: &focus_handles,
            scroll_handles: &scroll_handles,
            scroll_anchors: &scroll_anchors,
            wheel_parents: &[],
            key_captures: &[],
            intrinsic_size: None,
            virtual_requests: &virtual_requests,
            text_selection: &text_selection,
            host_focus: None,
            direction: TextDirection::LeftToRight,
            locale: "en",
            number: None,
            ambient_text_color: None,
            environment: colors.environment(),
            inherited_disabled: false,
            focus_path: &[],
            focus_indicators: true,
            owner_focused: false,
            root_path: "root",
            view_id: "standalone",
            semantics: &crate::CommittedSemanticFrame::default(),
            a11y_active: false,
            window_drag: false,
            islands: None,
        };
        Self::render_with_window_runtime(node, colors, interaction, primitives, &resources)
    }

    pub(crate) fn render_with_window_runtime(
        node: &UiNode,
        colors: &impl ColorResolver,
        interaction: &InteractionState,
        primitives: &PrimitiveRegistry,
        resources: &WindowRenderResources<'_>,
    ) -> AnyElement {
        Self::render_subtree_with_window_runtime(
            node,
            colors,
            interaction,
            primitives,
            resources,
            resources.root_path,
        )
    }

    pub(crate) fn render_retained_with_window_runtime(
        tree: &RetainedUiTree,
        colors: &impl ColorResolver,
        interaction: &InteractionState,
        primitives: &PrimitiveRegistry,
        resources: &WindowRenderResources<'_>,
    ) -> AnyElement {
        let environment = RenderEnvironment {
            now: resources.now,
            clock: resources.clock,
            motion_preference: resources.motion_preference,
            motion_quality: resources.motion_quality,
            colors,
            theme_scopes: resources.theme_scopes,
            local_theme: None,
            theme_text_pending: false,
            interaction,
            primitives,
            dispatcher: Some(resources.dispatcher),
            assets: Some(resources.assets),
            overlays: resources.overlays,
            interactions: resources.interactions,
            motions: resources.motions,
            number_motion: resources.number_motion,
            signals: resources.signals,
            geometry: resources.geometry,
            table_resize_viewport: resources.table_resize_viewport,
            pointer_capture: resources.pointer_capture,
            focus_handles: resources.focus_handles,
            focus_owners: resources.focus_owners,
            scroll_handles: resources.scroll_handles,
            scroll_anchors: resources.scroll_anchors,
            wheel_parents: resources.wheel_parents,
            key_captures: resources.key_captures,
            intrinsic_size: resources.intrinsic_size,
            virtual_requests: resources.virtual_requests,
            text_selection: resources.text_selection,
            host_focus: resources.host_focus,
            direction: resources.direction,
            locale: resources.locale,
            number: resources.number,
            ambient_text_color: resources.ambient_text_color,
            environment: colors
                .environment()
                .with_all(resources.environment.iter())
                .unwrap_or(resources.environment),
            inherited_disabled: resources.inherited_disabled,
            inline_projection: None,
            focus_path: resources.focus_path,
            focus_indicators: resources.focus_indicators,
            focus: NodeFocus {
                owner: resources.owner_focused,
                within: false,
            },
            view_id: resources.view_id,
            retained: Some(tree),
            retained_links: None,
            semantics: Some(resources.semantics),
            a11y_active: resources.a11y_active,
            window_drag: resources.window_drag,
            stretch_parent: false,
            stretch_children: false,
            row_parent: false,
            row_children: false,
            baseline_parent: false,
            baseline_children: false,
            overlay_scope: None,
            hover_group: None,
            island: IslandContext {
                islands: resources.islands,
                width_anchor: resources.islands.and_then(|islands| islands.root_anchor),
                block_parent: true,
                ..IslandContext::NONE
            },
        };
        tree.root().map_or_else(
            || {
                div()
                    .child("Retained UI tree has no root")
                    .into_any_element()
            },
            |root| {
                Self::render_internal(
                    root,
                    &environment,
                    None,
                    resources.root_path,
                    tree.root_id(),
                )
            },
        )
    }

    pub(crate) fn render_subtree_with_window_runtime(
        node: &UiNode,
        colors: &impl ColorResolver,
        interaction: &InteractionState,
        primitives: &PrimitiveRegistry,
        resources: &WindowRenderResources<'_>,
        path: &str,
    ) -> AnyElement {
        let environment = RenderEnvironment {
            now: resources.now,
            clock: resources.clock,
            motion_preference: resources.motion_preference,
            motion_quality: resources.motion_quality,
            colors,
            theme_scopes: resources.theme_scopes,
            local_theme: None,
            theme_text_pending: false,
            interaction,
            primitives,
            dispatcher: Some(resources.dispatcher),
            assets: Some(resources.assets),
            overlays: resources.overlays,
            interactions: resources.interactions,
            motions: resources.motions,
            number_motion: resources.number_motion,
            signals: resources.signals,
            geometry: resources.geometry,
            table_resize_viewport: resources.table_resize_viewport,
            pointer_capture: resources.pointer_capture,
            focus_handles: resources.focus_handles,
            focus_owners: resources.focus_owners,
            scroll_handles: resources.scroll_handles,
            scroll_anchors: resources.scroll_anchors,
            wheel_parents: resources.wheel_parents,
            key_captures: resources.key_captures,
            intrinsic_size: resources.intrinsic_size,
            virtual_requests: resources.virtual_requests,
            text_selection: resources.text_selection,
            host_focus: resources.host_focus,
            direction: resources.direction,
            locale: resources.locale,
            number: resources.number,
            ambient_text_color: resources.ambient_text_color,
            environment: colors
                .environment()
                .with_all(resources.environment.iter())
                .unwrap_or(resources.environment),
            inherited_disabled: resources.inherited_disabled,
            inline_projection: None,
            focus_path: resources.focus_path,
            focus_indicators: resources.focus_indicators,
            focus: NodeFocus {
                owner: resources.owner_focused,
                within: false,
            },
            view_id: resources.view_id,
            retained: None,
            retained_links: None,
            semantics: Some(resources.semantics),
            a11y_active: resources.a11y_active,
            window_drag: resources.window_drag,
            stretch_parent: false,
            stretch_children: false,
            row_parent: false,
            row_children: false,
            baseline_parent: false,
            baseline_children: false,
            overlay_scope: None,
            hover_group: None,
            island: IslandContext::NONE,
        };
        Self::render_internal(node, &environment, None, path, None)
    }

    pub(crate) fn render_subtree_with_window_runtime_at(
        node: &UiNode,
        colors: &impl ColorResolver,
        interaction: &InteractionState,
        primitives: &PrimitiveRegistry,
        resources: &WindowRenderResources<'_>,
        path: &str,
        retained: RetainedSubtree<'_>,
    ) -> AnyElement {
        let environment = RenderEnvironment {
            now: resources.now,
            clock: resources.clock,
            motion_preference: resources.motion_preference,
            motion_quality: resources.motion_quality,
            colors,
            theme_scopes: resources.theme_scopes,
            local_theme: None,
            theme_text_pending: false,
            interaction,
            primitives,
            dispatcher: Some(resources.dispatcher),
            assets: Some(resources.assets),
            overlays: resources.overlays,
            interactions: resources.interactions,
            motions: resources.motions,
            number_motion: resources.number_motion,
            signals: resources.signals,
            geometry: resources.geometry,
            table_resize_viewport: resources.table_resize_viewport,
            pointer_capture: resources.pointer_capture,
            focus_handles: resources.focus_handles,
            focus_owners: resources.focus_owners,
            scroll_handles: resources.scroll_handles,
            scroll_anchors: resources.scroll_anchors,
            wheel_parents: resources.wheel_parents,
            key_captures: resources.key_captures,
            intrinsic_size: resources.intrinsic_size,
            virtual_requests: resources.virtual_requests,
            text_selection: resources.text_selection,
            host_focus: resources.host_focus,
            direction: resources.direction,
            locale: resources.locale,
            number: resources.number,
            ambient_text_color: resources.ambient_text_color,
            environment: colors
                .environment()
                .with_all(resources.environment.iter())
                .unwrap_or(resources.environment),
            inherited_disabled: resources.inherited_disabled,
            inline_projection: None,
            focus_path: resources.focus_path,
            focus_indicators: resources.focus_indicators,
            focus: NodeFocus {
                owner: resources.owner_focused,
                within: false,
            },
            view_id: resources.view_id,
            retained: None,
            retained_links: Some(retained.links),
            semantics: Some(resources.semantics),
            a11y_active: resources.a11y_active,
            window_drag: resources.window_drag,
            stretch_parent: false,
            stretch_children: false,
            row_parent: false,
            row_children: false,
            baseline_parent: false,
            baseline_children: false,
            overlay_scope: None,
            hover_group: None,
            island: IslandContext::NONE,
        };
        Self::render_internal(node, &environment, None, path, retained.root)
    }

    /// A cache island's root, rendered with what it inherits from its place
    /// in the view: in its place when `root_width` is `None`, and as the root
    /// of a cached view laid out at that width otherwise.
    pub(crate) fn render_island_root(
        tree: &RetainedUiTree,
        colors: &impl ColorResolver,
        primitives: &PrimitiveRegistry,
        resources: &WindowRenderResources<'_>,
        capture: &crate::island::IslandCapture,
        root_width: Option<Pixels>,
    ) -> AnyElement {
        let inherited = capture.inherited;
        let interaction = InteractionState::default();
        let environment = RenderEnvironment {
            now: resources.now,
            clock: resources.clock,
            motion_preference: resources.motion_preference,
            motion_quality: resources.motion_quality,
            colors,
            theme_scopes: resources.theme_scopes,
            local_theme: inherited
                .local_theme
                .and_then(|index| resources.theme_scopes?.by_index(index))
                .map(|(_, theme)| theme),
            theme_text_pending: false,
            interaction: &interaction,
            primitives,
            dispatcher: Some(resources.dispatcher),
            assets: Some(resources.assets),
            overlays: resources.overlays,
            interactions: resources.interactions,
            motions: resources.motions,
            number_motion: resources.number_motion,
            signals: resources.signals,
            geometry: resources.geometry,
            table_resize_viewport: resources.table_resize_viewport,
            pointer_capture: resources.pointer_capture,
            focus_handles: resources.focus_handles,
            focus_owners: resources.focus_owners,
            scroll_handles: resources.scroll_handles,
            scroll_anchors: resources.scroll_anchors,
            wheel_parents: &[],
            key_captures: &[],
            intrinsic_size: None,
            virtual_requests: resources.virtual_requests,
            text_selection: resources.text_selection,
            host_focus: resources.host_focus,
            direction: inherited.direction,
            locale: resources.locale,
            number: resources.number,
            ambient_text_color: inherited.ambient_text_color,
            environment: inherited.environment,
            inherited_disabled: inherited.inherited_disabled,
            inline_projection: None,
            focus_path: resources.focus_path,
            focus_indicators: resources.focus_indicators,
            // The root finds whether focus is within it from the focus path.
            focus: NodeFocus {
                owner: inherited.focus_owner,
                within: false,
            },
            view_id: resources.view_id,
            retained: Some(tree),
            retained_links: None,
            semantics: Some(resources.semantics),
            a11y_active: resources.a11y_active,
            window_drag: resources.window_drag,
            stretch_parent: inherited.stretch_parent,
            stretch_children: false,
            row_parent: inherited.row_parent,
            row_children: false,
            baseline_parent: false,
            baseline_children: false,
            overlay_scope: None,
            hover_group: inherited.hover_group,
            island: IslandContext {
                islands: None,
                opacity: f32::from_bits(inherited.opacity_bits),
                invisible: false,
                width_anchor: None,
                parent_flex_column: true,
                root_width: root_width.map(|width| (capture.root, width)),
                block_parent: false,
                row_room: None,
                room: inherited.room,
            },
        };
        Self::render_internal(
            &capture.node,
            &environment,
            None,
            &capture.path,
            Some(capture.root),
        )
    }

    #[allow(clippy::too_many_lines)]
    fn render_internal<C: ColorResolver>(
        node: &UiNode,
        environment: &RenderEnvironment<'_, C>,
        boundary_fallback: Option<&UiNode>,
        path: &str,
        retained_id: Option<NodeId>,
    ) -> AnyElement {
        // Do not build hidden descendants: display:none still lets GPUI's
        // scroll prepaint clamp a tracked offset to its zero-size content.
        // The accepted retained tree and primitive registry keep ownership.
        if node.attributes().get(crate::retained_page::PAGE_VISIBLE) == Some(&UiValue::Bool(false))
        {
            return div().hidden().into_any_element();
        }
        let styled_node = if let UiNodeKind::Custom { primitive } = node.kind() {
            match primitive_render_defaults(
                node,
                primitive,
                environment.primitives,
                environment.inherited_disabled || is_disabled(node),
            ) {
                Ok(node) => node,
                Err(error) => {
                    return crate::primitive::primitive_error_element(
                        &error,
                        boundary_fallback.cloned(),
                        environment.primitives,
                    );
                }
            }
        } else {
            None
        };
        let node = styled_node.as_deref().unwrap_or(node);
        let node_environment = environment
            .with_node_scope(node)
            .with_focus_scope(node, retained_id);
        // A scroll container puts itself in front of its ancestors' wheel
        // chain; every other node passes the chain on as it is.
        let mut wheel_parents = std::borrow::Cow::Borrowed(node_environment.wheel_parents);
        if node_scrollable(node)
            && let Some(id) = retained_id
            && let Some(handle) = environment.scroll_handles.get(&id)
        {
            wheel_parents.to_mut().insert(
                0,
                crate::scrollbar::ScrollWheelSource::new(
                    handle.clone(),
                    (
                        matches!(node.style().base.overflow_x, Some(OverflowMode::Scroll)),
                        matches!(node.style().base.overflow_y, Some(OverflowMode::Scroll)),
                    ),
                    node.attributes().get("translate_wheel") == Some(&UiValue::Bool(true)),
                )
                .with_retained_viewport(environment.geometry, Some(id)),
            );
        }
        // A node with capture-phase key handlers joins the route its native
        // descendants run before their own key bindings.
        let mut key_captures = std::borrow::Cow::Borrowed(node_environment.key_captures);
        let disabled = node_environment.inherited_disabled;
        let handlers = key_handler_bindings(node, disabled);
        if handlers.values().any(|(bindings, _)| {
            bindings
                .iter()
                .any(|binding| binding.phase() == crate::EventPhase::Capture)
        }) {
            key_captures.to_mut().push(KeyCaptureScope {
                handlers: Rc::new(handlers),
                target: EventTargetContext::new(retained_id, environment.geometry.clone()),
                dispatcher: environment.dispatcher.cloned(),
                direction: node_environment.direction,
            });
        }
        let node_environment = RenderEnvironment {
            wheel_parents: &wheel_parents,
            key_captures: &key_captures,
            ..node_environment
        };
        let environment = &node_environment;
        if let Some(table) = render_table_layout(node, environment, path, retained_id) {
            return table;
        }
        let local_interaction = scoped_interaction(environment);
        let mut animation = if environment.motions.is_empty() {
            NodeMotionValues::default()
        } else {
            let motion_path = retained_id.map_or_else(
                || path.to_owned(),
                |node| crate::motion::retained_node_path(path, node),
            );
            node_motion(environment.motions, &motion_path)
        };
        if let Some(retained_id) = retained_id {
            environment
                .geometry
                .retain_motion_progress_bindings(retained_id, node.progress_motions());
            for binding in node.progress_motions() {
                let value = environment
                    .geometry
                    .motion_progress(retained_id, binding)
                    .unwrap_or_else(|| crate::motion::sample_progress_source(&binding.source, 0.));
                animation.set(binding.property(), value);
            }
        }
        if let Some(binding) = node.number_motion_binding() {
            use crate::number_motion::NumberProjection;
            let frame = environment.number_motion;
            match binding.projection {
                NumberProjection::Partition(_) => {
                    animation.partition = frame.and_then(|frame| frame.resolve_partition(binding));
                }
                NumberProjection::WidthFraction(_) => {
                    animation.width = frame
                        .and_then(|frame| frame.resolve(binding))
                        .map(SampledWidth::ParentFraction);
                }
                NumberProjection::FlexShare(_) => {
                    animation.flex_share = frame.and_then(|frame| frame.resolve(binding));
                }
                NumberProjection::StripHint(hint) => {
                    let fraction = frame
                        .and_then(|frame| frame.resolve(binding))
                        .unwrap_or_else(|| hint.fallback());
                    let direction = if environment.direction == TextDirection::RightToLeft {
                        -1.0
                    } else {
                        1.0
                    };
                    let shift = f64_to_f32(fraction * direction);
                    animation.strip_hint_shift = Some(shift);
                    animation.translate_fraction.x += shift;
                }
                _ => animation.number_value = frame.and_then(|frame| frame.resolve(binding)),
            }
        }
        let signals = node_signals(environment.signals, node);
        if matches!(node.kind(), UiNodeKind::Canvas { .. }) {
            apply_canvas_signal_transform(&mut animation, &signals);
            if let Some(retained_id) = retained_id {
                environment
                    .geometry
                    .update_canvas_transform(retained_id, animation.canvas_transform());
            }
        }
        let owns_visible_focus = environment.focus_indicators
            && retained_id.is_some_and(|id| environment.focus_path.first() == Some(&id));
        let peak = node
            .canvas_peak_binding()
            .map(|binding| binding.sample(animation.path_progress.unwrap_or(1.0)));
        let (mut resolved_style, hit_test) = resolve_node_style(
            node,
            environment,
            &local_interaction,
            retained_id,
            &animation,
            &signals,
        );
        if let Some((_, Some(paint))) = peak {
            resolved_style.text_color = Some(paint.foreground.clone());
            resolved_style.inherit_text_color = None;
            if let Some(paper) = &paint.background {
                resolved_style.background =
                    Some(Box::new(crate::BackgroundFill::Solid(paper.clone().into())));
            }
        }
        let mut local_environment = environment.below(&resolved_style);
        if node.style().hover.is_some() && retained_id.is_some() {
            local_environment.hover_group = retained_id;
        }
        local_environment.island = IslandContext {
            islands: environment.island.islands,
            opacity: environment.island.opacity
                * f64_to_f32(resolved_style.opacity.unwrap_or(1.0).clamp(0.0, 1.0))
                * f64_to_f32(
                    signals
                        .opacity
                        .or(animation.opacity)
                        .unwrap_or(1.0)
                        .clamp(0.0, 1.0),
                ),
            invisible: environment.island.invisible || resolved_style.visible == Some(false),
            width_anchor: content_width_anchor(&resolved_style, environment),
            parent_flex_column: is_flex_column(&resolved_style),
            root_width: None,
            block_parent: false,
            row_room: content_width_anchor(&resolved_style, environment)
                .and_then(|anchor| row_room(node, &resolved_style, anchor, environment.signals)),
            room: None,
        };
        let (element, focus_handle) = prepare_node_element(
            node,
            &resolved_style,
            environment,
            retained_id,
            &animation,
            &signals,
        );
        let element =
            bind_presented_paint(element, node, path, retained_id, environment, &animation);
        let populated = Self::populate_with_interactions(
            element,
            node,
            (&resolved_style, hit_test),
            &local_environment,
            boundary_fallback,
            path,
            retained_id,
            &animation,
        );
        let populated = if environment.focus_indicators
            && !environment.inherited_disabled
            && focus_ring_visible(node.style(), &local_interaction, owns_visible_focus)
            && resolved_style.visible != Some(false)
            && let Some(ring) = &resolved_style.focus_ring
        {
            crate::focus_ring::FocusRingElement::wrap(
                populated,
                ring,
                &resolved_style.radii,
                &environment.resolver(),
                environment.direction,
                f64_to_f32(
                    node.style()
                        .focus
                        .as_ref()
                        .filter(|_| owns_visible_focus)
                        .and_then(|focus| focus.opacity)
                        .or(signals
                            .opacity
                            .or(animation.opacity)
                            .or(resolved_style.opacity))
                        .unwrap_or(1.0)
                        .clamp(0.0, 1.0),
                ),
            )
        } else {
            populated
        };
        let translate_x = signals
            .translate_x
            .or(animation.translate_x)
            .or(resolved_style.translate_x);
        let translate_y = signals
            .translate_y
            .or(animation.translate_y)
            .or(resolved_style.translate_y);
        let peak = peak.map(|(point, _)| point);
        let translate_x = peak
            .map(|[x, _]| x + translate_x.unwrap_or(0.))
            .or(translate_x);
        let translate_y = peak
            .map(|[_, y]| y + translate_y.unwrap_or(0.))
            .or(translate_y);
        let translate_fraction = animation.translate_fraction;
        let affine = if matches!(node.kind(), UiNodeKind::Canvas { .. }) {
            resolved_style.transform
        } else {
            animation.element_transform(resolved_style.transform, &signals)
        }
        .filter(|spec| !spec.is_identity());
        let element = translated(
            crate::element_transform::transform(populated, affine),
            translate_x,
            translate_y,
            translate_fraction,
        );
        let layout_motion = layout_motion_spec(node, environment.now);
        let progress_motions = node.progress_motions().to_vec();
        match retained_id {
            Some(retained) => GeometryTrackedElement {
                child: Some(element),
                node: retained,
                hit_area: node.element_ref().is_some(),
                repeat_press: (resolved_style.visible != Some(false))
                    .then(|| repeat_press_owner(node, retained, &local_environment))
                    .flatten().map(|owner| (environment.interactions.clone(), owner)),
                canvas: matches!(node.kind(), UiNodeKind::Canvas { .. }),
                registry: environment.geometry.clone(),
                translate_x: translate_x.unwrap_or(0.0),
                translate_y: translate_y.unwrap_or(0.0),
                translate_fraction,
                affine,
                layout_motion,
                size_motion: layout_size_binding(node, &resolved_style, path, retained, environment),
                signal_motion_targets: progress_motions.iter().filter_map(|binding| {
                    let trigger = binding.signal_trigger.as_ref()?;
                    let active = matches!(environment.signals.read(&trigger.signal),
                        Ok(crate::SignalValue::String(state)) if trigger.active_states.contains(&state));
                    Some((binding.property(), active))
                }).collect(),
                // Only scroll progress reads the scroll containers above.
                scroll_handles: if progress_motions.is_empty() {
                    Vec::new()
                } else {
                    scroll_handles_for_node(
                        environment.retained,
                        retained_id,
                        environment.scroll_handles,
                    )
                },
                progress_motions,
                press_motion_enabled: !environment.inherited_disabled,
                focus_handle,
                now: environment.now,
                motion_preference: environment.motion_preference,
            }
            .into_any_element(),
            None => element,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn populate_with_interactions<C: ColorResolver>(
        element: Div,
        node: &UiNode,
        (resolved_style, hit_test): (&StyleProperties, Option<HitTestBehavior>),
        environment: &RenderEnvironment<'_, C>,
        boundary_fallback: Option<&UiNode>,
        path: &str,
        retained_id: Option<NodeId>,
        motion: &NodeMotionValues,
    ) -> AnyElement {
        // The interaction wrapper is built in its own frame, which is gone
        // before the children render: the recursion carries only this frame.
        let inherited_text = !environment.inherited_disabled
            && [
                node.style().hover.as_ref(),
                node.style().active.as_ref(),
                node.style().focus.as_ref(),
                node.style().group_hover.as_ref(),
            ]
            .into_iter()
            .flatten()
            .any(|style| style.inherit_text_color == Some(true));
        match Self::wrap_interactions(
            element,
            node,
            environment,
            path,
            retained_id,
            hit_test,
            inherited_text,
            resolved_style,
        ) {
            Wrapped::Interactive(element) => Self::populate(
                element,
                node,
                resolved_style,
                environment,
                boundary_fallback,
                path,
                retained_id,
                motion,
            ),
            Wrapped::Plain(element) => Self::populate(
                element,
                node,
                resolved_style,
                environment,
                boundary_fallback,
                path,
                retained_id,
                motion,
            ),
            Wrapped::Inherited(element) => Self::populate(
                element,
                node,
                resolved_style,
                environment,
                boundary_fallback,
                path,
                retained_id,
                motion,
            ),
        }
    }

    /// Attach the node's handlers, focus and semantics, or return the element
    /// unchanged when the node needs no interaction wrapper.
    #[inline(never)]
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn wrap_interactions<C: ColorResolver>(
        element: Div,
        node: &UiNode,
        environment: &RenderEnvironment<'_, C>,
        path: &str,
        retained_id: Option<NodeId>,
        hit_test: Option<HitTestBehavior>,
        inherited_text: bool,
        resolved_style: &StyleProperties,
    ) -> Wrapped {
        let disabled = environment.inherited_disabled;
        #[cfg(not(feature = "vendor-gpui"))]
        let contextual = PublicContextualPaint::from_style(resolved_style);
        #[cfg(not(feature = "vendor-gpui"))]
        let public_motion = retained_id.and_then(|owner| {
            let mut transition = crate::paint_motion::transition(node)?;
            // The public painter submits colors, never isolated group effects.
            transition.group_effects = false;
            Some(crate::inherited_text::public_paint::Binding {
                path: crate::motion::retained_node_path(path, owner),
                owner,
                transition,
                driver: environment.dispatcher?.paint_motion.clone()?,
                text_sample: environment.dispatcher?.paint_text_sample.clone()?,
                now: environment.now,
            })
        });
        #[cfg(not(feature = "vendor-gpui"))]
        let native_motion = public_motion.is_some();
        #[cfg(feature = "vendor-gpui")]
        let native_motion = false;
        #[cfg(not(feature = "vendor-gpui"))]
        let contextual_paint = contextual.is_present();
        #[cfg(feature = "vendor-gpui")]
        let contextual_paint = {
            let _ = resolved_style;
            false
        };
        let repeat_owner = retained_id.and_then(|id| repeat_press_owner(node, id, environment));
        let repeat_pressed = repeat_owner
            .as_ref()
            .is_some_and(|owner| environment.interactions.is_active(owner));
        let click = (!disabled && !node.event_handlers("click").is_empty()).then(|| {
            (
                node.event_handlers("click").to_vec(),
                node.node_payload("click").cloned().unwrap_or(UiValue::Null),
            )
        });
        let hover = (!disabled && !node.event_handlers("hover_change").is_empty()).then(|| {
            (
                node.event_handlers("hover_change").to_vec(),
                node.node_payload("hover_change").cloned(),
            )
        });
        let key_handlers = key_handler_bindings(node, disabled);
        let semantic = (!native_editor_owns_semantics(node))
            .then(|| native_semantics(environment, retained_id))
            .flatten();
        let needs = u8::from(click.is_some())
            | u8::from(hover.is_some()) << 1
            | u8::from(!key_handlers.is_empty()) << 2
            | u8::from(hit_test.is_some()) << 3
            | u8::from(node.progress_motions().iter().any(|binding| {
                matches!(
                    binding.driver,
                    crate::MotionProgressDriver::Hover
                        | crate::MotionProgressDriver::Press
                        | crate::MotionProgressDriver::Focus
                )
            })) << 4
            | u8::from(semantic.is_some()) << 5;
        // A static ElementRef can still be the target of scroll_into_view.
        // Attach its native anchor even when it has no events or focus.
        let owns_scroll_anchor =
            retained_id.is_some_and(|id| environment.scroll_anchors.contains_key(&id));
        if !contextual_paint
            && !native_motion
            && !owns_scroll_anchor
            && !node_needs_interaction_wrapper(node, needs, disabled)
        {
            return Wrapped::Plain(element);
        }

        let click_dispatcher = environment.dispatcher.cloned();
        let hover_dispatcher = environment.dispatcher.cloned();
        let keyboard_dispatcher = environment.dispatcher.cloned();
        let event_target = EventTargetContext::new(retained_id, environment.geometry.clone());
        let click_target = event_target.clone();
        let inline_projection = environment
            .inline_projection
            .map(|(frame, slot)| (frame.clone(), slot));
        let hover_target = event_target.clone();
        let keyboard_target = event_target;
        let keyboard_click = click.clone();
        let text_direction = environment.direction;
        let stable_id = interaction_element_id(retained_id, path);
        let debug_path = path.to_owned();
        let element = element
            .id(SharedString::from(stable_id))
            .debug_selector(move || debug_path.clone());
        // A disabled node keeps its resolved disabled paint; pointer states
        // must not repaint it.
        let defer_pseudo = inherited_text || native_motion;
        let element = if disabled || defer_pseudo {
            element
        } else {
            let focused =
                retained_id.is_some() && environment.focus_path.first() == retained_id.as_ref();
            apply_pseudo_backgrounds(
                element,
                node.style(),
                &environment.resolver(),
                focused,
                environment.focus_indicators,
                repeat_pressed,
                None,
            )
        };
        let element = apply_hover_group(
            element,
            node,
            retained_id,
            environment,
            disabled || defer_pseudo,
            None,
        );
        let element = apply_native_semantics(element, semantic);
        let element = apply_primitive_accessibility_actions(
            element,
            node,
            retained_id,
            semantic,
            environment,
        );
        let element = apply_hit_test(element, hit_test);
        let element = if environment.window_drag {
            apply_window_drag_area(element, node)
        } else {
            element
        };
        let ancestor_disabled = disabled && !is_disabled(node);
        let node_focus = retained_id.and_then(|id| environment.focus_handles.get(&id));
        let persistent_focus = node_focus.filter(|_| {
            !matches!(node.kind(), UiNodeKind::Overlay { .. })
                && !matches!(node.kind(), UiNodeKind::Custom { primitive }
                    if environment.primitives.uses_primary_focus(&primitive.primitive))
        });
        // Key handlers on a container that holds focusable children route keys
        // bubbling from those children (roving groups, overlay roots); only a
        // click target or a key target without focusable content is a stop.
        let implicit_tab_stop =
            click.is_some() || !key_handlers.is_empty() && !children_take_focus(node, disabled);
        let element = if native_editor_owns_semantics(node) {
            // Padding and the spare width of an intrinsic editor are part
            // of the field's pointer target, even though only the inner
            // editor participates in GPUI's focus traversal.
            let element = if !disabled
                && let UiNodeKind::Custom { primitive } = node.kind()
                && primitive.props.boolean("disabled") != Some(true)
                && primitive.props.boolean("code_verified") != Some(true)
                && let Some(focus) = node_focus.cloned()
            {
                let projection = inline_projection.clone();
                element.on_any_mouse_down(move |event, window, cx| {
                    if !window.default_prevented()
                        && projection
                            .as_ref()
                            .is_none_or(|(frame, slot)| frame.allows(*slot, event.position, window))
                    {
                        focus.focus(window, cx);
                        window.prevent_default();
                    }
                })
            } else {
                element
            };
            if node.attributes().get("tab_group") == Some(&UiValue::Bool(true)) {
                element
                    .tab_index(node_tab_index(node))
                    .tab_stop(false)
                    .tab_group()
            } else {
                element
            }
        } else {
            apply_tab_behavior(
                element,
                node,
                implicit_tab_stop,
                ancestor_disabled,
                persistent_focus,
            )
        };
        let element = apply_environment_scroll(element, node, retained_id, environment);
        // A disabled node keeps its paint, so pointer-driven motions stay put.
        let element = if disabled {
            element
        } else {
            apply_press_motion_handlers(
                element,
                retained_id,
                node.progress_motions(),
                environment.geometry,
            )
        };
        let hover_motion = retained_id
            .filter(|_| {
                !disabled
                    && node
                        .progress_motions()
                        .iter()
                        .any(|binding| binding.driver == crate::MotionProgressDriver::Hover)
            })
            .map(|node| (node, environment.geometry.clone()));
        let element = if let Some((id, owner)) = retained_id.zip(repeat_owner) {
            attach_repeat_press(element, owner, id, environment)
        } else if let Some((bindings, payload)) = click {
            element.on_click(move |event, window, cx| {
                let ClickEvent::Mouse(mouse) = event else {
                    return;
                };
                if let Some((frame, slot)) = &inline_projection
                    && (!frame.allows(*slot, mouse.down.position, window)
                        || !frame.allows(*slot, mouse.up.position, window))
                {
                    return;
                }
                let response = dispatch_ui_handlers(
                    &bindings,
                    "click",
                    &payload,
                    click_target.snapshot(),
                    window,
                    cx,
                    click_dispatcher.as_ref(),
                );
                apply_event_response(response, window, cx);
            })
        } else {
            element
        };
        let element =
            apply_hover_handler(element, hover, hover_dispatcher, hover_target, hover_motion);
        let element = if key_handlers.values().any(|(bindings, _)| {
            bindings
                .iter()
                .any(|binding| binding.phase() == crate::EventPhase::Capture)
        }) {
            let handlers = key_handlers.clone();
            let dispatcher = keyboard_dispatcher.clone();
            let target = keyboard_target.clone();
            element.capture_key_down(move |event, window, cx| {
                if let Some((bindings, payload)) =
                    key_handler_for(&handlers, &event.keystroke, text_direction)
                {
                    let response = dispatch_ui_handler_phases(
                        bindings,
                        "key",
                        &[crate::EventPhase::Capture],
                        payload,
                        EventRoute::new(target.snapshot(), dispatcher.as_ref()),
                        window,
                        cx,
                    );
                    apply_event_response(response, window, cx);
                }
            })
        } else {
            element
        };
        let element = element.on_key_down(move |event, window, cx| {
            let explicit = key_handler_for(&key_handlers, &event.keystroke, text_direction);
            let semantic = explicit.or_else(|| {
                (!event.keystroke.modifiers.modified()
                    && matches!(event.keystroke.key.as_str(), "enter" | "space"))
                .then_some(())
                .and(keyboard_click.as_ref())
            });
            if let Some((bindings, payload)) = semantic {
                let phases = if explicit.is_some() {
                    &[crate::EventPhase::Target, crate::EventPhase::Bubble][..]
                } else {
                    // Preserve the existing click fallback, rather than also
                    // firing a click or changing mouse-click phase policy.
                    &[crate::EventPhase::Target][..]
                };
                let response = dispatch_ui_handler_phases(
                    bindings,
                    "key",
                    phases,
                    payload,
                    EventRoute::new(keyboard_target.snapshot(), keyboard_dispatcher.as_ref()),
                    window,
                    cx,
                );
                apply_event_response(response, window, cx);
            }
        });
        let element = if disabled {
            element
        } else {
            apply_environment_raw_pointer(element, node, retained_id, environment)
        };
        if defer_pseudo || contextual_paint {
            let deferred_paint = (defer_pseudo && !disabled).then(|| {
                (
                    node.style().clone(),
                    OwnedColorResolver::capture(&environment.resolver()),
                    retained_id.is_some() && environment.focus_path.first() == retained_id.as_ref(),
                    environment.focus_indicators,
                    environment.hover_group.map(hover_group_name),
                )
            });
            #[cfg(not(feature = "vendor-gpui"))]
            let probe_focus = node_focus.cloned().filter(|_| {
                !native_editor_owns_semantics(node)
                    && !matches!(node.kind(), UiNodeKind::Overlay { .. })
            });
            Wrapped::Inherited(crate::inherited_text::InheritedTextElement::new(
                element,
                move |element, color| {
                    #[cfg(not(feature = "vendor-gpui"))]
                    let element = contextual.apply(element, color);
                    let inherited = inherited_text.then_some(color);
                    let paints = deferred_paint.as_ref().map(
                        |(style, colors, focused, indicators, group)| {
                            let mut paints = NodePseudoPaint::resolve(
                                style,
                                colors,
                                *focused,
                                *indicators,
                                repeat_pressed,
                            );
                            if let (Some(group), Some(props)) = (group, style.group_hover.as_ref())
                            {
                                paints.group_hover =
                                    Some((group.clone(), pseudo_paint(Some(props), colors)));
                            }
                            paints
                        },
                    );

                    #[cfg(not(feature = "vendor-gpui"))]
                    if let Some(binding) = public_motion {
                        let mut probe = div().id("paint-target");
                        if let Some(focus) = &probe_focus {
                            probe = probe.track_focus(focus);
                        }
                        let (element, probe) = if let Some(paints) = paints {
                            (
                                paints.apply(element, inherited, true),
                                paints.apply(probe, inherited, false),
                            )
                        } else {
                            (element, probe)
                        };
                        return crate::inherited_text::public_paint::ElementWithPaint {
                            element,
                            probe,
                            binding,
                        }
                        .into_any_element();
                    }
                    if let Some(paints) = paints {
                        paints.apply(element, inherited, false).into_any_element()
                    } else {
                        element.into_any_element()
                    }
                },
            ))
        } else {
            Wrapped::Interactive(element)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn populate<C: ColorResolver>(
        element: impl ParentElement + Element + Styled,
        node: &UiNode,
        resolved_style: &StyleProperties,
        environment: &RenderEnvironment<'_, C>,
        boundary_fallback: Option<&UiNode>,
        path: &str,
        retained_id: Option<NodeId>,
        motion: &NodeMotionValues,
    ) -> AnyElement {
        if let UiNodeKind::Box { children } | UiNodeKind::Fragment { children } = node.kind() {
            if let Some(prose) = render_inline_prose(
                node,
                children,
                environment,
                boundary_fallback,
                path,
                retained_id,
            ) {
                return element.child(prose).into_any_element();
            }
            let child_environment = RenderEnvironment {
                stretch_parent: environment.stretch_children,
                row_parent: environment.row_children,
                baseline_parent: environment.baseline_children,
                ..*environment
            };
            let mut children = render_flattened_children(
                children,
                &child_environment,
                boundary_fallback,
                path,
                retained_id,
            );
            if let Some(shift) = motion.strip_hint_shift
                && children.len() == 1
            {
                // Carrier moves by its full-width fraction; the hint moves
                // back by that fraction of its own measured width.
                let tip = children.pop().expect("one strip hint child");
                children.push(translated(tip, None, None, point(-shift, 0.0)));
            }
            return populate_box(
                element,
                node,
                children,
                resolved_style,
                environment,
                path,
                retained_id,
            );
        }
        Self::populate_non_container(
            element,
            node,
            resolved_style,
            environment,
            boundary_fallback,
            path,
            retained_id,
            motion,
        )
    }

    // Primitive/overlay setup holds large style and element temporaries in
    // debug builds. Keep those stack slots out of every container frame
    // that recursively renders children.
    #[inline(never)]
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn populate_non_container<C: ColorResolver>(
        element: impl ParentElement + Element + Styled,
        node: &UiNode,
        resolved_style: &StyleProperties,
        environment: &RenderEnvironment<'_, C>,
        boundary_fallback: Option<&UiNode>,
        path: &str,
        retained_id: Option<NodeId>,
        motion: &NodeMotionValues,
    ) -> AnyElement {
        match node.kind() {
            UiNodeKind::Text { text } => {
                static DEFAULT_NUMBER: std::sync::LazyLock<crate::NumberMetadata> =
                    std::sync::LazyLock::new(crate::NumberMetadata::default);
                let sampled = motion.number_value.and_then(|value| {
                    crate::locale::NumberTextFormat::from_attributes(node.attributes())?
                        .format(value, environment.number.unwrap_or(&DEFAULT_NUMBER))
                        .ok()
                });
                render_text_node(
                    element,
                    node,
                    sampled.as_deref().unwrap_or(text.as_str()),
                    resolved_style,
                    environment,
                    path,
                    retained_id,
                )
            }
            UiNodeKind::RichText { text, spans } => {
                let styled = render_wrap_exclusion(
                    styled_text(
                        text.as_str(),
                        spans,
                        &environment.resolver(),
                        environment.motions,
                        &retained_id.map_or_else(
                            || path.to_owned(),
                            |node| crate::motion::retained_node_path(path, node),
                        ),
                    ),
                    node,
                );
                if let Some((projection, None)) = environment.inline_projection {
                    element
                        .child(InlineSource {
                            text: styled,
                            source: SharedString::from(text.as_str().to_owned()),
                            projection: projection.clone(),
                            hover: projection.hover_underlines(spans, &environment.resolver()),
                        })
                        .into_any_element()
                } else if let Some(capture) =
                    TextAnchorCapture::new(node, retained_id, environment.geometry)
                {
                    element
                        .child(AnchoredText {
                            text: styled,
                            capture,
                        })
                        .into_any_element()
                } else {
                    element.child(styled).into_any_element()
                }
            }
            UiNodeKind::Canvas { scene } => render_canvas(
                element,
                scene,
                &environment.resolver(),
                motion.canvas_transform(),
                retained_id,
                environment.geometry,
            ),
            UiNodeKind::Svg { source } => {
                render_inline_svg(element, node, source, environment, path, retained_id)
            }
            UiNodeKind::Box { .. } | UiNodeKind::Fragment { .. } => {
                unreachable!("containers use the separate recursive renderer")
            }
            UiNodeKind::Custom { primitive } => element
                .child(
                    environment.primitives.element(
                        inherit_primitive_disabled(primitive, environment.inherited_disabled),
                        retained_id.zip(node.key().map(|key| key.as_str().to_owned())),
                        environment
                            .primitives
                            .uses_primary_focus(&primitive.primitive)
                            .then(|| {
                                primitive_focus_owner(
                                    environment.retained,
                                    retained_id,
                                    environment.focus_handles,
                                )
                                .or_else(|| {
                                    retained_id
                                        .and_then(|id| environment.focus_owners.get(&id).cloned())
                                })
                            })
                            .flatten(),
                        boundary_fallback.cloned(),
                        crate::primitive::PrimitiveWindowContext::new(
                            environment.dispatcher.cloned(),
                            environment.interactions.clone(),
                            scroll_handles_for_node(
                                environment.retained,
                                retained_id,
                                environment.scroll_handles,
                            ),
                            environment.view_id,
                        )
                        .with_wheel_parents(environment.wheel_parents.to_vec())
                        .with_table_resize_viewport(
                            environment
                                .table_resize_viewport
                                .filter(|_| {
                                    primitive.primitive.as_str() == "gpui_rhai.column_resize"
                                })
                                .cloned(),
                        )
                        .with_key_captures(environment.key_captures.to_vec())
                        .with_assets(environment.assets.cloned())
                        .with_native_progress(retained_id.and_then(|owner| {
                            Some(NativeNodeMotion {
                                scope: NativeProgressScope {
                                    path: crate::motion::retained_node_path(path, owner),
                                    owner,
                                    now: environment.now,
                                },
                                sample: environment.dispatcher?.native_progress.clone()?,
                            })
                        }))
                        .with_intrinsic_size(environment.intrinsic_size.cloned())
                        .with_focus_indicators(environment.focus_indicators)
                        .with_editor_surface(native_editor_surface(node, retained_id, environment))
                        .with_host_focus(
                            (!environment
                                .primitives
                                .uses_primary_focus(&primitive.primitive))
                            .then(|| {
                                retained_id
                                    .and_then(|id| environment.focus_handles.get(&id).cloned())
                            })
                            .flatten(),
                        ),
                        crate::PrimitiveTheme::capture_with_environment(
                            &environment.resolver(),
                            environment.direction,
                            environment.locale,
                            environment.number,
                            environment.clock.clone(),
                            environment.motion_preference,
                            environment.motion_quality,
                        )
                        .with_inherited_disabled(environment.inherited_disabled)
                        .with_motion_progress(motion.primitive_progress),
                    ),
                )
                .into_any_element(),
            UiNodeKind::Image { source } => {
                render_image(element, node, source, environment, path, retained_id)
            }
            UiNodeKind::DirectionalImage {
                left_to_right,
                right_to_left,
            } => {
                let source = match environment.direction {
                    TextDirection::LeftToRight => left_to_right,
                    TextDirection::RightToLeft => right_to_left,
                };
                render_image(element, node, source, environment, path, retained_id)
            }
            UiNodeKind::Overlay {
                trigger,
                content,
                spec,
            } => element
                .child(
                    native_overlay_element(
                        node,
                        trigger,
                        content,
                        spec,
                        environment,
                        boundary_fallback,
                        (path, retained_id),
                    )
                    .with_reveal(motion.overlay_reveal),
                )
                .into_any_element(),
            UiNodeKind::Layer { content, spec } => render_layer_node(
                element,
                content,
                spec,
                environment,
                boundary_fallback,
                path,
                retained_id,
            ),
            UiNodeKind::VirtualCollection { spec } => {
                render_virtual_collection(element, node, spec, environment, path, retained_id)
            }
            UiNodeKind::ErrorBoundary { child, fallback } => element
                .child(Self::render_internal(
                    child,
                    environment,
                    Some(fallback),
                    &format!("{path}/boundary"),
                    retained_child_id(
                        environment.retained,
                        environment.retained_links,
                        retained_id,
                        "child",
                        0,
                    ),
                ))
                .into_any_element(),
        }
    }
}

fn apply_node_focus_tracking(
    element: Div,
    node: &UiNode,
    handle: Option<&FocusHandle>,
    primitives: &PrimitiveRegistry,
) -> Div {
    let Some(handle) = handle else {
        return element;
    };
    if native_editor_owns_semantics(node) {
        return element;
    }
    if node
        .attributes()
        .contains_key(crate::retained_page::PAGE_VISIBLE)
        || node
            .attributes()
            .contains_key(crate::retained_page::NAVIGATION_DEPTH)
        || node.attributes().get("role") == Some(&UiValue::String("heading".to_owned()))
    {
        return element.track_focus(&handle.clone().tab_stop(false));
    }
    if matches!(node.kind(), UiNodeKind::Custom { primitive }
        if primitives.uses_primary_focus(&primitive.primitive))
    {
        // The wrapper observes the native control's identity for focus paint,
        // but only the native control belongs in the tab sequence. The
        // primitive refreshes the shared handle's real tab-stop policy below.
        element.track_focus(&handle.clone().tab_stop(false))
    } else {
        element.track_focus(handle)
    }
}

fn native_editor_owns_semantics(node: &UiNode) -> bool {
    matches!(node.kind(), UiNodeKind::Custom { primitive } if matches!(
        primitive.primitive.as_str(),
        "gpui_rhai.text_input" | "gpui_rhai.textarea"
    ))
}

fn native_semantics<'a, C>(
    environment: &RenderEnvironment<'a, C>,
    retained_id: Option<NodeId>,
) -> Option<&'a crate::AccessibilityNode> {
    if !environment.a11y_active {
        return None;
    }
    environment
        .semantics?
        .node(retained_id?)
        .filter(|semantic| {
            crate::accessibility::native_role(&semantic.role)
                .ok()
                .flatten()
                .is_some()
        })
}

type DecorateEditor = dyn Fn(Stateful<Div>) -> Stateful<Div>;

/// The native editor owns key dispatch, traversal and the platform focus
/// projection. Registering its shared handle on a second Div can add the same
/// focus id twice to GPUI's tab sequence.
#[derive(Clone)]
pub(crate) struct NativeEditorSurface {
    tab_stop: bool,
    tab_index: isize,
    decorate: Option<Rc<DecorateEditor>>,
}

pub(crate) fn configure_editor_focus(
    focus: &FocusHandle,
    surface: Option<&NativeEditorSurface>,
    disabled: bool,
) -> FocusHandle {
    let focus = focus.clone();
    match surface {
        Some(surface) => focus
            .tab_index(surface.tab_index)
            .tab_stop(surface.tab_stop && !disabled),
        None => focus.tab_stop(!disabled),
    }
}

impl NativeEditorSurface {
    pub(crate) fn decorate(&self, element: Div) -> AnyElement {
        let element = element.id("native-editor");
        if let Some(decorate) = &self.decorate {
            decorate(element).into_any_element()
        } else {
            element.into_any_element()
        }
    }
}

fn native_editor_surface<C: ColorResolver>(
    node: &UiNode,
    retained_id: Option<NodeId>,
    environment: &RenderEnvironment<'_, C>,
) -> Option<NativeEditorSurface> {
    if !native_editor_owns_semantics(node) {
        return None;
    }
    let decorate = native_semantics(environment, retained_id)
        .cloned()
        .map(|semantic| {
            let actions =
                primitive_accessibility_actions(node, retained_id, &semantic, environment);
            let registry = environment.primitives.weak_lookup();
            Rc::new(move |element| {
                let element = apply_native_semantics(element, Some(&semantic));
                if let Some(registry) = registry() {
                    attach_primitive_accessibility_actions(element, &registry, actions.as_ref())
                } else {
                    element
                }
            }) as Rc<DecorateEditor>
        });
    Some(NativeEditorSurface {
        tab_stop: node_tab_stop(node) && !environment.inherited_disabled,
        tab_index: node_tab_index(node),
        decorate,
    })
}

fn primitive_focus_owner(
    retained: Option<&RetainedUiTree>,
    retained_id: Option<NodeId>,
    focus_handles: &BTreeMap<NodeId, FocusHandle>,
) -> Option<FocusHandle> {
    let retained_id = retained_id?;
    if let Some(handle) = focus_handles.get(&retained_id) {
        return Some(handle.clone());
    }
    let retained = retained?;
    let mut cursor = Some(retained_id);
    while let Some(node_id) = cursor {
        let node = retained.node(node_id)?;
        if node.focus_styled()
            && let Some(handle) = focus_handles.get(&node_id)
        {
            return Some(handle.clone());
        }
        cursor = node.parent();
    }
    None
}

pub(crate) fn render_motion_ghost(
    ghost: &crate::motion::MotionGhost,
    colors: &impl ColorResolver,
    primitives: &PrimitiveRegistry,
    resources: &WindowRenderResources<'_>,
) -> AnyElement {
    let child = GpuiNodeRenderer::render_subtree_with_window_runtime(
        &ghost.node,
        colors,
        &InteractionState::default(),
        primitives,
        resources,
        &ghost.path,
    );
    div()
        .absolute()
        .left(px(f64_to_f32(ghost.bounds.x)))
        .top(px(f64_to_f32(ghost.bounds.y)))
        .w(px(f64_to_f32(ghost.bounds.width)))
        .h(px(f64_to_f32(ghost.bounds.height)))
        .child(child)
        .into_any_element()
}

fn resolve_ambient_text_color<C: ColorResolver>(
    style: &StyleProperties,
    colors: &C,
    inherited: Option<Rgba8>,
) -> Option<Rgba8> {
    if style.inherit_text_color == Some(true) {
        return inherited;
    }
    style
        .text_color
        .as_ref()
        .and_then(|color| colors.resolve(color))
        .or(inherited)
}

fn render_layer_node<C: ColorResolver>(
    element: impl ParentElement + IntoElement,
    content: &UiNode,
    spec: &crate::LayerNodeSpec,
    environment: &RenderEnvironment<'_, C>,
    boundary_fallback: Option<&UiNode>,
    path: &str,
    retained_id: Option<NodeId>,
) -> AnyElement {
    // A host-managed layer paints outside the view, where the text color its
    // local theme gave the subtree does not reach: its content sets it again.
    let environment = &RenderEnvironment {
        theme_text_pending: environment.theme_text_pending || environment.local_theme.is_some(),
        ..*environment
    };
    let content = GpuiNodeRenderer::render_internal(
        content,
        environment,
        boundary_fallback,
        &format!("{path}/content"),
        retained_child_id(
            environment.retained,
            environment.retained_links,
            retained_id,
            "content",
            0,
        ),
    );
    element
        .child(ScriptLayerElement::new(
            path,
            content,
            spec.clone(),
            environment.overlays.clone(),
            environment.view_id,
        ))
        .into_any_element()
}

fn decorate_scrollbars<C, E>(
    element: E,
    node: &UiNode,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_id: Option<NodeId>,
) -> E
where
    C: ColorResolver,
    E: ParentElement + IntoElement,
{
    let (Some(spec), Some(handle)) = (
        crate::ScrollbarSpec::from_node(node),
        retained_id.and_then(|node| environment.scroll_handles.get(&node)),
    ) else {
        return element;
    };
    if spec.horizontal() == crate::ScrollbarVisibility::Hidden
        && spec.vertical() == crate::ScrollbarVisibility::Hidden
    {
        // This overlay only owns visible tracks. The scroll container retains its native
        // handle and wheel routing without it. A viewport-sized layout child would also
        // be measured as content, creating a phantom overflow when padding is present.
        return element;
    }
    element.child(
        scrollbar_context(node, environment, path, retained_id).element(
            "scrollbars",
            handle.clone(),
            spec,
        ),
    )
}

fn scrollbar_context<C: ColorResolver>(
    node: &UiNode,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_id: Option<NodeId>,
) -> crate::ScrollbarContext {
    let theme = crate::PrimitiveTheme::from_colors(&environment.resolver(), environment.direction)
        .with_inherited_disabled(environment.inherited_disabled);
    let mut owner =
        crate::interaction::InteractionOwner::new(environment.view_id, format!("scrollbar:{path}"));
    if let Some(node) = retained_id {
        owner = owner.with_retained(node);
    }
    let empty = crate::Style::default();
    let owns_scroll = matches!(
        node.kind(),
        UiNodeKind::Box { .. } | UiNodeKind::Fragment { .. }
    ) && node_scrollable(node);
    let context = crate::ScrollbarContext::new(owner, environment.interactions.clone(), &theme)
        .with_wheel_parents(
            environment
                .wheel_parents
                .iter()
                .skip(usize::from(owns_scroll))
                .cloned()
                .collect(),
        );
    let context = if owns_scroll {
        context.with_wheel_policy(
            (
                matches!(node.style().base.overflow_x, Some(OverflowMode::Scroll)),
                matches!(node.style().base.overflow_y, Some(OverflowMode::Scroll)),
            ),
            node.attributes().get("translate_wheel") == Some(&UiValue::Bool(true)),
        )
    } else {
        context
    };
    context.with_part_styles(
        node.part_style("scrollbar_track").unwrap_or(&empty),
        node.part_style("scrollbar_thumb").unwrap_or(&empty),
        node.part_style("scrollbar_thumb_hover").unwrap_or(&empty),
    )
}

/// A text or primitive node that aligns its content lays it out as a flex
/// box: its one child is text or a native element, and alignment means
/// nothing to a block. A field (`min_height` and `items_center` around a
/// native editor) centers the editor by the flex cross axis, not by how its
/// GPUI fork's Taffy resolves a percentage height under a min-height parent:
/// Taffy 0.13 (gpui-pre) resolves it, Taffy 0.14 (gpui-fast) leaves it auto.
fn normalize_aligned_content_layout(node: &UiNode, style: &mut StyleProperties) {
    if matches!(
        node.kind(),
        UiNodeKind::Text { .. } | UiNodeKind::RichText { .. } | UiNodeKind::Custom { .. }
    ) && style.display.is_none()
        && (style.align.is_some() || style.justify.is_some())
    {
        style.display = Some(DisplayMode::Flex);
    }
}

fn render_text_node<C: ColorResolver>(
    element: impl ParentElement + Element + Styled,
    node: &UiNode,
    text: &str,
    resolved_style: &StyleProperties,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_id: Option<NodeId>,
) -> AnyElement {
    let text = text_node_content(node, text, environment, path, retained_id);
    #[cfg(feature = "vendor-gpui")]
    let element = if let Some((ink, half_width, phase, travel)) = resolved_style
        .glyph_sweep
        .as_ref()
        .and_then(crate::GlyphSweep::paint_parameters)
        && let Some(color) = environment.resolver().resolve(ink)
    {
        element.child(GlyphSweepElement {
            text: Some(text),
            phase: f64_to_f32(phase),
            half_width: f64_to_f32(half_width),
            color: rgba(color.as_rgba_hex()).into(),
            travel: travel.map(f64_to_f32),
        })
    } else {
        element.child(text)
    };
    #[cfg(not(feature = "vendor-gpui"))]
    let element = element.child(text);
    if environment.baseline_parent {
        // The node's own type over the row's sets how far its baseline sits from the
        // row's; the probe reads the refinement the node's element was given.
        let mut style = resolved_style.clone();
        let resolver = environment.resolver();
        resolve_typography_role(&mut style, &resolver);
        resolve_style_lengths(&mut style, &resolver);
        let mut probe = apply_typography(div(), &style, environment.direction);
        if let Some(value) = style.font_size {
            probe = font_size(probe, value);
        }
        let text_style = probe.style().text.clone();
        crate::baseline::BaselineText::new(element, text_style).into_any_element()
    } else {
        element.into_any_element()
    }
}

fn text_node_content<C: ColorResolver>(
    node: &UiNode,
    text: &str,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_id: Option<NodeId>,
) -> AnyElement {
    if !node_selectable(node) {
        if let Some(capture) = TextAnchorCapture::new(node, retained_id, environment.geometry) {
            return AnchoredText {
                text: render_wrap_exclusion(StyledText::new(text.to_owned()), node),
                capture,
            }
            .into_any_element();
        }
        #[cfg(feature = "vendor-gpui")]
        if let Some(exclusion) = node.wrap_exclusion() {
            return StyledText::new(text.to_owned())
                .with_prefix_exclusion(exclusion)
                .into_any_element();
        }
        return text.to_owned().into_any_element();
    }
    let highlight = environment
        .resolver()
        .resolve(&ColorValue::Token("selection".to_owned()))
        .unwrap_or(Rgba8::from_rgba_hex(0x3b82_f655));
    let selection_id = retained_id.map_or_else(
        || path.to_owned(),
        |node| format!("{}:{node}", environment.view_id),
    );
    let mut selectable = SelectableText::new(
        selection_id,
        retained_id,
        text,
        highlight,
        environment.text_selection.clone(),
        environment.host_focus.cloned(),
    );
    selectable.capture = TextAnchorCapture::new(node, retained_id, environment.geometry);
    selectable.text = render_wrap_exclusion(selectable.text, node);
    selectable.into_any_element()
}

/// Paint the *same* interactive leaf exactly once; GPUI reuses the atlas
/// coverage in its own post-paint step. No second element or layout probe.
#[cfg(feature = "vendor-gpui")]
struct GlyphSweepElement {
    text: Option<AnyElement>,
    phase: f32,
    half_width: f32,
    color: gpui::Hsla,
    travel: Option<f32>,
}

#[cfg(feature = "vendor-gpui")]
impl IntoElement for GlyphSweepElement {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

#[cfg(feature = "vendor-gpui")]
impl Element for GlyphSweepElement {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, AnyElement) {
        let mut text = self.text.take().expect("glyph sweep text lays out once");
        (text.request_layout(window, cx), text)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        text: &mut AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) {
        text.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        text: &mut AnyElement,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(travel) = self.travel {
            window.with_glyph_ink_sweep(
                bounds,
                self.phase,
                self.half_width,
                travel,
                self.color,
                |window| text.paint(window, cx),
            );
        } else {
            window.with_glyph_sweep(bounds, self.phase, self.half_width, self.color, |window| {
                text.paint(window, cx);
            });
        }
    }
}

#[cfg(feature = "vendor-gpui")]
fn render_wrap_exclusion(text: StyledText, node: &UiNode) -> StyledText {
    if let Some(exclusion) = node.wrap_exclusion() {
        text.with_prefix_exclusion(exclusion)
    } else {
        text
    }
}

#[cfg(not(feature = "vendor-gpui"))]
fn render_wrap_exclusion(text: StyledText, _: &UiNode) -> StyledText {
    text
}

fn render_virtual_collection<C: ColorResolver>(
    element: impl ParentElement + IntoElement,
    node: &UiNode,
    spec: &crate::VirtualCollectionNodeSpec,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_id: Option<NodeId>,
) -> AnyElement {
    element
        .child(native_virtual_collection_element(
            spec,
            node,
            environment,
            path,
            retained_id,
        ))
        .into_any_element()
}

/// A planned cache island at `id`: its view embedded cached at the root's
/// measured height when the island renders as it last did and its root can be
/// laid out without its content, and in place otherwise.
fn render_island_boundary<C: ColorResolver>(
    node: &UiNode,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    id: NodeId,
    frame: &crate::island::IslandFrame,
    entry: &crate::island::IslandEntry,
) -> AnyElement {
    let Some(tree) = environment.retained else {
        return GpuiNodeRenderer::render_internal(node, environment, None, path, Some(id));
    };
    let node_environment = environment
        .with_node_scope(node)
        .with_focus_scope(node, Some(id));
    let style = island_root_style(node, &node_environment);
    let width_anchor = node_width_anchor(&style, environment);
    let summary = tree.node(id).map(crate::RetainedNode::summary);
    let group_hover = summary.is_none_or(|summary| summary.group_hover > 0);
    let group_focus = summary.is_none_or(|summary| summary.group_focus > 0);
    // A plan kept through a press can hold a root that became hot.
    let cold = summary.is_some_and(|summary| summary.hot == 0);
    let eligible = frame.policy.enabled
        && cold
        && !environment.a11y_active
        && !environment.island.invisible
        && style.visible != Some(false)
        && environment.island.parent_flex_column
        && environment.wheel_parents.is_empty()
        && environment.overlay_scope.is_none()
        && environment.intrinsic_size.is_none()
        && width_anchor.is_some()
        && (environment.hover_group.is_none() || !group_hover)
        && island_root_sized_by_content(&style)
        && !frame.motion_unknown;
    let focus = environment
        .focus_path
        .iter()
        .position(|node| *node == id)
        .map_or_default(|position| environment.focus_path[..=position].to_vec());
    let capture = crate::island::IslandCapture {
        node: node.clone(),
        root: id,
        path: Rc::from(path),
        inherited: crate::island::IslandInherited {
            environment: environment.environment,
            inherited_disabled: environment.inherited_disabled,
            focus_owner: environment.focus.owner && group_focus,
            // Focus styles in the island paint by it only when focus is inside or
            // its owner above holds focus.
            focus_indicators: environment.focus_indicators
                && (!focus.is_empty() || environment.focus.owner && group_focus),
            ambient_text_color: environment.ambient_text_color,
            stretch_parent: environment.stretch_parent,
            row_parent: environment.row_parent,
            direction: environment.direction,
            opacity_bits: environment.island.opacity.to_bits(),
            width_anchor: width_anchor.unwrap_or(0),
            hover_group: environment.hover_group.filter(|_| group_hover),
            room: environment.island.room,
            local_theme: environment.local_theme.and_then(|theme| {
                environment
                    .theme_scopes
                    .and_then(|scopes| scopes.index_of(theme))
            }),
        },
        fingerprint: Rc::clone(&frame.fingerprint),
        revision: frame.revision,
        focus,
        motion: frame
            .motions
            .get(&id)
            .map_or_else(|| Rc::from([]), Rc::clone),
    };
    let pin = entry
        .slot
        .borrow_mut()
        .decide(capture, eligible, tree, frame.policy.verify);
    let view = entry.view.clone();
    let child = match pin {
        Some(height) => {
            frame.pinned.set(true);
            view.cached(island_view_style(&style, environment, height))
                .into_any_element()
        }
        None => view.into_any_element(),
    };
    crate::island::IslandHostElement {
        child,
        slot: Rc::clone(&entry.slot),
        frame: frame.frame,
        geometry: environment.geometry.clone(),
        counters: Rc::clone(&frame.counters),
        verify: frame.policy.verify,
    }
    .into_any_element()
}

/// An island root's resolved style, as [`GpuiNodeRenderer::render_internal`]
/// resolves a node without motion or signals; `environment` is the root's own
/// scope.
fn island_root_style<C: ColorResolver>(
    node: &UiNode,
    environment: &RenderEnvironment<'_, C>,
) -> StyleProperties {
    let resolved = node.style().resolve(&scoped_interaction(environment));
    let mut resolved = definite_stretch(
        rtl_start_edge(
            resolved,
            environment.stretch_parent && environment.direction == TextDirection::RightToLeft,
        ),
        environment.stretch_parent,
    );
    mirror_self_alignment(
        &mut resolved,
        !environment.row_parent && environment.direction == TextDirection::RightToLeft,
    );
    normalize_aligned_content_layout(node, &mut resolved);
    resolved
}

/// Whether a root in a flex column is exactly as tall as its content: in
/// flow, unmoved, unclipped, with no height, basis, growth or aspect of its
/// own, and no percentage padding, margin or border.
pub(crate) fn island_root_sized_by_content(style: &StyleProperties) -> bool {
    let relative = |length: Option<Length>| matches!(length, Some(Length::Relative(_)));
    let relative_layout = |length: Option<crate::LayoutLength>| {
        matches!(
            length,
            Some(
                crate::LayoutLength::Definite(Length::Relative(_))
                    | crate::LayoutLength::Signed(crate::SignedLength::Relative(_))
            )
        )
    };
    let (padding, margin, border) = (&style.padding, &style.margin, &style.border_widths);
    style.position != Some(PositionMode::Absolute)
        && [
            style.top,
            style.right,
            style.bottom,
            style.left,
            style.inset_start,
            style.inset_end,
        ]
        .iter()
        .all(Option::is_none)
        && style.translate_x.is_none()
        && style.translate_y.is_none()
        && !matches!(
            style.overflow_x,
            Some(OverflowMode::Hidden | OverflowMode::Scroll)
        )
        && !matches!(
            style.overflow_y,
            Some(OverflowMode::Hidden | OverflowMode::Scroll)
        )
        && style.clip != Some(true)
        && style.display != Some(DisplayMode::None)
        && style.height.is_none()
        && style.min_height.is_none()
        && style.max_height.is_none()
        && style.flex_basis.is_none()
        && style.flex_grow != Some(true)
        && style.aspect_ratio().is_none()
        && ![
            padding.top,
            padding.right,
            padding.bottom,
            padding.left,
            padding.start,
            padding.end,
        ]
        .into_iter()
        .chain([
            border.top,
            border.right,
            border.bottom,
            border.left,
            border.start,
            border.end,
        ])
        .any(relative)
        && ![
            margin.top,
            margin.right,
            margin.bottom,
            margin.left,
            margin.start,
            margin.end,
        ]
        .into_iter()
        .any(relative_layout)
}

/// The style a cached island view is laid out at: its root's outer box, at
/// the height the root was measured in place.
fn island_view_style<C: ColorResolver>(
    style: &StyleProperties,
    environment: &RenderEnvironment<'_, C>,
    height: Pixels,
) -> gpui::StyleRefinement {
    let mut element = apply_style(div(), style, &environment.resolver(), environment.direction)
        .h(height)
        .min_h(height)
        .flex_none();
    let refinement = element.style();
    refinement.max_size.height = None;
    refinement.clone()
}

fn inline_target_paint<C: ColorResolver>(
    link: &UiNode,
    owner: Option<NodeId>,
    parent_enabled: bool,
    path: &str,
    environment: &RenderEnvironment<'_, C>,
) -> crate::inline_prose::InlineTargetPaint {
    let enabled = parent_enabled
        && link.attributes().get(crate::node::INLINE_UNDERLINE_MOTION)
            == Some(&UiValue::Bool(true))
        && link.attributes().get("disabled") != Some(&UiValue::Bool(true));
    let animate = if enabled {
        owner
            .zip(
                environment
                    .dispatcher
                    .and_then(|events| events.paint_motion.clone()),
            )
            .map(|(owner, drive)| {
                let lane = format!(
                    "{}{}",
                    crate::motion::retained_node_path(path, owner),
                    crate::motion::INLINE_UNDERLINE_LANE
                );
                let now = environment.now;
                let paint: Rc<crate::inline_prose::InlinePaintDriver> =
                    Rc::new(move |paint, timing, window| {
                        drive(&lane, owner, paint, timing, now, window);
                    });
                paint
            })
    } else {
        None
    };
    crate::inline_prose::InlineTargetPaint { enabled, animate }
}

fn render_inline_prose<C: ColorResolver>(
    node: &UiNode,
    children: &[UiNode],
    environment: &RenderEnvironment<'_, C>,
    boundary_fallback: Option<&UiNode>,
    path: &str,
    retained_id: Option<NodeId>,
) -> Option<InlineProse> {
    let UiValue::Array(offsets) = node.attributes().get(crate::node::INLINE_TARGET_RANGES)? else {
        return None;
    };
    let (body, links) = children.split_first()?;
    if links.is_empty() || links.len() > 32 || offsets.len() != links.len() * 2 {
        return None;
    }
    let ranges = offsets
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let [UiValue::Integer(start), UiValue::Integer(end)] = pair else {
                return None;
            };
            Some(usize::try_from(*start).ok()?..usize::try_from(*end).ok()?)
        })
        .collect::<Option<Vec<_>>>()?;
    let ids = RetainedChildIds::new(
        environment.retained,
        environment.retained_links,
        retained_id,
        "children",
    );
    let parent_enabled = !environment.inherited_disabled
        && node.attributes().get("disabled") != Some(&UiValue::Bool(true));
    let target_paint = links
        .iter()
        .enumerate()
        .map(|(index, link)| {
            inline_target_paint(link, ids.get(index + 1), parent_enabled, path, environment)
        })
        .collect();
    let projection = InlineProjection::new(ranges, target_paint);
    let render = |node: &UiNode, index, slot| {
        let child_path = node.key().map_or_else(
            || format!("{path}/{index}"),
            |key| format!("{path}/{}", key.as_str()),
        );
        GpuiNodeRenderer::render_internal(
            node,
            &RenderEnvironment {
                inline_projection: Some((&projection, slot)),
                stretch_parent: true,
                row_parent: false,
                baseline_parent: false,
                ..*environment
            },
            boundary_fallback,
            &child_path,
            ids.get(index),
        )
    };
    let targets = links
        .iter()
        .enumerate()
        .map(|(index, link)| {
            let link = link.clone().with_style(
                &Style::new()
                    .width(Length::Relative(1.0))
                    .height(Length::Relative(1.0)),
            );
            InlineTarget {
                element: Some(render(&link, index + 1, Some(index))),
                #[cfg(all(
                    target_os = "macos",
                    any(feature = "offscreen-pre", feature = "offscreen-fast")
                ))]
                owner: ids.get(index + 1),
                focus: ids
                    .get(index + 1)
                    .and_then(|id| environment.focus_handles.get(&id))
                    .cloned(),
            }
        })
        .collect();
    Some(InlineProse {
        body: render(body, 0, None),
        targets,
        projection,
        #[cfg(all(
            target_os = "macos",
            any(feature = "offscreen-pre", feature = "offscreen-fast")
        ))]
        geometry: environment.geometry.clone(),
        focus_color: environment
            .focus_indicators
            .then(|| {
                environment
                    .resolver()
                    .resolve(&ColorValue::Token("focus_ring".to_owned()))
                    .map(|color| rgba(color.as_rgba_hex()).into())
            })
            .flatten(),
    })
}

fn render_flattened_children<C: ColorResolver>(
    children: &[UiNode],
    environment: &RenderEnvironment<'_, C>,
    boundary_fallback: Option<&UiNode>,
    path: &str,
    retained_id: Option<NodeId>,
) -> Vec<AnyElement> {
    let mut rendered = Vec::with_capacity(children.len());
    let child_ids = RetainedChildIds::new(
        environment.retained,
        environment.retained_links,
        retained_id,
        "children",
    );
    for (index, child) in children.iter().enumerate() {
        let child_path = child.key().map_or_else(
            || format!("{path}/{index}"),
            |key| format!("{path}/{}", key.as_str()),
        );
        let child_id = child_ids.get(index);
        let room_environment;
        let environment = match environment.island.row_room {
            Some((grows, anchor)) => {
                room_environment = RenderEnvironment {
                    island: IslandContext {
                        room: (grows == index).then_some(anchor),
                        ..environment.island
                    },
                    ..*environment
                };
                &room_environment
            }
            None => environment,
        };
        let island = child_id.and_then(|id| {
            let frame = environment.island.islands?;
            Some((id, frame, frame.entries.get(&id)?))
        });
        if let UiNodeKind::Fragment { children } = child.kind() {
            // A component whose root is a fragment starts its local theme on
            // each of the fragment's children.
            let local_theme = environment.local_theme_of(child);
            let scoped = RenderEnvironment {
                theme_text_pending: environment.theme_text_pending
                    || !same_theme(local_theme, environment.local_theme),
                local_theme,
                ..*environment
            };
            rendered.extend(render_flattened_children(
                children,
                &scoped,
                boundary_fallback,
                &child_path,
                child_id,
            ));
        } else if let Some((id, frame, entry)) = island {
            rendered.push(render_island_boundary(
                child,
                environment,
                &child_path,
                id,
                frame,
                entry,
            ));
        } else {
            rendered.push(GpuiNodeRenderer::render_internal(
                child,
                environment,
                boundary_fallback,
                &child_path,
                child_id,
            ));
        }
    }
    rendered
}

/// A node's element with or without its interaction wrapper.
enum Wrapped {
    Inherited(crate::inherited_text::InheritedTextElement),
    Interactive(Stateful<Div>),
    Plain(Div),
}

fn node_needs_interaction_wrapper(node: &UiNode, needs: u8, disabled: bool) -> bool {
    needs & 0b10_1000 != 0
        || is_window_drag_area(node)
        // Keep the native editor's element path stable even when the platform
        // accessibility tree is activated after mounting.
        || native_editor_owns_semantics(node)
        // An overlay keeps its element path whether or not its key handlers come
        // and go with `open`, so its focus state survives opening and closing.
        || matches!(node.kind(), UiNodeKind::Overlay { .. })
        || !disabled
            && (needs & 0b1_0111 != 0
                || node_has_focus_declaration(node)
                // The view tracks its focus handle here, so focus inside it is
                // focus within the node.
                || !node.event_handlers("focus_within_change").is_empty()
                || node.style().hover.is_some()
                || node.style().group_hover.is_some()
                || node.style().active.is_some()
                || node.style().focus.is_some()
                || node_has_raw_pointer_handlers(node)
                || node_scrollable(node))
}

fn is_window_drag_area(node: &UiNode) -> bool {
    node.attributes().get("window_drag_area") == Some(&UiValue::Bool(true))
}

/// A window drag area: a press that no focusable control inside it took (they
/// prevent default when they take focus) moves the window, and a double press
/// runs the platform title-bar action (zoom or minimize on macOS). Window moves
/// are platform drags on macOS and Linux.
fn apply_window_drag_area(element: Stateful<Div>, node: &UiNode) -> Stateful<Div> {
    if !is_window_drag_area(node) {
        return element;
    }
    element.on_mouse_down(MouseButton::Left, |event, window, _| {
        if window.default_prevented() {
            return;
        }
        if event.click_count == 2 {
            window.titlebar_double_click();
        } else {
            window.start_window_move();
        }
    })
}

fn apply_native_semantics(
    mut element: Stateful<Div>,
    semantic: Option<&crate::AccessibilityNode>,
) -> Stateful<Div> {
    let Some(semantic) = semantic else {
        return element;
    };
    let Some(role) = crate::accessibility::native_role(&semantic.role)
        .expect("committed semantic roles are validated")
    else {
        return element;
    };
    element = element.role(role);
    if let Some(id) = &semantic.semantic_id {
        element = element.accessibility_id(id.clone());
    }
    if !semantic.name.is_empty() {
        if semantic.role == "text" {
            // A retained plain-text wrapper owns the native text value. It
            // must not masquerade as a value-less AccessKit TextRun; macOS
            // consumers traverse TextRun values without an Option fallback.
            element = element.aria_value(semantic.name.clone());
        } else {
            element = element.aria_label(semantic.name.clone());
        }
    }
    if !semantic.description.is_empty() {
        element = element.aria_description(semantic.description.clone());
    }
    if let Some(selected) = semantic
        .selected
        .or_else(|| selected_from_checked(role, semantic.checked.as_ref()))
    {
        element = element.aria_selected(selected);
    }
    if let Some(expanded) = semantic
        .expanded
        .or_else(|| expanded_from_checked(role, semantic.checked.as_ref()))
    {
        element = element.aria_expanded(expanded);
    }
    if let Some(toggled) = toggled_from_semantics(role, semantic) {
        element = element.aria_toggled(toggled);
    }
    if let Some(value) = semantic.value.as_ref().and_then(accessibility_value_text) {
        element = element.aria_value(value);
    }
    if let Some(placeholder) = &semantic.placeholder {
        element = element.aria_placeholder(placeholder.clone());
    }
    if let Some(key_shortcuts) = &semantic.key_shortcuts {
        element = element.aria_keyshortcuts(key_shortcuts.clone());
    }
    if let Some(value) = semantic.value.as_ref().and_then(accessibility_number_value) {
        element = element.aria_numeric_value(value);
    }
    if let Some(value) = semantic.value_min {
        element = element.aria_min_numeric_value(value);
    }
    if let Some(value) = semantic.value_max {
        element = element.aria_max_numeric_value(value);
    }
    if let Some(orientation) = semantic.orientation.as_deref() {
        element = element.aria_orientation(match orientation {
            "horizontal" => gpui::Orientation::Horizontal,
            "vertical" => gpui::Orientation::Vertical,
            _ => unreachable!("committed accessibility orientation is validated"),
        });
    }
    if let Some(level) = semantic.level {
        element = element.aria_level(level);
    }
    if let Some(position) = semantic.position_in_set {
        element = element.aria_position_in_set(position);
    }
    if let Some(size) = semantic.size_of_set {
        element = element.aria_size_of_set(size);
    }
    if let Some(index) = semantic.row_index {
        element = element.aria_row_index(index);
    }
    if let Some(index) = semantic.column_index {
        element = element.aria_column_index(index);
    }
    if let Some(count) = semantic.row_count {
        element = element.aria_row_count(count);
    }
    if let Some(count) = semantic.column_count {
        element = element.aria_column_count(count);
    }
    apply_native_semantic_flags(element, semantic)
}

fn apply_native_semantic_flags(
    mut element: Stateful<Div>,
    semantic: &crate::AccessibilityNode,
) -> Stateful<Div> {
    let required = semantic.required;
    let disabled = semantic.disabled;
    let read_only = semantic.read_only;
    let invalid = semantic.invalid;
    let current = semantic.current.clone();
    if !(required || disabled || read_only || invalid || current.is_some()) {
        return element;
    }
    element = element.a11y_synthetic_children(move |builder| {
        let node = builder.parent_node();
        if required {
            node.set_required();
        }
        if disabled {
            node.set_disabled();
        }
        if read_only {
            node.set_read_only();
        }
        if invalid {
            node.set_invalid(gpui::accesskit::Invalid::True);
        }
        if let Some(current) = current.as_deref() {
            node.set_aria_current(match current {
                "page" => gpui::accesskit::AriaCurrent::Page,
                "step" => gpui::accesskit::AriaCurrent::Step,
                "location" => gpui::accesskit::AriaCurrent::Location,
                "date" => gpui::accesskit::AriaCurrent::Date,
                "time" => gpui::accesskit::AriaCurrent::Time,
                "true" => gpui::accesskit::AriaCurrent::True,
                _ => unreachable!("committed aria-current values are validated"),
            });
        }
    });
    element
}

fn apply_primitive_accessibility_actions<C: ColorResolver>(
    element: Stateful<Div>,
    node: &UiNode,
    retained_id: Option<NodeId>,
    semantic: Option<&crate::AccessibilityNode>,
    environment: &RenderEnvironment<'_, C>,
) -> Stateful<Div> {
    let actions = semantic.and_then(|semantic| {
        primitive_accessibility_actions(node, retained_id, semantic, environment)
    });
    attach_primitive_accessibility_actions(element, environment.primitives, actions.as_ref())
}

fn primitive_accessibility_actions<C: ColorResolver>(
    node: &UiNode,
    retained_id: Option<NodeId>,
    semantic: &crate::AccessibilityNode,
    environment: &RenderEnvironment<'_, C>,
) -> Option<(crate::PrimitiveInstanceId, Vec<gpui::AccessibleAction>)> {
    if semantic.disabled {
        return None;
    }
    let (UiNodeKind::Custom { primitive }, Some(node), Some(key)) =
        (node.kind(), retained_id, node.key())
    else {
        return None;
    };
    let props = &primitive.props;
    let instance =
        crate::PrimitiveInstanceId::new(primitive.primitive.clone(), key.as_str().to_owned(), node);
    let actions = environment
        .primitives
        .accessibility_actions(&instance, props)
        .into_iter()
        .filter(|action| {
            !(semantic.read_only
                && matches!(
                    action,
                    gpui::AccessibleAction::SetValue
                        | gpui::AccessibleAction::Increment
                        | gpui::AccessibleAction::Decrement
                ))
        })
        .collect();
    Some((instance, actions))
}

fn attach_primitive_accessibility_actions(
    mut element: Stateful<Div>,
    registry: &PrimitiveRegistry,
    actions: Option<&(crate::PrimitiveInstanceId, Vec<gpui::AccessibleAction>)>,
) -> Stateful<Div> {
    let Some((instance, actions)) = actions else {
        return element;
    };
    for &action in actions {
        let registry = registry.clone();
        let instance = instance.clone();
        element = element.on_a11y_action(action, move |data, window, cx| {
            // Stale and disabled native instances intentionally reject the
            // request without falling through to a second input path.
            let _ = registry.perform_accessibility_action(&instance, action, data, window, cx);
        });
    }
    element
}

fn selected_from_checked(role: gpui::Role, checked: Option<&UiValue>) -> Option<bool> {
    matches!(
        role,
        gpui::Role::Tab
            | gpui::Role::ListBoxOption
            | gpui::Role::Row
            | gpui::Role::GridCell
            | gpui::Role::MenuItem
    )
    .then(|| checked.and_then(accessibility_bool_value))
    .flatten()
}

fn expanded_from_checked(role: gpui::Role, checked: Option<&UiValue>) -> Option<bool> {
    matches!(role, gpui::Role::ComboBox)
        .then(|| checked.and_then(accessibility_bool_value))
        .flatten()
}

fn toggled_from_semantics(
    role: gpui::Role,
    semantic: &crate::AccessibilityNode,
) -> Option<gpui::Toggled> {
    if let Some(pressed) = semantic.pressed {
        return Some(pressed.into());
    }
    if matches!(
        role,
        gpui::Role::CheckBox
            | gpui::Role::RadioButton
            | gpui::Role::Switch
            | gpui::Role::MenuItemCheckBox
            | gpui::Role::MenuItemRadio
    ) {
        return match semantic.checked.as_ref() {
            Some(UiValue::Bool(value)) => Some((*value).into()),
            Some(UiValue::String(value)) if value == "mixed" => Some(gpui::Toggled::Mixed),
            _ => None,
        };
    }
    None
}

fn accessibility_bool_value(value: &UiValue) -> Option<bool> {
    match value {
        UiValue::Bool(value) => Some(*value),
        _ => None,
    }
}

fn accessibility_number_value(value: &UiValue) -> Option<f64> {
    match value {
        UiValue::Float(value) => Some(*value),
        UiValue::Integer(value) => value.to_string().parse().ok(),
        _ => None,
    }
}

fn accessibility_value_text(value: &UiValue) -> Option<String> {
    match value {
        UiValue::Null | UiValue::Handle(_) => None,
        UiValue::Bool(value) => Some(value.to_string()),
        UiValue::Integer(value) => Some(value.to_string()),
        UiValue::Float(value) => Some(value.to_string()),
        UiValue::String(value) => Some(value.clone()),
        UiValue::Array(_) | UiValue::Map(_) => serde_json::to_string(value).ok(),
    }
}

/// The interaction state of a node scope, with `Disabled` applied when the
/// node or an ancestor is disabled.
fn scoped_interaction<C>(environment: &RenderEnvironment<'_, C>) -> InteractionState {
    let mut interaction = environment.interaction.clone();
    if environment.focus.owner {
        interaction = interaction.with(PseudoState::GroupFocused);
    }
    if environment.focus.within {
        interaction = interaction.with(PseudoState::FocusWithin);
    }
    if environment.inherited_disabled {
        interaction.with(PseudoState::Disabled)
    } else {
        interaction
    }
}

/// An un-focusable visual part may explicitly borrow its real owner's focus
/// through a group/focus-within refinement. Merely inheriting that focus does
/// not activate a base ring on every descendant.
fn focus_ring_visible(style: &Style, interaction: &InteractionState, owns_focus: bool) -> bool {
    owns_focus
        || [
            (PseudoState::GroupFocused, style.group_focus.as_ref()),
            (PseudoState::FocusWithin, style.focus_within.as_ref()),
        ]
        .into_iter()
        .any(|(state, refinement)| {
            interaction.contains(state)
                && refinement.is_some_and(|properties| properties.focus_ring.is_some())
        })
}

fn apply_hit_test(element: Stateful<Div>, hit_test: Option<HitTestBehavior>) -> Stateful<Div> {
    match hit_test {
        Some(HitTestBehavior::Block) => element.occlude(),
        Some(HitTestBehavior::BlockExceptScroll) => element.block_mouse_except_scroll(),
        None => element,
    }
}

fn node_has_focus_declaration(node: &UiNode) -> bool {
    node.attributes().contains_key("tab_index")
        || node.attributes().get("tab_group") == Some(&UiValue::Bool(true))
        || node.attributes().contains_key("tab_stop")
}

fn apply_environment_scroll<C: ColorResolver>(
    element: Stateful<Div>,
    node: &UiNode,
    retained_id: Option<NodeId>,
    environment: &RenderEnvironment<'_, C>,
) -> Stateful<Div> {
    apply_scroll_behavior(
        element,
        node,
        retained_id,
        environment.scroll_handles,
        environment.scroll_anchors,
    )
}

fn apply_environment_raw_pointer<C: ColorResolver>(
    element: Stateful<Div>,
    node: &UiNode,
    retained_id: Option<NodeId>,
    environment: &RenderEnvironment<'_, C>,
) -> Stateful<Div> {
    apply_raw_pointer_handlers(
        element,
        node,
        environment.dispatcher,
        retained_id,
        environment.pointer_capture,
        environment.geometry,
        scroll_handles_for_node(
            environment.retained,
            retained_id,
            environment.scroll_handles,
        ),
    )
}

fn node_tab_stop(node: &UiNode) -> bool {
    !matches!(
        node.attributes().get("tab_stop"),
        Some(UiValue::Bool(false))
    )
}

fn node_selectable(node: &UiNode) -> bool {
    matches!(
        node.attributes().get("selectable"),
        Some(UiValue::Bool(true))
    )
}

fn node_tab_index(node: &UiNode) -> isize {
    match node.attributes().get("tab_index") {
        Some(UiValue::Integer(index)) => isize::try_from(*index).unwrap_or_default(),
        _ => 0,
    }
}

fn apply_tab_behavior(
    mut element: Stateful<Div>,
    node: &UiNode,
    implicit_tab_stop: bool,
    ancestor_disabled: bool,
    persistent: Option<&FocusHandle>,
) -> Stateful<Div> {
    // A node's own explicit focus declaration wins over its own `disabled`
    // (focusable disabled menu items), but a disabled ancestor removes every
    // descendant from the tab order.
    let tab_stop = if ancestor_disabled {
        false
    } else if node_has_focus_declaration(node) {
        node_tab_stop(node)
    } else {
        implicit_tab_stop
    };
    element = element.tab_index(node_tab_index(node)).tab_stop(tab_stop);
    // GPUI applies the element tab policy only to handles it creates itself; a
    // tracked persistent handle carries its own policy.
    if let Some(handle) = persistent {
        element = element.track_focus(
            &handle
                .clone()
                .tab_stop(tab_stop)
                .tab_index(node_tab_index(node)),
        );
    }
    if node.attributes().get("tab_group") == Some(&UiValue::Bool(true)) {
        element = element.tab_group();
    }
    element
}

fn interaction_element_id(retained_id: Option<NodeId>, path: &str) -> String {
    retained_id.map_or_else(|| path.to_owned(), |id| format!("gpui-rhai-node-{id}"))
}

/// The retained ids of one group of a parent's children, found once for all
/// of them: child `index` is what [`retained_child_id`] finds for it.
struct RetainedChildIds {
    tree: Vec<NodeId>,
    links: Vec<NodeId>,
}

impl RetainedChildIds {
    fn new(
        tree: Option<&RetainedUiTree>,
        links: Option<&BTreeMap<NodeId, Vec<crate::RetainedChildLink>>>,
        parent: Option<NodeId>,
        group: &str,
    ) -> Self {
        let Some(parent) = parent else {
            return Self {
                tree: Vec::new(),
                links: Vec::new(),
            };
        };
        let in_group = |child: &&crate::RetainedChildLink| child.group() == group;
        Self {
            tree: tree
                .and_then(|tree| tree.node(parent))
                .map_or_default(|node| {
                    node.children()
                        .filter(in_group)
                        .map(crate::RetainedChildLink::node)
                        .collect()
                }),
            links: links
                .and_then(|links| links.get(&parent))
                .map_or_default(|children| {
                    children
                        .iter()
                        .filter(in_group)
                        .map(crate::RetainedChildLink::node)
                        .collect()
                }),
        }
    }

    fn get(&self, index: usize) -> Option<NodeId> {
        self.tree
            .get(index)
            .or_else(|| self.links.get(index))
            .copied()
    }
}

fn retained_child_id(
    tree: Option<&RetainedUiTree>,
    links: Option<&BTreeMap<NodeId, Vec<crate::RetainedChildLink>>>,
    parent: Option<NodeId>,
    group: &str,
    index: usize,
) -> Option<NodeId> {
    let parent = parent?;
    tree.and_then(|tree| tree.node(parent))
        .and_then(|node| {
            node.children()
                .filter(|child| child.group() == group)
                .nth(index)
        })
        .or_else(|| {
            links
                .and_then(|links| links.get(&parent))
                .and_then(|children| {
                    children
                        .iter()
                        .filter(|child| child.group() == group)
                        .nth(index)
                })
        })
        .map(crate::RetainedChildLink::node)
}

fn styled_text(
    text: &str,
    spans: &[crate::Span],
    colors: &impl ColorResolver,
    motions: &BTreeMap<MotionKey, f64>,
    path: &str,
) -> StyledText {
    let mut offset = 0usize;
    let mut families = Vec::new();
    let highlights = spans.iter().filter_map(|span| {
        let start = offset;
        offset = offset.saturating_add(span.text().len());
        // A span role changes the face only: size and line height stay the paragraph's.
        let role = span
            .typography_role()
            .and_then(|role| colors.resolve_typography(role));
        if let Some(family) = role.as_ref().and_then(|role| role.family.clone()) {
            families.push((start..offset, SharedString::from(family)));
        }
        let style = HighlightStyle {
            color: span
                .color_value()
                .and_then(|color| colors.resolve(color))
                .map(|color| rgba(color.as_rgba_hex()).into()),
            background_color: span
                .background_value()
                .and_then(|color| colors.resolve(color))
                .map(|color| rgba(color.as_rgba_hex()).into()),
            font_weight: if span.is_bold() {
                Some(FontWeight::BOLD)
            } else {
                role.as_ref().map(|role| FontWeight(f32::from(role.weight)))
            },
            font_style: span.is_italic().then_some(FontStyle::Italic),
            underline: span.is_underlined().then(|| {
                let mut paint = gpui::UnderlineStyle {
                    thickness: px(1.0),
                    color: None,
                    #[cfg(feature = "vendor-gpui")]
                    paint_tag: None,
                    #[cfg(feature = "vendor-gpui")]
                    baseline_offset: None,
                    wavy: false,
                };
                if let Some(decoration) = span.underline_paint() {
                    paint.thickness = px(to_f32(decoration.width));
                    #[cfg(feature = "vendor-gpui")]
                    {
                        paint.paint_tag = decoration.hover.and_then(|_| u32::try_from(start).ok());
                    }
                    #[cfg(feature = "vendor-gpui")]
                    {
                        paint.baseline_offset =
                            decoration.baseline_offset.map(|offset| px(to_f32(offset)));
                    }
                    paint.color = colors
                        .resolve(&decoration.color)
                        .map(|color| rgba(color.as_rgba_hex()).into());
                }
                paint
            }),
            strikethrough: span
                .is_struck_through()
                .then_some(gpui::StrikethroughStyle {
                    thickness: px(1.0),
                    color: None,
                }),
            fade_out: span.key().and_then(|key| {
                motions
                    .get(&MotionKey::for_node(
                        &crate::motion::span_motion_path(path, key),
                        MotionProperty::Opacity,
                    ))
                    .map(|opacity| f64_to_f32(1.0 - opacity.clamp(0.0, 1.0)))
            }),
        };
        (style != HighlightStyle::default()).then_some((start..offset, style))
    });
    let highlights = highlights.collect::<Vec<_>>();
    let styled = StyledText::new(text.to_owned()).with_highlights(highlights);
    if families.is_empty() {
        styled
    } else {
        styled.with_font_family_overrides(families)
    }
}

fn render_canvas(
    element: impl ParentElement + IntoElement,
    scene: &crate::CanvasScene,
    colors: &impl ColorResolver,
    motion: crate::geometry::CanvasMotionTransform,
    retained_id: Option<NodeId>,
    geometry: &crate::GeometryRegistry,
) -> AnyElement {
    let scene = Rc::new(scene.clone());
    let layout_scene = Rc::clone(&scene);
    let colors = OwnedColorResolver::capture(colors);
    let geometry = geometry.clone();
    let canvas = gpui::canvas(
        move |bounds, window, _| {
            let [xx, xy, yx, yy, tx, ty] = window.visual_coordinates().coefficients();
            if let Some(node) = retained_id
                && let Ok(drawable) = crate::GeometryBounds::new(
                    f64::from(bounds.origin.x),
                    f64::from(bounds.origin.y),
                    f64::from(bounds.size.width),
                    f64::from(bounds.size.height),
                )
                && let Ok(placement) = crate::Affine2D::new(xx, yx, xy, yy, tx, ty)
            {
                let offset = window.pixel_snap_point(window.element_offset());
                geometry.update_canvas_drawable(
                    node,
                    drawable,
                    (f64::from(offset.x), f64::from(offset.y)),
                    placement,
                    layout_scene.viewport(drawable.width, drawable.height),
                );
            }
        },
        move |bounds, (), window, _| {
            paint_canvas_scene(bounds, &scene, &colors, motion, window);
        },
    )
    .size_full();
    element.child(canvas).into_any_element()
}

#[derive(Clone, Copy)]
struct CanvasDrawState {
    bounds: Bounds<Pixels>,
    motion: crate::geometry::CanvasMotionTransform,
    viewport: crate::canvas::CanvasViewport,
}

impl CanvasDrawState {
    fn point(&self, x: f64, y: f64) -> Point<Pixels> {
        let (x, y) = self.viewport.point(x, y);
        node_canvas_point(self.bounds, x, y, self.motion)
    }

    fn fixed_rect(&self, rect: crate::CanvasClipRect) -> Bounds<Pixels> {
        let rect = self.viewport.rect(rect);
        Bounds::new(
            self.bounds.origin + point(px(f64_to_f32(rect.x)), px(f64_to_f32(rect.y))),
            gpui::size(px(f64_to_f32(rect.width)), px(f64_to_f32(rect.height))),
        )
    }
}

fn paint_canvas_scene(
    bounds: Bounds<Pixels>,
    scene: &crate::CanvasScene,
    colors: &impl ColorResolver,
    motion: crate::geometry::CanvasMotionTransform,
    window: &mut Window,
) {
    // Resolve only while the native owner's text style is active. A captured
    // Rhai/theme foreground misses parent and own native hover/focus changes.
    let foreground = Rgba8::from_native_color(window.text_style().color);
    let Some(viewport) =
        scene.viewport(f64::from(bounds.size.width), f64::from(bounds.size.height))
    else {
        return;
    };
    let frame = CanvasDrawState {
        bounds,
        motion,
        viewport,
    };
    if let Some(bands) = scene.threshold_bands() {
        let viewport = scene.view_box().unwrap_or(crate::CanvasClipRect {
            x: 0.,
            y: 0.,
            width: f64::from(bounds.size.width),
            height: f64::from(bounds.size.height),
        });
        paint_canvas_bands(&frame, viewport, bands, colors, window);
    }
    for command in scene.commands() {
        match command {
            crate::CanvasCommand::Rect {
                x,
                y,
                width,
                height,
                fill: color,
                ..
            } => {
                if let Some(color) = canvas_paint_color(color, colors, foreground) {
                    paint_canvas_polygon(
                        [
                            (*x, *y),
                            (x + width, *y),
                            (x + width, y + height),
                            (*x, y + height),
                        ],
                        &frame,
                        rgba(color.as_rgba_hex()),
                        window,
                    );
                }
            }
            crate::CanvasCommand::Circle {
                center_x,
                center_y,
                radius,
                fill: color,
                ..
            } => {
                if let Some(color) = canvas_paint_color(color, colors, foreground) {
                    paint_canvas_dot(
                        &frame,
                        (*center_x, *center_y),
                        *radius,
                        color,
                        false,
                        window,
                    );
                }
            }
            crate::CanvasCommand::Line { .. }
            | crate::CanvasCommand::Path { .. }
            | crate::CanvasCommand::MorphPath { .. }
            | crate::CanvasCommand::MorphFillPath { .. } => {
                paint_canvas_path(&frame, command, colors, foreground, window);
            }
        }
    }
    if let Some(pulse) = scene.path_pulse()
        && let Some(color) = canvas_paint_color(&pulse.paint, colors, foreground)
    {
        let progress = motion.path_progress.unwrap_or(0.0);
        for (lag, scale) in [(0.05, 0.3), (0.03, 0.47), (0.015, 0.64)] {
            if let Some(sample) = pulse.sample(progress, lag) {
                paint_canvas_dot(
                    &frame,
                    (sample.x, sample.y),
                    pulse.radius * scale,
                    color.with_alpha_factor(scale),
                    false,
                    window,
                );
            }
        }
        if let Some(sample) = pulse.sample(progress, 0.0) {
            paint_canvas_dot(
                &frame,
                (sample.x, sample.y),
                pulse.radius,
                color,
                pulse.hollow,
                window,
            );
        }
    }
}

#[cfg(feature = "vendor-gpui")]
fn paint_canvas_bands(
    frame: &CanvasDrawState,
    viewport: crate::CanvasClipRect,
    bands: &crate::canvas::CanvasThresholdBands,
    colors: &impl ColorResolver,
    window: &mut Window,
) {
    let Some(fill) = resolve_background(&bands.fill, colors) else {
        return;
    };
    let foreground = window.text_style().color;
    let fill = match fill {
        gpui::Fill::Contextual(ink) => ink.resolve(foreground).into(),
        gpui::Fill::ContextualLayers(layers) => gpui::Fill::Layers(layers.resolve(foreground)),
        fill => fill,
    };
    let bounds = frame.fixed_rect(viewport);
    bands.for_each_span(frame.motion.path_progress.unwrap_or(1.), |left, right| {
        let left = left.max(viewport.x);
        let right = right.min(viewport.x + viewport.width);
        if right <= left {
            return;
        }
        let mask = ContentMask {
            bounds: frame.fixed_rect(crate::CanvasClipRect {
                x: left,
                width: right - left,
                ..viewport
            }),
        };
        window.with_content_mask(Some(mask), |window| match &fill {
            gpui::Fill::Color(color) => window.paint_quad(gpui::fill(bounds, *color)),
            gpui::Fill::Layers(layers) => {
                let _ = window.paint_layered_background(
                    bounds,
                    gpui::Corners::default(),
                    gpui::Edges::default(),
                    layers,
                );
            }
            _ => unreachable!("foreground was resolved"),
        });
    });
}

#[cfg(not(feature = "vendor-gpui"))]
fn paint_canvas_bands(
    frame: &CanvasDrawState,
    viewport: crate::CanvasClipRect,
    bands: &crate::canvas::CanvasThresholdBands,
    colors: &impl ColorResolver,
    window: &mut Window,
) {
    let Some(fill) = resolve_background(&bands.fill, colors) else {
        return;
    };
    let bounds = frame.fixed_rect(viewport);
    bands.for_each_span(frame.motion.path_progress.unwrap_or(1.), |left, right| {
        let left = left.max(viewport.x);
        let right = right.min(viewport.x + viewport.width);
        if right <= left {
            return;
        }
        let mask = ContentMask {
            bounds: frame.fixed_rect(crate::CanvasClipRect {
                x: left,
                width: right - left,
                ..viewport
            }),
        };
        window.with_content_mask(Some(mask), |window| {
            if let Some(color) = fill.color() {
                window.paint_quad(gpui::fill(bounds, color));
            }
        });
    });
}

fn paint_canvas_dot(
    frame: &CanvasDrawState,
    center: (f64, f64),
    radius: f64,
    color: Rgba8,
    hollow: bool,
    window: &mut Window,
) {
    let points = (0..48).map(|i| {
        let angle = std::f64::consts::TAU * f64::from(i) / 48.0;
        (
            center.0 + radius * angle.cos(),
            center.1 + radius * angle.sin(),
        )
    });
    let paint = rgba(color.as_rgba_hex());
    if !hollow {
        paint_canvas_polygon(points, frame, paint, window);
        return;
    }
    let thickness = (radius * frame.viewport.scale * 0.42).min(f64::from(f32::MAX));
    if !thickness.is_finite() || thickness <= 0.0 {
        return;
    }
    let mut path = gpui::PathBuilder::stroke(px(f64_to_f32(thickness)));
    for (i, (x, y)) in points.enumerate() {
        if i == 0 {
            path.move_to(frame.point(x, y));
        } else {
            path.line_to(frame.point(x, y));
        }
    }
    path.close();
    if let Ok(path) = path.build() {
        window.paint_path(path, paint);
    }
}

fn canvas_paint_color(
    color: &crate::PaintColor,
    colors: &impl ColorResolver,
    foreground: Rgba8,
) -> Option<Rgba8> {
    color.resolve_with(foreground, &mut |value| colors.resolve(value))
}

#[allow(clippy::too_many_lines)]
fn paint_canvas_path(
    frame: &CanvasDrawState,
    command: &crate::CanvasCommand,
    colors: &impl ColorResolver,
    foreground: Rgba8,
    window: &mut Window,
) {
    let Some(path) =
        command.native_path(frame.motion.path_progress, frame.viewport.scale, |x, y| {
            frame.point(x, y)
        })
    else {
        return;
    };
    let (paint, clip) = match command {
        crate::CanvasCommand::Line { color, .. } => (
            canvas_paint_color(color, colors, foreground)
                .map(|color| Background::from(rgba(color.as_rgba_hex()))),
            None,
        ),
        crate::CanvasCommand::Path {
            fill, stroke, clip, ..
        } => (
            stroke
                .as_ref()
                .and_then(|(color, _)| {
                    canvas_paint_color(color, colors, foreground)
                        .map(|color| Background::from(rgba(color.as_rgba_hex())))
                })
                .or_else(|| {
                    fill.as_ref()
                        .and_then(|fill| canvas_fill(fill, colors, foreground))
                }),
            *clip,
        ),
        crate::CanvasCommand::MorphPath {
            stroke: (color, _),
            clip,
            ..
        } => (
            canvas_paint_color(color, colors, foreground)
                .map(|color| Background::from(rgba(color.as_rgba_hex()))),
            *clip,
        ),
        crate::CanvasCommand::MorphFillPath { fill, clip, .. } => {
            (canvas_fill(fill, colors, foreground), *clip)
        }
        _ => return,
    };
    let Some(paint) = paint else {
        return;
    };
    if let Some(clip) = clip {
        let mask = ContentMask {
            bounds: frame.fixed_rect(clip),
        };
        window.with_content_mask(Some(mask), |window| window.paint_path(path, paint));
    } else {
        window.paint_path(path, paint);
    }
}

fn paint_canvas_polygon(
    points: impl IntoIterator<Item = (f64, f64)>,
    frame: &CanvasDrawState,
    paint: impl Into<Background>,
    window: &mut Window,
) {
    let mut points = points.into_iter();
    let Some((x, y)) = points.next() else {
        return;
    };
    let mut path = gpui::PathBuilder::fill();
    path.move_to(frame.point(x, y));
    for (x, y) in points {
        path.line_to(frame.point(x, y));
    }
    path.close();
    if let Ok(path) = path.build() {
        window.paint_path(path, paint.into());
    }
}

fn canvas_fill(
    fill: &crate::CanvasFill,
    colors: &impl ColorResolver,
    foreground: Rgba8,
) -> Option<Background> {
    match fill {
        crate::CanvasFill::Solid(color) => canvas_paint_color(color, colors, foreground)
            .map(|color| Background::from(rgba(color.as_rgba_hex()))),
        crate::CanvasFill::LinearGradient(gradient) => {
            let from = colors.resolve(&gradient.from)?;
            let to = colors.resolve(&gradient.to)?;
            Some(linear_gradient(
                f64_to_f32(gradient.angle_degrees),
                linear_color_stop(rgba(from.as_rgba_hex()), 0.0),
                linear_color_stop(rgba(to.as_rgba_hex()), 1.0),
            ))
        }
    }
}

fn node_canvas_point(
    bounds: Bounds<Pixels>,
    x: f64,
    y: f64,
    motion: crate::geometry::CanvasMotionTransform,
) -> Point<Pixels> {
    let (transformed_x, transformed_y) = crate::canvas::canvas_motion_point(
        f64::from(bounds.size.width),
        f64::from(bounds.size.height),
        x,
        y,
        motion,
    );
    point(
        bounds.origin.x + px(f64_to_f32(transformed_x)),
        bounds.origin.y + px(f64_to_f32(transformed_y)),
    )
}

// Build container-specific layout after rendering descendants. Large GPUI
// Div/Style temporaries must not live in every recursive renderer frame.
#[inline(never)]
fn populate_box<C: ColorResolver>(
    mut element: impl ParentElement + IntoElement + Styled,
    node: &UiNode,
    children: Vec<AnyElement>,
    style: &StyleProperties,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_id: Option<NodeId>,
) -> AnyElement {
    #[cfg(feature = "vendor-gpui")]
    if let Some(flow) = node.leading_float(environment.direction)
        && children.len() > 1
    {
        let mut children = children.into_iter();
        let figure = children.next().expect("figure precedes prose");
        let mut paragraphs = Vec::with_capacity(children.len());
        element = element.child(figure);
        for child in children {
            let paragraph = gpui::FloatParagraph::default();
            element = element.child(paragraph.wrap(child));
            paragraphs.push(paragraph);
        }
        return flow.wrap(
            decorate_scrollbars(element, node, environment, path, retained_id).into_any_element(),
            paragraphs,
        );
    }
    let element = if style.overflow_row() {
        let native = element.style();
        let mut row = gpui::Style {
            display: gpui::Display::Flex,
            ..gpui::Style::default()
        };
        row.flex_direction = native.flex_direction.unwrap_or_default();
        row.align_items = native.align_items;
        row.justify_content = native.justify_content;
        row.gap.width = native.gap.width.unwrap_or_default();
        let mut priorities = Vec::new();
        if let UiNodeKind::Box { children } | UiNodeKind::Fragment { children } = node.kind() {
            flattened_overflow_priorities(children, environment, &mut priorities);
        }
        debug_assert_eq!(priorities.len(), children.len());
        element.child(crate::overflow_row::OverflowRowElement {
            id: SharedString::from(format!(
                "{}:{}:overflow",
                environment.view_id,
                interaction_element_id(retained_id, path)
            )),
            row,
            cells: children
                .into_iter()
                .zip(priorities)
                .filter_map(|(element, (priority, visible, summary_for))| {
                    visible.then_some(crate::overflow_row::Cell {
                        element,
                        priority,
                        summary_for,
                    })
                })
                .collect(),
        })
    } else if let Some(columns) = style.auto_grid_columns() {
        let resolver = environment.resolver();
        let gap = |value: Option<Length>| {
            resolver
                .resolve_length(value.unwrap_or(Length::Pixels(0.0)))
                .unwrap_or(Length::Pixels(0.0))
        };
        element.child(crate::auto_grid::AutoGridElement {
            id: SharedString::from(format!("{}:{path}:auto-grid", environment.view_id)),
            columns: columns.resolved(|length| resolver.resolve_length(length)),
            report: environment
                .dispatcher
                .and_then(|dispatcher| dispatcher.presentation.clone())
                .map(|sink| (sink, path.to_owned(), retained_id)),
            gap_x: gap(style.gap_x()),
            gap_y: gap(style.gap_y()),
            rtl: environment.direction == TextDirection::RightToLeft,
            children,
        })
    } else if let Some(crate::table_layout::TableLayout::Resolved { extent }) = node.table_layout()
    {
        let mut track = div()
            .flex()
            .flex_col()
            .w(px(f64_to_f32(*extent)))
            .min_w(px(f64_to_f32(*extent)))
            .flex_shrink_0();
        if node.style().base.flex_grow == Some(true) {
            track = track.flex_1().min_h(px(0.0));
        }
        element.child(track.children(children))
    } else {
        element.children(children)
    };
    decorate_scrollbars(element, node, environment, path, retained_id).into_any_element()
}

fn flattened_overflow_priorities<C: ColorResolver>(
    children: &[UiNode],
    environment: &RenderEnvironment<'_, C>,
    output: &mut Vec<(Option<u16>, bool, Option<u16>)>,
) {
    for child in children {
        if let UiNodeKind::Fragment { children } = child.kind() {
            flattened_overflow_priorities(children, environment, output);
        } else {
            let scoped = environment.with_node_scope(child);
            let mut style = child.style().resolve(&scoped_interaction(&scoped));
            apply_signal_state_style(&mut style, environment.signals, child);
            output.push((
                style.overflow_priority(),
                style.display != Some(DisplayMode::None)
                    && child.attributes().get(crate::retained_page::PAGE_VISIBLE)
                        != Some(&UiValue::Bool(false)),
                child
                    .attributes()
                    .get(crate::overflow_row::SUMMARY_FOR)
                    .and_then(|value| {
                        if let UiValue::Integer(count) = value {
                            u16::try_from(*count).ok()
                        } else {
                            None
                        }
                    }),
            ));
        }
    }
}

fn render_image<C: ColorResolver>(
    element: impl ParentElement + IntoElement,
    node: &UiNode,
    source: &ImageSourceSpec,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_id: Option<NodeId>,
) -> AnyElement {
    let result = environment.assets.map_or_else(
        || Err("Image registry unavailable".to_owned()),
        |assets| {
            let handle = match source {
                ImageSourceSpec::Handle(handle) => Ok(handle.clone()),
                ImageSourceSpec::Asset(asset) => assets
                    .cached_image(asset)
                    .map(|image| image.opaque().clone()),
            };
            handle
                .and_then(|handle| assets.presentation_image(&handle))
                .map_err(|error| error.to_string())
        },
    );
    let identity = crate::image_element::ImagePresentationIdentity::Image {
        source: source.clone(),
        backing: result.as_ref().ok().map(|(backing, _)| Arc::clone(backing)),
    };
    let asset = match source {
        ImageSourceSpec::Asset(id) => Some(id.as_str().to_owned()),
        ImageSourceSpec::Handle(_) => None,
    };
    element
        .child(image_presentation(
            node,
            identity,
            result.map(|(_, source)| source),
            true,
            environment,
            path,
            retained_id,
            asset,
        ))
        .into_any_element()
}

fn render_inline_svg<C: ColorResolver>(
    element: impl ParentElement + IntoElement,
    node: &UiNode,
    source: &crate::InlineSvg,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_id: Option<NodeId>,
) -> AnyElement {
    let resolved_style = node.style().resolve(&scoped_interaction(environment));
    let fills_styled_box = resolved_style.width.is_some() || resolved_style.height.is_some();
    let image = environment.assets.map_or_else(
        || AssetRegistry::new().inline_svg_source(source),
        |assets| assets.inline_svg_source(source),
    );
    element
        .child(image_presentation(
            node,
            crate::image_element::ImagePresentationIdentity::Svg(source.clone()),
            Ok(image),
            fills_styled_box,
            environment,
            path,
            retained_id,
            None,
        ))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn image_presentation<C: ColorResolver>(
    node: &UiNode,
    identity: crate::image_element::ImagePresentationIdentity,
    source: Result<gpui::ImageSource, String>,
    fill_box: bool,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_id: Option<NodeId>,
    asset: Option<String>,
) -> crate::image_element::ImagePresentationElement {
    use crate::image_element::{
        ImageFallbackText, ImagePresentationElement, ImagePresentationReport,
    };
    let sink = environment
        .dispatcher
        .and_then(|dispatcher| dispatcher.presentation.clone());
    // Cached-lookup failures are already known while constructing this frame;
    // preserve their immediate Host report. Successful lookup is not proof of
    // decode recovery: only the native source lease may clear that diagnostic.
    if let (Some(sink), Err(error)) = (&sink, &source) {
        sink.image_result(path, retained_id, asset.as_deref(), Some(error.clone()));
    }
    let generation = sink.as_ref().map_or_else(
        crate::ScriptGeneration::default,
        crate::presentation_diagnostic::PresentationSink::generation,
    );
    let fallback = match node.attributes().get("image_fallback_text") {
        Some(UiValue::String(text)) => Some(ImageFallbackText {
            text: text.clone(),
            style: node
                .part_styles()
                .find(|(name, _)| *name == "image_fallback")
                .map_or_else(Style::new, |(_, style)| style.clone()),
            colors: OwnedColorResolver::capture(&environment.resolver()),
            direction: environment.direction,
        }),
        _ => None,
    };
    ImagePresentationElement {
        id: crate::image_element::presentation_id(path),
        identity,
        generation,
        source,
        fallback,
        report: ImagePresentationReport {
            sink,
            path: path.to_owned(),
            node: retained_id,
            asset,
        },
        fill_box,
    }
}

/// The rendered spec: window-wide ids and physical edges. The overlay is
/// scoped by the instance that declared it; a `parent` key names the nearest
/// enclosing overlay with that key, else one the same instance declared.
fn scoped_overlay_spec(
    spec: &OverlayNodeSpec,
    view_id: &str,
    direction: TextDirection,
    enclosing: Option<&OverlayScope<'_>>,
) -> OverlayNodeSpec {
    let mut rendered = spec.clone();
    let owner = spec.owner.as_ref();
    rendered.id = WindowOverlayCoordinator::scoped_id(view_id, owner, &rendered.id);
    rendered.parent = rendered.parent.as_ref().map(|parent| {
        enclosing
            .and_then(|scope| scope.find(parent))
            .cloned()
            .unwrap_or_else(|| WindowOverlayCoordinator::scoped_id(view_id, owner, parent))
    });
    rendered.placement = match (rendered.placement, direction) {
        (crate::OverlayPlacement::Start, TextDirection::LeftToRight)
        | (crate::OverlayPlacement::End, TextDirection::RightToLeft) => {
            crate::OverlayPlacement::Left
        }
        (crate::OverlayPlacement::End, TextDirection::LeftToRight)
        | (crate::OverlayPlacement::Start, TextDirection::RightToLeft) => {
            crate::OverlayPlacement::Right
        }
        (placement, _) => placement,
    };
    // Logical alignment along a horizontal cross axis follows the text direction.
    let horizontal_cross = matches!(
        rendered.placement,
        crate::OverlayPlacement::Top | crate::OverlayPlacement::Bottom
    );
    if horizontal_cross && direction == TextDirection::RightToLeft {
        rendered.align = match rendered.align {
            crate::OverlayAlign::Start => crate::OverlayAlign::End,
            crate::OverlayAlign::End => crate::OverlayAlign::Start,
            crate::OverlayAlign::Center => crate::OverlayAlign::Center,
        };
    }
    rendered
}

/// The overlay's `open_change` handler as the native element calls it.
fn overlay_open_change<C: ColorResolver>(
    node: &UiNode,
    environment: &RenderEnvironment<'_, C>,
    target: EventTargetContext,
) -> Option<crate::overlay_element::OpenChangeHandler> {
    node.handler("open_change").map(|handler| {
        let handler = handler.clone();
        let dispatcher = environment.dispatcher.cloned();
        Rc::new(move |open, window: &mut Window, cx: &mut App| {
            dispatch_ui_event(
                &handler,
                "open_change",
                UiValue::Bool(open),
                target.snapshot(),
                window,
                cx,
                dispatcher.as_ref(),
            );
        }) as crate::overlay_element::OpenChangeHandler
    })
}

fn native_overlay_element<C: ColorResolver>(
    node: &UiNode,
    trigger: &UiNode,
    content: &UiNode,
    spec: &OverlayNodeSpec,
    environment: &RenderEnvironment<'_, C>,
    boundary_fallback: Option<&UiNode>,
    (path, retained_id): (&str, Option<NodeId>),
) -> ScriptOverlayElement {
    let trigger_focusable = subtree_takes_focus(trigger, environment.inherited_disabled);
    let mut rendered_spec = scoped_overlay_spec(
        spec,
        environment.view_id,
        environment.direction,
        environment.overlay_scope,
    );
    if rendered_spec.kind == crate::OverlayKind::Tooltip {
        rendered_spec.open = environment
            .overlays
            .tooltip_visible(&rendered_spec.id, std::time::Instant::now());
    }
    let trigger = GpuiNodeRenderer::render_internal(
        trigger,
        environment,
        boundary_fallback,
        &format!("{path}/trigger"),
        retained_child_id(
            environment.retained,
            environment.retained_links,
            retained_id,
            "trigger",
            0,
        ),
    );
    // The panel holding focus itself is seen by `group_focus` styles in its
    // content (a panel's focus frame), as a focusable node's is in its subtree.
    let panel_focus = retained_id.and_then(|id| environment.focus_handles.get(&id).cloned());
    let scope = OverlayScope {
        local: &spec.id,
        id: rendered_spec.id.clone(),
        outer: environment.overlay_scope,
    };
    let content_environment = RenderEnvironment {
        focus: NodeFocus {
            owner: retained_id.is_some() && environment.focus_path.first() == retained_id.as_ref(),
            ..environment.focus
        },
        overlay_scope: Some(&scope),
        ..*environment
    };
    let content = GpuiNodeRenderer::render_internal(
        content,
        &content_environment,
        boundary_fallback,
        &format!("{path}/content"),
        retained_child_id(
            environment.retained,
            environment.retained_links,
            retained_id,
            "content",
            0,
        ),
    );
    let event_target = EventTargetContext::new(retained_id, environment.geometry.clone());
    let open_change = overlay_open_change(node, environment, event_target.clone());
    let panel_key = overlay_panel_key(
        node,
        environment.dispatcher,
        environment.direction,
        event_target,
    );
    let restore_focus_on_close =
        rendered_spec.modal || rendered_spec.kind == crate::OverlayKind::Menu;
    let overlay = ScriptOverlayElement::new(
        path,
        trigger,
        content,
        rendered_spec,
        open_change,
        panel_key,
        environment.overlays.clone(),
    );
    let backdrop_style = node.part_style("backdrop").map(|style| {
        let style = style.clone();
        let colors = OwnedColorResolver::capture(&environment.resolver());
        let direction = environment.direction;
        Rc::new(move |backdrop: Div| apply_style_override(backdrop, &style, &colors, direction))
            as crate::overlay_element::BackdropStyleHandler
    });
    overlay
        .with_backdrop_style(backdrop_style)
        .with_focus_ring(semantic_color(
            &environment.resolver(),
            "focus_ring",
            0x003b_82f6,
        ))
        .with_focus_surface(semantic_color(
            &environment.resolver(),
            "surface",
            0x0018_181b,
        ))
        .with_focus_indicators(environment.focus_indicators)
        .restore_focus_on_close(restore_focus_on_close)
        .with_trigger_focusable(trigger_focusable)
        .with_panel_focus(panel_focus)
        .with_identity(crate::overlay_element::OverlayIdentity {
            view_id: environment.view_id.to_owned(),
            owner: spec.owner.as_ref().map(ToString::to_string),
            local: spec.id.clone(),
        })
}

/// In an RTL stretching column, a child with a definite width belongs on the
/// start (right) edge; `apply_flex_alignment` mirrors `Start` to the right.
/// Swap `self_start` and `self_end` when `mirror`: they name the parent's cross
/// axis, which runs along the text except in a row (a row's is vertical).
fn mirror_self_alignment(style: &mut StyleProperties, mirror: bool) {
    if mirror {
        style.align_self = style.align_self.map(|align| match align {
            Align::Start => Align::End,
            Align::End => Align::Start,
            other => other,
        });
    }
}

fn rtl_start_edge(mut style: StyleProperties, rtl_stretch_parent: bool) -> StyleProperties {
    if rtl_stretch_parent && style.align_self.is_none() && style.width.is_some() {
        style.align_self = Some(Align::Start);
    }
    style
}

/// The outer box of a cache island's root rendered into a cached view: the
/// view's width, and nothing that places the root in its parent, which the
/// view's own layout did.
fn island_root_box(style: &mut StyleProperties, width: Pixels) {
    style.width = Some(Length::Pixels(f64::from(f32::from(width))).into());
    style.min_width = None;
    style.max_width = None;
    style.height = None;
    style.min_height = None;
    style.max_height = None;
    style.margin = crate::style::LayoutEdgeLengths::default();
    style.align_self = None;
    style.flex_grow = None;
    style.flex_grow_weight = None;
    style.set_flex_shrink(None);
    style.flex_basis = None;
}

/// Whether a node lays its children out in a flex column that does not wrap.
fn is_flex_column(style: &StyleProperties) -> bool {
    style.direction == Some(FlexDirection::Column)
        && !matches!(style.display, Some(DisplayMode::Grid | DisplayMode::None))
        && style.grid_columns.is_none()
        && !matches!(
            style.flex_wrap,
            Some(FlexWrapMode::Wrap | FlexWrapMode::WrapReverse)
        )
}

fn mix_bits(hash: u64, value: u64) -> u64 {
    (hash.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95)
}

fn length_bits(value: Option<Length>) -> u64 {
    match value {
        None => 0,
        Some(Length::Pixels(value)) => mix_bits(1, value.to_bits()),
        Some(Length::Rems(value)) => mix_bits(2, value.to_bits()),
        Some(Length::Relative(value)) => mix_bits(3, value.to_bits()),
        Some(Length::Token(token)) => mix_bits(4, token.identity_bits()),
    }
}

fn layout_length_bits(value: Option<crate::LayoutLength>) -> u64 {
    match value {
        None => 0,
        Some(crate::LayoutLength::Auto) => 5,
        Some(crate::LayoutLength::Definite(length)) => mix_bits(6, length_bits(Some(length))),
        Some(crate::LayoutLength::Signed(
            crate::SignedLength::Pixels(value)
            | crate::SignedLength::Rems(value)
            | crate::SignedLength::Relative(value),
        )) => mix_bits(7, value.to_bits()),
    }
}

/// Identifies a node's width when it does not depend on any content: an
/// absolute width that a row cannot shrink or grow, or a percentage of a
/// parent whose content width is itself identified. A stretched child takes
/// a percentage width ([`definite_stretch`]). Size limits and horizontal
/// margins are part of it.
fn node_width_anchor<C>(
    style: &StyleProperties,
    environment: &RenderEnvironment<'_, C>,
) -> Option<u64> {
    if style.position == Some(PositionMode::Absolute) || style.aspect_ratio().is_some() {
        return None;
    }
    let flexible_in_row = environment.row_parent
        && (style.effective_flex_shrink() != Some(0.0)
            || style.flex_grow == Some(true)
            || style.flex_grow_weight.is_some_and(|weight| weight > 0.0));
    let base = match style.width {
        Some(crate::LayoutLength::Definite(
            Length::Pixels(_) | Length::Rems(_) | Length::Token(_),
        )) if !flexible_in_row => 0x5f37_59df,
        // A share of the parent's content width, which a row child keeps
        // when it neither grows nor shrinks (a horizontal SplitPane's start).
        Some(crate::LayoutLength::Definite(Length::Relative(_))) if !flexible_in_row => {
            environment.island.width_anchor?
        }
        None | Some(crate::LayoutLength::Auto) if environment.island.block_parent => {
            environment.island.width_anchor?
        }
        // The room a row leaves its one growing child.
        None | Some(crate::LayoutLength::Auto) if environment.row_parent => {
            environment.island.room?
        }
        _ => return None,
    };
    let margin = &style.margin;
    Some(
        [
            layout_length_bits(style.width),
            layout_length_bits(style.min_width),
            layout_length_bits(style.max_width),
            layout_length_bits(margin.left),
            layout_length_bits(margin.right),
            layout_length_bits(margin.start),
            layout_length_bits(margin.end),
        ]
        .into_iter()
        .fold(base, mix_bits),
    )
}

/// The node's content width as its children see it: its own width without
/// its horizontal padding and borders. A grid or a wrapping row sizes its
/// children's room by their content.
fn content_width_anchor<C>(
    style: &StyleProperties,
    environment: &RenderEnvironment<'_, C>,
) -> Option<u64> {
    if style.overflow_row()
        || matches!(style.display, Some(DisplayMode::Grid))
        || style.grid_columns.is_some()
        || matches!(
            style.flex_wrap,
            Some(FlexWrapMode::Wrap | FlexWrapMode::WrapReverse)
        )
    {
        return None;
    }
    let anchor = node_width_anchor(style, environment)?;
    let (padding, border) = (&style.padding, &style.border_widths);
    Some(
        [
            padding.left,
            padding.right,
            padding.start,
            padding.end,
            border.left,
            border.right,
            border.start,
            border.end,
        ]
        .into_iter()
        .map(length_bits)
        .fold(anchor, mix_bits),
    )
}

/// The most children a row is checked for [`row_room`].
const ROW_ROOM_CHILDREN: usize = 8;

/// In a flex row that does not wrap and whose content width is `anchor`,
/// the one child that grows into the room the others leave, and an anchor
/// of that room: every other child has a definite width, or a share of the
/// row's, that it neither grows nor shrinks from, or takes no room, and the
/// growing one has an auto width and basis, a definite minimum (an automatic
/// one is its content's) and no maximum. A child's width signals count at
/// their current values, which the row reads again whenever they change; no
/// child's width may move with a motion or an interaction state.
fn row_room(
    node: &UiNode,
    style: &StyleProperties,
    anchor: u64,
    signals: &crate::SignalRegistry,
) -> Option<(usize, u64)> {
    if style.direction != Some(FlexDirection::Row)
        || !matches!(style.display, None | Some(DisplayMode::Flex))
        || style.grid_columns.is_some()
        || matches!(
            style.flex_wrap,
            Some(FlexWrapMode::Wrap | FlexWrapMode::WrapReverse)
        )
    {
        return None;
    }
    let UiNodeKind::Box { children } = node.kind() else {
        return None;
    };
    if children.len() > ROW_ROOM_CHILDREN {
        return None;
    }
    let definite = |length: Option<crate::LayoutLength>| {
        matches!(
            length,
            None | Some(crate::LayoutLength::Definite(
                Length::Pixels(_) | Length::Rems(_) | Length::Token(_)
            ))
        )
    };
    let mut grows = None;
    let mut hash = mix_bits(anchor, length_bits(style.gap_x()));
    for (index, child) in children.iter().enumerate() {
        let mut base = child.style().base.clone();
        apply_signal_style(&mut base, &node_signals(signals, child));
        let base = &base;
        let moves = width_may_move(child);
        if matches!(child.kind(), UiNodeKind::Fragment { .. }) || moves {
            return None;
        }
        if base.position == Some(PositionMode::Absolute)
            || base.display == Some(DisplayMode::None)
            || child.attributes().get(crate::retained_page::PAGE_VISIBLE)
                == Some(&UiValue::Bool(false))
        {
            // Out of the row's flow.
            hash = mix_bits(hash, 0x2f);
            continue;
        }
        let margin = &base.margin;
        let margins = [margin.left, margin.right, margin.start, margin.end];
        if !margins.iter().all(|margin| definite(*margin)) || base.aspect_ratio().is_some() {
            return None;
        }
        let growing = base.flex_grow == Some(true)
            || base.flex_grow_weight.is_some_and(|weight| weight > 0.0);
        let fixed = matches!(
            base.width,
            Some(crate::LayoutLength::Definite(
                Length::Pixels(_) | Length::Rems(_) | Length::Token(_) | Length::Relative(_)
            ))
        ) && base.effective_flex_shrink() == Some(0.0)
            && !growing
            && base.flex_basis.is_none()
            && definite(base.min_width)
            && definite(base.max_width);
        let room = growing
            && grows.is_none()
            && matches!(base.width, None | Some(crate::LayoutLength::Auto))
            && base.flex_basis.is_none()
            && base.min_width.is_some()
            && definite(base.min_width)
            && base.max_width.is_none();
        if room {
            grows = Some(index);
        } else if !fixed {
            return None;
        }
        hash = [
            u64::from(room),
            layout_length_bits(base.width),
            layout_length_bits(base.min_width),
            layout_length_bits(base.max_width),
        ]
        .into_iter()
        .chain(margins.into_iter().map(layout_length_bits))
        .fold(hash, mix_bits);
    }
    grows.map(|index| (index, hash))
}

/// Whether a node's width may change without its node changing: through a
/// motion, or an interaction state or signal style that sets a width
/// property. (A width signal binding is read at its current value.)
fn width_may_move(node: &UiNode) -> bool {
    let style = node.style();
    !node.motions().is_empty()
        || node.number_motion_binding().is_some()
        || crate::paint_motion::layout_size(node)
            .is_some_and(|transition| transition.axis() == crate::LayoutSizeAxis::Width)
        || !node.progress_motions().is_empty()
        || !node.timelines().is_empty()
        || node.signal_style().is_some_and(|signal| {
            signal.states.values().any(|state| {
                std::iter::once(&state.base)
                    .chain(
                        [
                            state.hover.as_deref(),
                            state.active.as_deref(),
                            state.focus.as_deref(),
                            state.group_focus.as_deref(),
                            state.group_hover.as_deref(),
                            state.focus_within.as_deref(),
                            state.disabled.as_deref(),
                        ]
                        .into_iter()
                        .flatten(),
                    )
                    .any(sets_width)
            })
        })
        || node
            .attributes()
            .keys()
            .any(|key| key.starts_with("layout_motion"))
        || [
            style.hover.as_deref(),
            style.active.as_deref(),
            style.focus.as_deref(),
            style.group_focus.as_deref(),
            style.group_hover.as_deref(),
            style.focus_within.as_deref(),
            style.disabled.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(sets_width)
}

/// Whether a style sets a property a node's width follows.
fn sets_width(state: &StyleProperties) -> bool {
    state.width.is_some()
        || state.min_width.is_some()
        || state.max_width.is_some()
        || state.flex_grow.is_some()
        || state.flex_grow_weight.is_some()
        || state.flex_shrink.is_some()
        || state.flex_basis.is_some()
        || state.display.is_some()
        || state.position.is_some()
        || state.layout_constraints.is_some()
        || state.margin != crate::style::LayoutEdgeLengths::default()
}

/// A stretched child takes its stretched width as a definite width.
///
/// Stretching is a property of the parent; without a definite width Taffy
/// first measures such a child at its content width and then lays it out again
/// at the stretched width, and the two passes compound at every nesting level
/// (a 28 ms frame for a `ListDetail` inside an `AppShell` became 0.4 ms).
///
/// Only where the two are the same box: a horizontal margin (auto or not)
/// takes its share out of the stretched width, which `width: 100%` would not.
fn definite_stretch(mut style: StyleProperties, stretch_parent: bool) -> StyleProperties {
    let margin = &style.margin;
    let horizontal_margin = [margin.left, margin.right, margin.start, margin.end]
        .into_iter()
        .flatten()
        .any(|value| !is_zero_length(value));
    if stretch_parent
        && !horizontal_margin
        && style.width.is_none()
        && style.align_self.is_none()
        && style.position != Some(PositionMode::Absolute)
    {
        style.width = Some(Length::Relative(1.0).into());
    }
    style
}

fn is_zero_length(value: crate::LayoutLength) -> bool {
    match value {
        crate::LayoutLength::Definite(Length::Pixels(pixels) | Length::Rems(pixels))
        | crate::LayoutLength::Signed(
            crate::SignedLength::Pixels(pixels) | crate::SignedLength::Rems(pixels),
        ) => pixels.abs() <= f64::EPSILON,
        _ => false,
    }
}

fn children_take_focus(node: &UiNode, disabled: bool) -> bool {
    match node.kind() {
        UiNodeKind::Box { children } | UiNodeKind::Fragment { children } => children
            .iter()
            .any(|child| subtree_takes_focus(child, disabled)),
        UiNodeKind::Overlay { trigger, .. } => subtree_takes_focus(trigger, disabled),
        UiNodeKind::ErrorBoundary { child, .. } => subtree_takes_focus(child, disabled),
        _ => false,
    }
}

/// Whether rendering `node` puts a tab stop anywhere in its subtree, by the same
/// policy as `apply_tab_behavior`: an explicit declaration wins, otherwise a click
/// or key handler makes a node a stop, and native primitives own their focus.
fn subtree_takes_focus(node: &UiNode, disabled: bool) -> bool {
    if node.attributes().get(crate::retained_page::PAGE_VISIBLE) == Some(&UiValue::Bool(false)) {
        return false;
    }
    let disabled = disabled || is_disabled(node);
    if disabled {
        return false;
    }
    if matches!(node.kind(), UiNodeKind::Custom { .. }) {
        return true;
    }
    if node_has_focus_declaration(node) && node_tab_stop(node) {
        return true;
    }
    if !node_has_focus_declaration(node) && !node.event_handlers("click").is_empty() {
        return true;
    }
    let children = children_take_focus(node, disabled);
    children || !node_has_focus_declaration(node) && !key_handler_bindings(node, false).is_empty()
}

fn overlay_panel_key(
    node: &UiNode,
    dispatcher: Option<&NodeEventDispatcher>,
    direction: TextDirection,
    target: EventTargetContext,
) -> Option<crate::overlay_element::PanelKeyHandler> {
    let handlers = node
        .handlers()
        .iter()
        .filter_map(|(event, bindings)| {
            let key = event.strip_prefix("key:")?;
            let binding = bindings
                .iter()
                .find(|binding| binding.phase() == crate::EventPhase::Target)?;
            let payload = binding
                .value()
                .or_else(|| node.node_payload(event))
                .cloned()
                .unwrap_or(UiValue::Null);
            Some((key.to_owned(), (binding.handler().clone(), payload)))
        })
        .collect::<BTreeMap<_, _>>();
    (!handlers.is_empty()).then(|| {
        let dispatcher = dispatcher.cloned();
        Rc::new(
            move |event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut App| {
                let key = logical_keyboard_key(event.keystroke.key.as_str(), direction);
                let Some((callback, payload)) = handlers.get(key) else {
                    return false;
                };
                dispatch_ui_event(
                    callback,
                    "key",
                    payload.clone(),
                    target.snapshot(),
                    window,
                    cx,
                    dispatcher.as_ref(),
                );
                true
            },
        ) as crate::overlay_element::PanelKeyHandler
    })
}

fn native_virtual_collection_element<C: ColorResolver>(
    spec: &crate::VirtualCollectionNodeSpec,
    node: &UiNode,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_id: Option<NodeId>,
) -> VirtualListEntityElement {
    let retained_roots: BTreeMap<String, NodeId> = retained_id.map_or_default(|node| {
        retained_children(environment.retained, environment.retained_links, node)
            .into_iter()
            .filter(|child| child.group() == "items")
            .zip(spec.realized.keys())
            .filter_map(|(child, index)| {
                crate::virtual_list_element::collection_item_key(spec, *index)
                    .map(|key| (format!("item:{key}"), child.node()))
            })
            .collect()
    });
    let runtime = owned_slot_runtime(environment, path, retained_roots);
    let mut content = spec.clone();
    content.item_height = spec
        .item_height
        .and_then(|length| environment.resolver().resolve_length(length));
    content.max_height = spec
        .max_height
        .and_then(|length| environment.resolver().resolve_length(length));
    VirtualListEntityElement::new_collection(
        path,
        content,
        runtime,
        retained_id,
        scrollbar_context(node, environment, path, retained_id),
        crate::ScrollbarSpec::from_node(node).unwrap_or_else(|| {
            crate::ScrollbarSpec::new("auto", "auto").expect("valid default policy")
        }),
    )
}

fn owned_slot_runtime<C: ColorResolver>(
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_roots: BTreeMap<String, NodeId>,
) -> NodeSlotRuntime {
    let retained_links = retained_link_subtrees(
        environment.retained,
        environment.retained_links,
        retained_roots.values().copied(),
    );
    // Owners go to their own map: in `focus_handles` every slot node would
    // track its owner's handle, and the owner's focus would resolve to the
    // last of them (a Table row took the table's keys).
    let focus_handles = environment.focus_handles.clone();
    let mut focus_owners = environment.focus_owners.clone();
    if let Some(tree) = environment.retained {
        let nodes = retained_links
            .iter()
            .flat_map(|(parent, children)| {
                std::iter::once(*parent).chain(children.iter().map(crate::RetainedChildLink::node))
            })
            .collect::<BTreeSet<_>>();
        for node in nodes {
            if let Some(focus) =
                primitive_focus_owner(Some(tree), Some(node), environment.focus_handles)
            {
                focus_owners.insert(node, focus);
            }
        }
    }
    NodeSlotRuntime {
        now: environment.now,
        clock: environment.clock.clone(),
        colors: OwnedColorResolver::capture(&environment.resolver()),
        theme_scopes: environment.theme_scopes.cloned().unwrap_or_default(),
        primitives: environment.primitives.clone(),
        assets: environment.assets.cloned().unwrap_or_default(),
        dispatcher: environment
            .dispatcher
            .cloned()
            .unwrap_or_else(|| NodeEventDispatcher::new(|_, _, _, _, _| EventPropagation::Handled)),
        overlays: environment.overlays.clone(),
        interactions: environment.interactions.clone(),
        motions: environment.motions.clone(),
        number_motion: environment.number_motion.cloned(),
        motion_preference: environment.motion_preference,
        motion_quality: environment.motion_quality,
        signals: environment.signals.clone(),
        geometry: environment.geometry.clone(),
        table_resize_viewport: environment.table_resize_viewport.cloned(),
        pointer_capture: environment.pointer_capture.clone(),
        focus_handles,
        focus_owners,
        scroll_handles: environment.scroll_handles.clone(),
        scroll_anchors: environment.scroll_anchors.clone(),
        wheel_parents: environment.wheel_parents.to_vec(),
        key_captures: environment.key_captures.to_vec(),
        intrinsic_size: environment.intrinsic_size.cloned(),
        virtual_requests: environment.virtual_requests.native_access(),
        text_selection: environment.text_selection.clone(),
        host_focus: environment.host_focus.cloned(),
        direction: environment.direction,
        locale: environment.locale.to_owned(),
        number: environment.number.cloned(),
        ambient_text_color: environment.ambient_text_color,
        environment: environment.environment,
        inherited_disabled: environment.inherited_disabled,
        focus_path: environment.focus_path.to_vec(),
        focus_indicators: environment.focus_indicators,
        owner_focused: environment.focus.owner,
        base_path: path.to_owned(),
        view_id: environment.view_id.to_owned(),
        semantics: environment.semantics.cloned().unwrap_or_default(),
        a11y_active: environment.a11y_active,
        window_drag: environment.window_drag,
        retained_roots,
        retained_links,
    }
}

fn render_table_layout<C: ColorResolver>(
    node: &UiNode,
    environment: &RenderEnvironment<'_, C>,
    path: &str,
    retained_id: Option<NodeId>,
) -> Option<AnyElement> {
    let crate::table_layout::TableLayout::Columns(columns) = node.table_layout()? else {
        return None;
    };
    let mut columns = columns.clone();
    collect_table_column_minima(node, &mut columns, environment, true);
    let mut style = node.style().resolve(environment.interaction);
    resolve_style_lengths(&mut style, &environment.resolver());
    let roots = retained_id
        .into_iter()
        .map(|root| ("table".to_owned(), root))
        .collect();
    let mut runtime = owned_slot_runtime(environment, path, roots);
    let scroll = retained_id.and_then(|root| environment.scroll_handles.get(&root).cloned());
    runtime.table_resize_viewport =
        retained_id.map(|node| crate::table_layout::TableResizeViewport {
            node,
            geometry: environment.geometry.clone(),
            scroll: scroll.clone(),
        });
    let table = node.clone();
    let root_path = path.to_owned();
    Some(
        crate::table_layout::TableViewportElement::new(
            &interaction_element_id(retained_id, path),
            columns,
            environment.signals.clone(),
            environment.direction,
            style,
            scroll,
            move |plan, border| {
                let mut table = table;
                table.resolve_table_layout(&plan, border);
                runtime.render_at(&table, &root_path, retained_id)
            },
        )
        .into_any_element(),
    )
}

fn collect_table_column_minima<C: ColorResolver>(
    node: &UiNode,
    columns: &mut [crate::table_layout::TableColumn],
    environment: &RenderEnvironment<'_, C>,
    root: bool,
) {
    if !root && node.table_layout().is_some() {
        return;
    }
    if let Some(column) = node.table_column().and_then(|index| columns.get_mut(index)) {
        let mut style = node.style().resolve(environment.interaction);
        resolve_style_lengths(&mut style, &environment.resolver());
        column.include_minimum_style(&style, environment.direction);
    }
    match node.kind() {
        UiNodeKind::Box { children } | UiNodeKind::Fragment { children } => {
            for child in children {
                collect_table_column_minima(child, columns, environment, false);
            }
        }
        UiNodeKind::VirtualCollection { spec } => {
            for child in spec.realized.values() {
                collect_table_column_minima(child, columns, environment, false);
            }
        }
        _ => {}
    }
}

fn retained_link_subtrees(
    tree: Option<&RetainedUiTree>,
    links: Option<&BTreeMap<NodeId, Vec<crate::RetainedChildLink>>>,
    roots: impl IntoIterator<Item = NodeId>,
) -> BTreeMap<NodeId, Vec<crate::RetainedChildLink>> {
    let mut result = BTreeMap::new();
    let mut pending = roots.into_iter().collect::<Vec<_>>();
    while let Some(node) = pending.pop() {
        let children = retained_children(tree, links, node);
        pending.extend(children.iter().map(crate::RetainedChildLink::node));
        result.insert(node, children);
    }
    result
}

fn retained_children(
    tree: Option<&RetainedUiTree>,
    links: Option<&BTreeMap<NodeId, Vec<crate::RetainedChildLink>>>,
    node: NodeId,
) -> Vec<crate::RetainedChildLink> {
    tree.and_then(|tree| tree.node(node))
        .map(|node| node.children().cloned().collect())
        .or_else(|| links.and_then(|links| links.get(&node)).cloned())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SampledWidth {
    Pixels(f64),
    ParentFraction(f64),
}

#[derive(Clone, Copy, Default)]
struct NodeMotionValues {
    opacity: Option<f64>,
    foreground_blur: Option<f64>,
    foreground_grayscale: Option<f64>,
    glyph_sweep: Option<f64>,
    background_position_x: Option<f64>,
    paint_reveal_x: Option<f64>,
    overlay_reveal: Option<f64>,
    translate_x: Option<f64>,
    translate_y: Option<f64>,
    // No relative translation and a zero fraction have identical semantics.
    translate_fraction: Point<f32>,
    rotate: Option<f64>,
    scale_x: Option<f64>,
    scale_y: Option<f64>,
    skew_x: Option<f64>,
    skew_y: Option<f64>,
    width: Option<SampledWidth>,
    flex_share: Option<f64>,
    strip_hint_shift: Option<f32>,
    partition: Option<crate::number_motion::SampledPartition>,
    number_value: Option<f64>,
    height: Option<f64>,
    clip_height: Option<f64>,
    path_progress: Option<f64>,
    primitive_progress: Option<f64>,
}

impl NodeMotionValues {
    fn set(&mut self, property: MotionProperty, value: f64) {
        let target = match property {
            MotionProperty::Opacity => &mut self.opacity,
            MotionProperty::ForegroundBlur => &mut self.foreground_blur,
            MotionProperty::ForegroundGrayscale => &mut self.foreground_grayscale,
            MotionProperty::GlyphSweep => &mut self.glyph_sweep,
            MotionProperty::BackgroundPositionX => &mut self.background_position_x,
            MotionProperty::PaintRevealX => &mut self.paint_reveal_x,
            MotionProperty::OverlayReveal => &mut self.overlay_reveal,
            MotionProperty::TranslateX => &mut self.translate_x,
            MotionProperty::TranslateY => &mut self.translate_y,
            MotionProperty::TranslateXFraction => {
                self.translate_fraction.x = f64_to_f32(value);
                return;
            }
            MotionProperty::TranslateYFraction => {
                self.translate_fraction.y = f64_to_f32(value);
                return;
            }
            MotionProperty::Rotate => &mut self.rotate,
            MotionProperty::ScaleX => &mut self.scale_x,
            MotionProperty::ScaleY => &mut self.scale_y,
            MotionProperty::SkewX => &mut self.skew_x,
            MotionProperty::SkewY => &mut self.skew_y,
            MotionProperty::Width => {
                // The fraction wins independent of map/insertion order.
                if !matches!(self.width, Some(SampledWidth::ParentFraction(_))) {
                    self.width = Some(SampledWidth::Pixels(value));
                }
                return;
            }
            MotionProperty::WidthFraction => {
                self.width = Some(SampledWidth::ParentFraction(value));
                return;
            }
            MotionProperty::Height => &mut self.height,
            MotionProperty::NumberValue => &mut self.number_value,
            // Read by the shared numerical frame, never an independent style.
            MotionProperty::NumberWeight => return,
            MotionProperty::ClipHeight => &mut self.clip_height,
            MotionProperty::PathProgress => &mut self.path_progress,
            MotionProperty::PrimitiveProgress => &mut self.primitive_progress,
        };
        *target = Some(value);
    }

    fn canvas_transform(&self) -> crate::geometry::CanvasMotionTransform {
        crate::geometry::CanvasMotionTransform {
            rotate: self.rotate.unwrap_or(0.0),
            scale_x: self.scale_x.unwrap_or(1.0),
            scale_y: self.scale_y.unwrap_or(1.0),
            skew_x: self.skew_x.unwrap_or(0.0),
            skew_y: self.skew_y.unwrap_or(0.0),
            path_progress: self.path_progress,
        }
    }

    fn element_transform(
        &self,
        base: Option<crate::ElementTransform>,
        signals: &NodeSignalValues,
    ) -> Option<crate::ElementTransform> {
        let base = base.unwrap_or_default();
        let sample_scale = |scale: f64| {
            if scale.abs() < 1.0e-6 {
                0.
            } else {
                scale.clamp(-16., 16.)
            }
        };
        crate::ElementTransform {
            rotate: signals.rotate.or(self.rotate).unwrap_or(base.rotate),
            scale_x: sample_scale(signals.scale_x.or(self.scale_x).unwrap_or(base.scale_x)),
            scale_y: sample_scale(signals.scale_y.or(self.scale_y).unwrap_or(base.scale_y)),
            skew_x: self.skew_x.unwrap_or(base.skew_x).clamp(-89., 89.),
            skew_y: self.skew_y.unwrap_or(base.skew_y).clamp(-89., 89.),
            ..base
        }
        .validated()
        .ok()
    }
}

#[derive(Clone, Debug, Default)]
struct NodeSignalValues {
    opacity: Option<f64>,
    translate_x: Option<f64>,
    translate_y: Option<f64>,
    rotate: Option<f64>,
    scale_x: Option<f64>,
    scale_y: Option<f64>,
    width: Option<f64>,
    width_override: Option<f64>,
    height: Option<f64>,
    height_override: Option<f64>,
    background: Option<ColorValue>,
    text_color: Option<ColorValue>,
    border_color: Option<ColorValue>,
}

fn node_signals(registry: &crate::SignalRegistry, node: &UiNode) -> NodeSignalValues {
    let mut values = NodeSignalValues::default();
    for (property, signal) in node.signal_bindings() {
        let Ok(value) = registry.read(signal) else {
            continue;
        };
        match (property, value) {
            (crate::SignalProperty::Opacity, crate::SignalValue::Float(value)) => {
                values.opacity = Some(value);
            }
            (crate::SignalProperty::TranslateX, crate::SignalValue::Float(value)) => {
                values.translate_x = Some(value);
            }
            (
                crate::SignalProperty::TranslateXOverride,
                crate::SignalValue::OptionalFloat(value),
            ) => {
                values.translate_x = value;
            }
            (crate::SignalProperty::TranslateY, crate::SignalValue::Float(value)) => {
                values.translate_y = Some(value);
            }
            (
                crate::SignalProperty::TranslateYOverride,
                crate::SignalValue::OptionalFloat(value),
            ) => {
                values.translate_y = value;
            }
            (crate::SignalProperty::Rotate, crate::SignalValue::Float(value)) => {
                values.rotate = Some(value);
            }
            (crate::SignalProperty::RotateOverride, crate::SignalValue::OptionalFloat(value)) => {
                values.rotate = value;
            }
            (crate::SignalProperty::ScaleX, crate::SignalValue::Float(value)) => {
                values.scale_x = Some(value);
            }
            (crate::SignalProperty::ScaleXOverride, crate::SignalValue::OptionalFloat(value)) => {
                values.scale_x = value;
            }
            (crate::SignalProperty::ScaleY, crate::SignalValue::Float(value)) => {
                values.scale_y = Some(value);
            }
            (crate::SignalProperty::ScaleYOverride, crate::SignalValue::OptionalFloat(value)) => {
                values.scale_y = value;
            }
            (crate::SignalProperty::Width, crate::SignalValue::Float(value)) => {
                values.width = Some(value);
            }
            (crate::SignalProperty::WidthOverride, crate::SignalValue::OptionalFloat(value)) => {
                values.width_override = value;
            }
            (crate::SignalProperty::Height, crate::SignalValue::Float(value)) => {
                values.height = Some(value);
            }
            (crate::SignalProperty::HeightOverride, crate::SignalValue::OptionalFloat(value)) => {
                values.height_override = value;
            }
            (crate::SignalProperty::Background, crate::SignalValue::Color(value)) => {
                values.background = Some(value);
            }
            (crate::SignalProperty::TextColor, crate::SignalValue::Color(value)) => {
                values.text_color = Some(value);
            }
            (crate::SignalProperty::BorderColor, crate::SignalValue::Color(value)) => {
                values.border_color = Some(value);
            }
            _ => debug_assert!(false, "validated signal binding changed type"),
        }
    }
    values
}

fn apply_canvas_signal_transform(motion: &mut NodeMotionValues, signals: &NodeSignalValues) {
    motion.rotate = signals.rotate.or(motion.rotate);
    motion.scale_x = signals.scale_x.or(motion.scale_x);
    motion.scale_y = signals.scale_y.or(motion.scale_y);
}

/// Merge the variant a node's string signal currently selects.
fn apply_signal_state_style(
    style: &mut StyleProperties,
    registry: &crate::SignalRegistry,
    node: &UiNode,
) {
    let Some(signal_style) = node.signal_style() else {
        return;
    };
    if let Ok(crate::SignalValue::String(state)) = registry.read(&signal_style.signal)
        && let Some(variant) = signal_style.states.get(&state)
    {
        style.merge(&variant.base);
    }
}

fn apply_signal_style(style: &mut StyleProperties, values: &NodeSignalValues) {
    if let Some(width) = values.width {
        style.width = Some(Length::Pixels(width.max(0.0)).into());
    }
    if let Some(width) = values.width_override {
        style.width = Some(Length::Pixels(width.max(0.0)).into());
        style.flex_basis = None;
        style.flex_grow = Some(false);
        style.flex_grow_weight = None;
        style.set_flex_shrink(Some(false));
    }
    if let Some(height) = values.height {
        style.height = Some(Length::Pixels(height.max(0.0)).into());
    }
    if let Some(height) = values.height_override {
        style.height = Some(Length::Pixels(height.max(0.0)).into());
        style.flex_basis = None;
        style.flex_grow = Some(false);
        style.flex_grow_weight = None;
        style.set_flex_shrink(Some(false));
    }
    if let Some(background) = &values.background {
        style.background = Some(Box::new(crate::BackgroundFill::Solid(
            background.clone().into(),
        )));
    }
    if let Some(text_color) = &values.text_color {
        style.text_color = Some(text_color.clone());
    }
    if let Some(border_color) = &values.border_color {
        style.border_color = Some(border_color.clone().into());
    }
}

fn node_motion(values: &BTreeMap<MotionKey, f64>, path: &str) -> NodeMotionValues {
    // A node's keys sort together, from its first property on.
    let first = MotionKey::for_node(path, MotionProperty::Opacity);
    let mut motion = NodeMotionValues::default();
    for (key, value) in values.range(&first..) {
        if key.component != first.component {
            break;
        }
        motion.set(key.property, *value);
    }
    motion
}

fn apply_motion_dimensions(style: &mut StyleProperties, values: &NodeMotionValues) {
    if let Some(width) = values.width {
        style.width = Some(
            match width {
                SampledWidth::Pixels(width) => Length::Pixels(width.max(0.0)),
                SampledWidth::ParentFraction(fraction) => {
                    Length::Relative(fraction.clamp(0.0, 1.0))
                }
            }
            .into(),
        );
    }
    if let Some(share) = values.flex_share {
        // A zero slot is absent from layout, including its adjacent gap.
        // A positive slot leaves gaps and authored minimums to native flex.
        style.display = Some(if share > 0.0 {
            DisplayMode::Flex
        } else {
            DisplayMode::None
        });
        style.width = None;
        style.flex_basis = Some(Length::Pixels(0.0).into());
        style.flex_grow = None;
        style.flex_grow_weight = Some(share.clamp(0.0, 100.0));
    }
    if let Some(height) = values.height {
        style.height = Some(Length::Pixels(height.max(0.0)).into());
    }
    if let Some(height) = values.clip_height {
        style.height = Some(Length::Pixels(height.max(0.0)).into());
    }
    if let Some(placement) = values.partition {
        use crate::number_motion::SampledPartition;
        let (start, top) = match placement {
            SampledPartition::Visibility(show) => {
                style.visible = Some(show);
                return;
            }
            SampledPartition::Tile([start, top, width, height]) => {
                style.width = Some(Length::Relative(width).into());
                style.height = Some(Length::Relative(height).into());
                (Length::Relative(start), Length::Relative(top))
            }
            SampledPartition::Tooltip([left, top, width, max_height]) => {
                style.width = Some(Length::Pixels(width).into());
                style.max_height = Some(Length::Pixels(max_height).into());
                (Length::Pixels(left), Length::Pixels(top))
            }
            SampledPartition::Collapsed => {
                style.visible = Some(false);
                style.width = Some(Length::Pixels(0.0).into());
                style.height = Some(Length::Pixels(0.0).into());
                (Length::Pixels(0.0), Length::Pixels(0.0))
            }
        };
        style.position = Some(PositionMode::Absolute);
        style.left = None;
        style.right = None;
        style.bottom = None;
        style.inset_start = Some(start.into());
        style.inset_end = None;
        style.top = Some(top.into());
    }
}

fn fractional_offset(size: gpui::Size<Pixels>, fraction: Point<f32>) -> Point<Pixels> {
    point(size.width * fraction.x, size.height * fraction.y)
}

fn translated(
    element: AnyElement,
    x: Option<f64>,
    y: Option<f64>,
    fraction: Point<f32>,
) -> AnyElement {
    let offset = point(
        px(f64_to_f32(x.unwrap_or(0.0))),
        px(f64_to_f32(y.unwrap_or(0.0))),
    );
    if offset == Point::default() && fraction == Point::default() {
        element
    } else {
        TranslatedElement {
            child: Some(element),
            offset,
            fraction,
        }
        .into_any_element()
    }
}

pub(crate) fn f64_to_f32(value: f64) -> f32 {
    value.to_string().parse().unwrap_or_else(|_| {
        if value.is_sign_negative() {
            f32::MIN
        } else {
            f32::MAX
        }
    })
}

struct TranslatedElement {
    child: Option<AnyElement>,
    offset: Point<Pixels>,
    fraction: Point<f32>,
}

#[derive(Clone, Debug)]
struct ActiveTextSelection {
    owner: String,
    node: Option<NodeId>,
    text: String,
    range: Option<(usize, usize)>,
    bounds: Bounds<Pixels>,
}

/// One active text selection per mounted script view.
#[derive(Clone, Debug, Default)]
pub(crate) struct TextSelectionRegistry {
    active: Rc<RefCell<Option<ActiveTextSelection>>>,
}

impl TextSelectionRegistry {
    fn begin(&self, owner: String, node: Option<NodeId>, text: String, bounds: Bounds<Pixels>) {
        self.active.borrow_mut().replace(ActiveTextSelection {
            owner,
            node,
            text,
            range: None,
            bounds,
        });
    }

    fn update(
        &self,
        owner: &str,
        text: &str,
        bounds: Bounds<Pixels>,
        range: (usize, usize),
    ) -> bool {
        let mut active = self.active.borrow_mut();
        let Some(selection) = active.as_mut().filter(|selection| selection.owner == owner) else {
            return false;
        };
        if selection.text != text {
            active.take();
            return false;
        }
        selection.range = (range.1 > range.0).then_some(range);
        selection.bounds = bounds;
        true
    }

    fn range(&self, owner: &str, text: &str) -> Option<(usize, usize)> {
        let mut active = self.active.borrow_mut();
        let selection = active.as_ref()?;
        if selection.owner != owner {
            return None;
        }
        if selection.text != text {
            active.take();
            return None;
        }
        selection.range
    }

    fn owns(&self, owner: &str) -> bool {
        self.active
            .borrow()
            .as_ref()
            .is_some_and(|selection| selection.owner == owner)
    }

    pub(crate) fn selected_text(&self, tree: &RetainedUiTree) -> Option<String> {
        let active = self.active.borrow();
        let selection = active.as_ref()?;
        // Retain the range for reveal, but invisible content cannot take a
        // keyboard Copy action from the tab list or another visible owner.
        if selection
            .node
            .is_some_and(|node| !tree.is_page_visible(node))
        {
            return None;
        }
        let (start, end) = selection.range?;
        selection.text.get(start..end).map(ToOwned::to_owned)
    }

    pub(crate) fn clear_outside(&self, position: Point<Pixels>) -> bool {
        let mut active = self.active.borrow_mut();
        if active
            .as_ref()
            .is_some_and(|selection| !selection.bounds.contains(&position))
        {
            active.take();
            true
        } else {
            false
        }
    }

    pub(crate) fn retain(&self, tree: &RetainedUiTree) {
        let mut active = self.active.borrow_mut();
        if active
            .as_ref()
            .and_then(|selection| selection.node)
            .is_some_and(|node| tree.node(node).is_none())
        {
            active.take();
        }
    }
}

/// Drag-to-select text for a `text().selectable(true)` node. Selection is
/// single-node and retained by stable node identity. Clipboard mutation is
/// deliberately handled by the host's normal copy action, not mouse-up.
struct SelectableText {
    id: ElementId,
    owner: String,
    node: Option<NodeId>,
    text: StyledText,
    highlight: Rgba8,
    selection: TextSelectionRegistry,
    host_focus: Option<FocusHandle>,
    capture: Option<TextAnchorCapture>,
}

#[derive(Default)]
struct SelectableTextState {
    anchor: Rc<std::cell::Cell<Option<usize>>>,
}

impl SelectableText {
    fn new(
        owner: String,
        node: Option<NodeId>,
        text: &str,
        highlight: Rgba8,
        selection: TextSelectionRegistry,
        host_focus: Option<FocusHandle>,
    ) -> Self {
        Self {
            id: ElementId::Name(SharedString::from(format!("{owner}/selectable"))),
            owner,
            node,
            text: StyledText::new(text.to_owned()),
            highlight,
            selection,
            host_focus,
            capture: None,
        }
    }
}

pub(crate) fn selectable_text_element(
    owner: String,
    text: &str,
    highlight: Rgba8,
    selection: TextSelectionRegistry,
    host_focus: Option<FocusHandle>,
) -> AnyElement {
    SelectableText::new(owner, None, text, highlight, selection, host_focus).into_any_element()
}

struct TextAnchorCapture {
    plan: crate::text_anchors::TextAnchorPlan,
    node: NodeId,
    geometry: crate::GeometryRegistry,
}

impl TextAnchorCapture {
    fn new(node: &UiNode, id: Option<NodeId>, geometry: &crate::GeometryRegistry) -> Option<Self> {
        Some(Self {
            plan: node.text_anchor_plan()?.clone(),
            node: id?,
            geometry: geometry.clone(),
        })
    }

    fn capture(&self, layout: &gpui::TextLayout, window: &Window) {
        if self.geometry.can_capture_text_anchors(self.node)
            && let Some(snapshot) = self.plan.project(layout, window)
        {
            self.geometry.capture_text_anchors(self.node, snapshot);
        }
    }
}

/// Delegates layout and paint to the real text element. The projection is
/// captured from the paint-time coordinate stack, including the actual clip
/// and any ancestor or direct affine transforms.
struct AnchoredText {
    text: StyledText,
    capture: TextAnchorCapture,
}

#[cfg(feature = "vendor-gpui")]
impl IntoElement for AnchoredText {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for AnchoredText {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        self.text.request_layout(id, inspector, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.text.prepaint(id, inspector, bounds, state, window, cx);
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut (),
        prepaint: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.text
            .paint(id, inspector, bounds, state, prepaint, window, cx);
        self.capture.capture(self.text.layout(), window);
    }
}

/// Lazy projection shared by paint and pointer handlers for this shape.
/// Idle selectable text does not copy or walk the shaped glyph runs.
struct TextSelectionFrame {
    layout: gpui::TextLayout,
    align: gpui::TextAlign,
    text: std::cell::OnceCell<String>,
    geometry: std::cell::OnceCell<Option<crate::text_geometry::TextGeometry>>,
}

impl TextSelectionFrame {
    fn text(&self) -> &str {
        self.text.get_or_init(|| self.layout.text())
    }

    fn geometry(&self) -> Option<&crate::text_geometry::TextGeometry> {
        self.geometry
            .get_or_init(|| {
                crate::text_geometry::TextGeometry::from_painted(
                    &self.layout,
                    self.align,
                    self.text(),
                )
            })
            .as_ref()
    }

    fn hit(&self, point: Point<Pixels>) -> usize {
        if let Some(geometry) = self.geometry() {
            geometry.hit(point)
        } else {
            // Unprojectable text (e.g. a native clamp) still uses the
            // layout's existing input behavior instead of inventing a row.
            let (Ok(index) | Err(index)) = self.layout.index_for_position(point);
            index
        }
    }
}

impl Element for SelectableText {
    type RequestLayoutState = ();
    type PrepaintState = gpui::Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.text.request_layout(None, inspector_id, window, cx)
    }

    #[allow(clippy::too_many_lines)]
    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> gpui::Hitbox {
        self.text
            .prepaint(None, inspector_id, bounds, state, window, cx);
        window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(global_id) = global_id else {
            self.text
                .paint(None, inspector_id, bounds, state, &mut (), window, cx);
            return;
        };
        let frame = Rc::new(TextSelectionFrame {
            layout: self.text.layout().clone(),
            align: window.text_style().text_align,
            text: std::cell::OnceCell::new(),
            geometry: std::cell::OnceCell::new(),
        });
        let highlight = rgba(self.highlight.as_rgba_hex());
        let anchor = window.with_element_state::<SelectableTextState, _>(global_id, |prev, _| {
            let prev = prev.unwrap_or_default();
            (prev.anchor.clone(), prev)
        });

        // Highlight under the glyphs: paint quads first, text second.
        if self.selection.owns(&self.owner)
            && let Some((start, end)) = self.selection.range(&self.owner, frame.text())
            && let Some(geometry) = frame.geometry()
        {
            for rect in geometry.byte_range(start..end) {
                window.paint_quad(gpui::fill(rect, highlight));
            }
        }
        self.text
            .paint(None, inspector_id, bounds, state, &mut (), window, cx);
        if let Some(capture) = &self.capture {
            capture.capture(self.text.layout(), window);
        }
        window.set_cursor_style(CursorStyle::IBeam, hitbox);

        let coordinates = window.visual_coordinates();
        let presented_hit = coordinates
            .visual_bounds(hitbox.bounds)
            .unwrap_or(hitbox.bounds);
        let presented_text = coordinates
            .visual_bounds(frame.layout.bounds())
            .unwrap_or_else(|| frame.layout.bounds());

        {
            let anchor = anchor.clone();
            let frame = frame.clone();
            let hitbox = hitbox.clone();
            let owner = self.owner.clone();
            let node = self.node;
            let selection = self.selection.clone();
            let host_focus = self.host_focus.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase.bubble()
                    && event.button == MouseButton::Left
                    && hitbox.is_hovered(window)
                    && let Some(point) = window.event_position_in_layout(event.position)
                {
                    let index = frame.hit(point);
                    anchor.set(Some(index));
                    selection.begin(owner.clone(), node, frame.text().to_owned(), presented_hit);
                    if let Some(focus) = &host_focus {
                        focus.focus(window, cx);
                    }
                    window.refresh();
                }
            });
        }
        {
            let anchor = anchor.clone();
            let frame = frame.clone();
            let owner = self.owner.clone();
            let selection = self.selection.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase.bubble()
                    && event.pressed_button == Some(MouseButton::Left)
                    && let Some(from) = anchor.get()
                    && let Some(point) = window.event_position_in_layout(event.position)
                {
                    let to = frame.hit(point);
                    let range = (from.min(to), from.max(to));
                    if !selection.update(&owner, frame.text(), presented_text, range) {
                        anchor.take();
                        return;
                    }
                    if range.1 > range.0 {
                        cx.stop_propagation();
                    }
                    window.refresh();
                }
            });
        }
        {
            let owner = self.owner.clone();
            let selection = self.selection.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase.bubble() && event.button == MouseButton::Left && anchor.take().is_some() {
                    if selection.range(&owner, frame.text()).is_some() {
                        cx.stop_propagation();
                    }
                    window.refresh();
                }
            });
        }
    }
}

#[cfg(feature = "vendor-gpui")]
impl IntoElement for SelectableText {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

fn layout_motion_spec(node: &UiNode, now: Instant) -> Option<LayoutMotionRenderSpec> {
    let duration_ms = match node.attributes().get("layout_motion_duration_ms") {
        Some(UiValue::Integer(value)) => u64::try_from(*value).ok()?,
        _ => return None,
    };
    let easing = match node.attributes().get("layout_motion_easing") {
        Some(UiValue::String(value)) => crate::MotionEasing::parse(value).ok()?,
        _ => crate::MotionEasing::EaseOut,
    };
    let shared = match (
        crate::motion::scoped_shared_layout_group(node),
        node.attributes().get("shared_layout_id"),
    ) {
        (Some(group), Some(UiValue::String(id))) => Some((group, id.clone())),
        _ => None,
    };
    Some(LayoutMotionRenderSpec {
        now,
        duration: std::time::Duration::from_millis(duration_ms),
        easing,
        shared,
    })
}

struct GeometryTrackedElement {
    child: Option<AnyElement>,
    node: NodeId,
    /// The node has an element ref: it records a hitbox over its visual
    /// bounds, under its ancestors' clip and in its place in paint order.
    hit_area: bool,
    repeat_press: Option<(
        crate::interaction::WindowInteractionCoordinator,
        crate::interaction::InteractionOwner,
    )>,
    /// A Canvas node, whose drawable bounds are kept relative to its element
    /// offset.
    canvas: bool,
    registry: crate::GeometryRegistry,
    translate_x: f64,
    translate_y: f64,
    translate_fraction: Point<f32>,
    affine: Option<crate::ElementTransform>,
    layout_motion: Option<LayoutMotionRenderSpec>,
    #[cfg_attr(not(feature = "vendor-gpui"), allow(dead_code))]
    size_motion: Option<LayoutSizeMotionBinding>,
    progress_motions: Vec<crate::MotionProgressBinding>,
    press_motion_enabled: bool,
    signal_motion_targets: BTreeMap<crate::MotionProperty, bool>,
    scroll_handles: Vec<ScrollHandle>,
    focus_handle: Option<FocusHandle>,
    now: Instant,
    motion_preference: crate::MotionPreference,
}

#[cfg_attr(not(feature = "vendor-gpui"), allow(dead_code))]
struct LayoutSizeMotionBinding {
    driver: Rc<LayoutSizeMotionFn>,
    path: String,
    content: String,
    explicit_axis: Option<crate::LayoutSizeAxis>,
    transition: crate::paint_motion::PaintTransition,
}

fn layout_size_binding<C: ColorResolver>(
    node: &UiNode,
    style: &StyleProperties,
    path: &str,
    owner: NodeId,
    environment: &RenderEnvironment<'_, C>,
) -> Option<LayoutSizeMotionBinding> {
    let transition = crate::paint_motion::layout_size(node)?;
    if transition.explicit_axis.is_none() && !matches!(style.width, None | Some(LayoutLength::Auto))
    {
        return None;
    }
    Some(LayoutSizeMotionBinding {
        driver: environment.dispatcher?.size_motion.clone()?,
        path: crate::motion::retained_node_path(path, owner),
        content: transition.key.to_owned(),
        explicit_axis: transition.explicit_axis,
        transition: transition.timing,
    })
}

#[derive(Clone, Debug)]
struct LayoutMotionRenderSpec {
    now: Instant,
    duration: std::time::Duration,
    easing: crate::MotionEasing,
    shared: Option<(String, String)>,
}

impl Element for GeometryTrackedElement {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut child = self.child.take().expect("tracked element renders once");
        let layout = child.request_layout(window, cx);
        #[cfg(feature = "vendor-gpui")]
        if let Some(binding) = &self.size_motion {
            let spec = crate::paint_motion::LayoutSizeTransition {
                key: &binding.content,
                explicit_axis: binding.explicit_axis,
                timing: binding.transition,
            };
            let axis = spec.axis();
            if let Some((from, progress)) = (binding.driver)(
                &binding.path,
                self.node,
                self.registry
                    .get(self.node)
                    .map(|geometry| axis.extent(geometry.layout)),
                spec,
                self.now,
                window,
            ) {
                let from = Some(px(f64_to_f32(from)));
                let origin_size = match axis {
                    crate::LayoutSizeAxis::Width => gpui::size(from, None),
                    crate::LayoutSizeAxis::Height => gpui::size(None, from),
                };
                // One real layout ID supplies sibling layout, paint, semantics
                // and native hits at the same interpolated size.
                let _ =
                    window.transition_existing_layout(layout, origin_size, f64_to_f32(progress));
            }
        }
        (layout, child)
    }

    #[allow(clippy::too_many_lines)]
    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.canvas {
            let base_offset = window.pixel_snap_point(window.element_offset());
            self.registry.record_element_offset(
                self.node,
                (f64::from(base_offset.x), f64::from(base_offset.y)),
            );
        }
        if let Ok(layout) = crate::GeometryBounds::new(
            f64::from(bounds.origin.x),
            f64::from(bounds.origin.y),
            f64::from(bounds.size.width),
            f64::from(bounds.size.height),
        ) {
            let viewport = window.viewport_size();
            // Disabled owners and removed bindings have no release listener.
            // Revoke their target before it can survive a later re-enable.
            if !self.press_motion_enabled
                || !self
                    .progress_motions
                    .iter()
                    .any(|binding| binding.driver == crate::MotionProgressDriver::Press)
            {
                self.registry.set_motion_trigger(
                    self.node,
                    crate::MotionProgressDriver::Press,
                    false,
                );
            }
            for binding in &self.progress_motions {
                if binding.driver == crate::MotionProgressDriver::Focus {
                    self.registry.set_motion_trigger(
                        self.node,
                        crate::MotionProgressDriver::Focus,
                        self.focus_handle
                            .as_ref()
                            .is_some_and(|handle| handle.contains_focused(window, cx)),
                    );
                }
                if matches!(
                    binding.driver,
                    crate::MotionProgressDriver::Hover
                        | crate::MotionProgressDriver::Press
                        | crate::MotionProgressDriver::Focus
                        | crate::MotionProgressDriver::Signal
                ) {
                    let sample = if binding.driver == crate::MotionProgressDriver::Signal {
                        self.registry.sample_motion_trigger_target(
                            self.node,
                            binding,
                            self.signal_motion_targets
                                .get(&binding.property())
                                .copied()
                                .unwrap_or(false),
                            self.motion_preference,
                            self.now,
                        )
                    } else {
                        self.registry.sample_motion_trigger(
                            self.node,
                            binding,
                            self.motion_preference,
                            self.now,
                        )
                    };
                    let changed =
                        self.registry
                            .update_motion_progress(self.node, binding, sample.value);
                    if changed || sample.active {
                        window.request_animation_frame();
                    }
                    continue;
                }
                let progress = match binding.driver {
                    crate::MotionProgressDriver::InView => {
                        let visible_width = (layout.x + layout.width)
                            .min(f64::from(viewport.width))
                            .max(0.0)
                            - layout.x.max(0.0);
                        let visible_height = (layout.y + layout.height)
                            .min(f64::from(viewport.height))
                            .max(0.0)
                            - layout.y.max(0.0);
                        if layout.width <= f64::EPSILON || layout.height <= f64::EPSILON {
                            0.0
                        } else {
                            (visible_width.max(0.0) * visible_height.max(0.0)
                                / (layout.width * layout.height))
                                .clamp(0.0, 1.0)
                        }
                    }
                    crate::MotionProgressDriver::Viewport => ((f64::from(viewport.height)
                        - layout.y)
                        / (f64::from(viewport.height) + layout.height).max(1.0))
                    .clamp(0.0, 1.0),
                    crate::MotionProgressDriver::ScrollX => {
                        self.scroll_handles.first().map_or(0.0, |handle| {
                            let maximum = f64::from(handle.max_offset().x).abs();
                            if maximum <= f64::EPSILON {
                                0.0
                            } else {
                                (-f64::from(handle.offset().x) / maximum).clamp(0.0, 1.0)
                            }
                        })
                    }
                    crate::MotionProgressDriver::ScrollY => {
                        self.scroll_handles.first().map_or(0.0, |handle| {
                            let maximum = f64::from(handle.max_offset().y).abs();
                            if maximum <= f64::EPSILON {
                                0.0
                            } else {
                                (-f64::from(handle.offset().y) / maximum).clamp(0.0, 1.0)
                            }
                        })
                    }
                    crate::MotionProgressDriver::Hover
                    | crate::MotionProgressDriver::Press
                    | crate::MotionProgressDriver::Focus
                    | crate::MotionProgressDriver::Signal => unreachable!(),
                };
                let value = crate::motion::sample_progress_source(&binding.source, progress);
                if self
                    .registry
                    .update_motion_progress(self.node, binding, value)
                {
                    window.request_animation_frame();
                }
            }
            let sample = self.layout_motion.as_ref().map_or_else(
                || {
                    self.registry.cancel_layout_motion(self.node);
                    crate::geometry::LayoutMotionSample::default()
                },
                |spec| {
                    self.registry.sample_layout_motion(
                        self.node,
                        layout,
                        crate::geometry::LayoutMotionRequest {
                            shared: spec
                                .shared
                                .as_ref()
                                .map(|(group, id)| (group.as_str(), id.as_str())),
                            duration: spec.duration,
                            easing: spec.easing,
                            preference: self.motion_preference,
                            now: spec.now,
                        },
                    )
                },
            );
            if sample.active {
                window.request_animation_frame();
            }
            let relative = fractional_offset(bounds.size, self.translate_fraction);
            let visual = crate::GeometryBounds {
                x: layout.x + self.translate_x + sample.offset_x + f64::from(relative.x),
                y: layout.y + self.translate_y + sample.offset_y + f64::from(relative.y),
                width: layout.width * sample.scale_x,
                height: layout.height * sample.scale_y,
            };
            let native_visual = Bounds::new(
                point(px(f64_to_f32(visual.x)), px(f64_to_f32(visual.y))),
                gpui::size(px(f64_to_f32(visual.width)), px(f64_to_f32(visual.height))),
            );
            let placement = self.affine.and_then(|spec| spec.matrix(native_visual));
            let ancestor = window.visual_coordinates();
            let coordinates = placement.map_or(Some(ancestor.clone()), |matrix| {
                ancestor
                    .clipped_to(window.content_mask().bounds)
                    .transformed(matrix)
                    .ok()
            });
            let as_geometry = |bounds: Bounds<Pixels>| crate::GeometryBounds {
                x: f64::from(bounds.origin.x),
                y: f64::from(bounds.origin.y),
                width: f64::from(bounds.size.width),
                height: f64::from(bounds.size.height),
            };
            let local_to_window = coordinates
                .as_ref()
                .filter(|coords| !coords.is_identity())
                .and_then(|coords| {
                    let [xx, xy, yx, yy, tx, ty] = coords.coefficients();
                    crate::Affine2D::translation(
                        f64::from(native_visual.left()),
                        f64::from(native_visual.top()),
                    )
                    .ok()?
                    .then(crate::Affine2D::new(xx, yx, xy, yy, tx, ty).ok()?)
                    .ok()
                });
            let (visual, clip) = match coordinates {
                Some(coordinates) if coordinates.is_identity() => {
                    // The ordinary GPUI path stores scroll/overflow clips
                    // in the content mask without changing its coordinates.
                    let shown = native_visual.intersect(&window.content_mask().bounds);
                    (visual, (shown != native_visual).then(|| as_geometry(shown)))
                }
                Some(coordinates) => {
                    let visual = coordinates.visual_bounds(native_visual).map_or(
                        crate::GeometryBounds {
                            width: 0.,
                            height: 0.,
                            ..visual
                        },
                        as_geometry,
                    );
                    let clip = coordinates.clipped_visual_bounds(native_visual).map_or(
                        crate::GeometryBounds {
                            width: 0.,
                            height: 0.,
                            ..visual
                        },
                        as_geometry,
                    );
                    (visual, Some(clip))
                }
                None => (
                    crate::GeometryBounds {
                        width: 0.,
                        height: 0.,
                        ..visual
                    },
                    None,
                ),
            };
            self.registry.update_presentation(
                self.node,
                crate::ElementGeometry {
                    layout,
                    visual,
                    clip,
                },
                local_to_window,
            );
            let offset = point(
                px(f64_to_f32(sample.offset_x)),
                px(f64_to_f32(sample.offset_y)),
            );
            if offset == Point::default() {
                child.prepaint(window, cx);
            } else {
                window.with_element_offset(offset, |window| child.prepaint(window, cx));
            }
            // After the content, so the node's own children do not cover it.
            if self.hit_area || self.repeat_press.is_some() {
                let record = |window: &mut Window| {
                    let hitbox = window.insert_hitbox(native_visual, gpui::HitboxBehavior::Normal);
                    self.registry.record_hitbox(self.node, hitbox.id);
                    if let Some((coordinator, owner)) = &self.repeat_press {
                        coordinator.present(owner.clone());
                    }
                };
                if let Some(matrix) = placement {
                    let _ = window.with_visual_coordinates(matrix, record);
                } else {
                    record(window);
                }
            }
            return;
        }
        child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.paint(window, cx);
    }
}

#[cfg(feature = "vendor-gpui")]
impl IntoElement for GeometryTrackedElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TranslatedElement {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut child = self.child.take().expect("translated element renders once");
        let layout = child.request_layout(window, cx);
        (layout, child)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let offset = self.offset + fractional_offset(bounds.size, self.fraction);
        window.with_element_offset(offset, |window| child.prepaint(window, cx));
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.paint(window, cx);
    }
}

#[cfg(feature = "vendor-gpui")]
impl IntoElement for TranslatedElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

fn semantic_color(colors: &impl ColorResolver, token: &str, fallback: u32) -> Rgba8 {
    colors
        .resolve(&ColorValue::Token(token.to_owned()))
        .unwrap_or_else(|| Rgba8::from_rgb_hex(fallback))
}

/// A solid or border using currentColor on the released backend. Refine only
/// the nodes which need a contextual color, while the actual parent ink is
/// active in GPUI's layout stack.
#[cfg(not(feature = "vendor-gpui"))]
#[derive(Clone, Copy)]
struct PublicContextualPaint {
    background: Option<crate::presentation_backend::PaintInk>,
    border: Option<crate::presentation_backend::PaintInk>,
}

#[cfg(not(feature = "vendor-gpui"))]
impl PublicContextualPaint {
    fn from_style(style: &StyleProperties) -> Self {
        let contextual = |ink: &crate::PaintColor| ink.native_ink(&mut |_| None);
        Self {
            background: match style.background.as_deref() {
                Some(crate::BackgroundFill::Solid(ink)) => contextual(ink),
                _ => None,
            },
            border: style.border_color.as_ref().and_then(contextual),
        }
    }

    fn is_present(self) -> bool {
        self.background.is_some() || self.border.is_some()
    }

    fn apply(self, mut element: Stateful<Div>, inherited: gpui::Hsla) -> Stateful<Div> {
        let refinements = element.style();
        let foreground = refinements.text.color.unwrap_or(inherited);
        if let Some(background) = self.background {
            refinements.background = Some(background.resolve_hsla(foreground).into());
        }
        if let Some(border) = self.border {
            refinements.border_color = Some(border.resolve_hsla(foreground));
        }
        element
    }
}

#[derive(Clone, Default)]
struct PseudoPaint {
    background: Option<gpui::Fill>,
    border: Option<crate::presentation_backend::PaintInk>,
    text: Option<Rgba8>,
    inherited_text: bool,
    opacity: Option<f32>,
    bottom_fade: Option<crate::presentation_backend::BottomFade>,
    paint_reveal_x: Option<crate::presentation_backend::PaintRevealX>,
    foreground_blur: Option<f32>,
    foreground_grayscale: Option<f32>,
    backdrop_blur: Option<f32>,
    shadows: Option<crate::presentation_backend::ShadowStack>,
}

impl PseudoPaint {
    /// `self` with every field `top` sets replaced by `top`'s.
    fn under(&self, top: &Self) -> Self {
        Self {
            background: top.background.clone().or_else(|| self.background.clone()),
            border: top.border.or(self.border),
            text: if top.inherited_text {
                None
            } else {
                top.text.or(self.text)
            },
            inherited_text: if top.text.is_some() {
                false
            } else {
                top.inherited_text || self.inherited_text
            },
            opacity: top.opacity.or(self.opacity),
            bottom_fade: top.bottom_fade.or(self.bottom_fade),
            paint_reveal_x: top.paint_reveal_x.or(self.paint_reveal_x),
            foreground_blur: top.foreground_blur.or(self.foreground_blur),
            foreground_grayscale: top.foreground_grayscale.or(self.foreground_grayscale),
            backdrop_blur: top.backdrop_blur.or(self.backdrop_blur),
            shadows: top.shadows.clone().or_else(|| self.shadows.clone()),
        }
    }
}

fn pseudo_paint(properties: Option<&StyleProperties>, colors: &impl ColorResolver) -> PseudoPaint {
    let Some(properties) = properties else {
        return PseudoPaint::default();
    };
    PseudoPaint {
        background: properties
            .background
            .as_deref()
            .and_then(|fill| resolve_background(fill, colors)),
        border: properties
            .border_color
            .as_ref()
            .and_then(|color| color.native_ink(&mut |value| colors.resolve(value))),
        text: properties
            .text_color
            .as_ref()
            .and_then(|color| colors.resolve(color)),
        inherited_text: properties.inherit_text_color == Some(true),
        opacity: properties
            .opacity
            .map(|opacity| f64_to_f32(opacity.clamp(0.0, 1.0))),
        foreground_blur: properties.foreground_blur.map(f64_to_f32),
        foreground_grayscale: properties.foreground_grayscale.map(f64_to_f32),
        bottom_fade: properties.bottom_fade.map(crate::BottomFade::into_native),
        paint_reveal_x: properties
            .paint_reveal_x
            .map(crate::PaintRevealX::into_native),
        backdrop_blur: properties.backdrop_blur.map(f64_to_f32),
        shadows: properties
            .shadows
            .as_ref()
            .map(|shadows| resolve_shadows(shadows, colors)),
    }
}

fn apply_pseudo_paint(
    style: gpui::StyleRefinement,
    paint: &PseudoPaint,
    inherited: Option<gpui::Hsla>,
) -> gpui::StyleRefinement {
    apply_pseudo_paint_fields(style, paint, inherited, false)
}

fn apply_pseudo_paint_fields(
    mut style: gpui::StyleRefinement,
    paint: &PseudoPaint,
    inherited: Option<gpui::Hsla>,
    defer_colors: bool,
) -> gpui::StyleRefinement {
    if !defer_colors {
        if let Some(fill) = &paint.background {
            style.style().background = Some(fill.clone());
        }
        if let Some(color) = paint.border {
            #[cfg(feature = "vendor-gpui")]
            {
                style.style().border_color = Some(color);
            }
            #[cfg(not(feature = "vendor-gpui"))]
            {
                style.style().border_color =
                    Some(color.resolve_hsla(inherited.unwrap_or_else(|| rgba(0x1717_17ff).into())));
            }
        }
        if paint.inherited_text
            && let Some(color) = inherited
        {
            style = style.text_color(color);
        } else if let Some(color) = paint.text {
            style = style.text_color(rgba(color.as_rgba_hex()));
        }
    }
    if let Some(shadows) = &paint.shadows {
        style = native_shadows(style, shadows.clone());
    }
    if let Some(opacity) = paint.opacity {
        style = style.opacity(opacity);
    }
    #[cfg(feature = "vendor-gpui")]
    if let Some(sigma) = paint.foreground_blur {
        style.style().foreground_blur = Some(sigma);
    }
    #[cfg(feature = "vendor-gpui")]
    if let Some(amount) = paint.foreground_grayscale {
        style.style().foreground_grayscale = Some(amount);
    }
    #[cfg(feature = "vendor-gpui")]
    if let Some(fade) = paint.bottom_fade {
        style.style().bottom_fade = Some(fade);
    }
    #[cfg(feature = "vendor-gpui")]
    if let Some(reveal) = paint.paint_reveal_x {
        style.style().paint_reveal_x = Some(reveal);
    }
    #[cfg(feature = "vendor-gpui")]
    if let Some(sigma) = paint.backdrop_blur {
        style.style().backdrop_blur = Some(sigma);
    }
    style
}

/// A node with a `hover` style names a GPUI group; a `group_hover` style below it paints
/// while that group is hovered.
fn apply_hover_group<C: ColorResolver>(
    mut element: Stateful<Div>,
    node: &UiNode,
    retained_id: Option<NodeId>,
    environment: &RenderEnvironment<'_, C>,
    disabled: bool,
    inherited_text: Option<gpui::Hsla>,
) -> Stateful<Div> {
    if let Some(id) = retained_id.filter(|_| node.style().hover.is_some()) {
        element = element.group(hover_group_name(id));
    }
    if !disabled
        && let (Some(group), Some(style)) = (environment.hover_group, &node.style().group_hover)
    {
        let paint = pseudo_paint(Some(style), &environment.resolver());
        element = element.group_hover(hover_group_name(group), move |style| {
            apply_pseudo_paint(style, &paint, inherited_text)
        });
    }
    element
}

fn hover_group_name(id: NodeId) -> SharedString {
    SharedString::from(format!("gpui-rhai-hover-{}", id.get()))
}

/// GPUI refines `focus`, then `hover`, then `active`; while the node holds
/// focus the hover paint carries the focus paint on top, so the order is
/// `hover → focus → active`. While the view hides focus indicators the focus
/// paint is left out.
fn apply_pseudo_backgrounds(
    element: Stateful<Div>,
    style: &Style,
    colors: &impl ColorResolver,
    focused: bool,
    focus_indicators: bool,
    repeat_pressed: bool,
    inherited_text: Option<gpui::Hsla>,
) -> Stateful<Div> {
    NodePseudoPaint::resolve(style, colors, focused, focus_indicators, repeat_pressed).apply(
        element,
        inherited_text,
        false,
    )
}

struct NodePseudoPaint {
    hover: PseudoPaint,
    active: PseudoPaint,
    focus: Option<PseudoPaint>,
    group_hover: Option<(SharedString, PseudoPaint)>,
}

impl NodePseudoPaint {
    fn resolve(
        style: &Style,
        colors: &impl ColorResolver,
        focused: bool,
        focus_indicators: bool,
        repeat_pressed: bool,
    ) -> Self {
        let paint = |properties: Option<&StyleProperties>| pseudo_paint(properties, colors);
        let mut hover = paint(style.hover.as_deref());
        let active = paint(style.active.as_deref());
        let focus = focus_indicators.then(|| {
            let mut focus = paint(style.focus.as_deref());
            if focus.border.is_none()
                && style.base.focus_ring.is_none()
                && style
                    .focus
                    .as_ref()
                    .is_none_or(|state| state.focus_ring.is_none())
            {
                focus.border = Some(crate::presentation_backend::PaintInk::Literal(rgba(
                    semantic_color(colors, "focus_ring", 0x003b_82f6).as_rgba_hex(),
                )));
            }
            focus
        });
        if focused && let Some(focus) = &focus {
            hover = hover.under(focus);
        }
        if repeat_pressed {
            // The shared pointer lease suppresses native click/active painting.
            hover = hover.under(&active);
        }
        Self {
            hover,
            active,
            focus,
            group_hover: None,
        }
    }

    fn apply(
        &self,
        element: Stateful<Div>,
        inherited: Option<gpui::Hsla>,
        defer_colors: bool,
    ) -> Stateful<Div> {
        let encode =
            |style, paint| apply_pseudo_paint_fields(style, paint, inherited, defer_colors);
        let mut element = element
            .hover(|style| encode(style, &self.hover))
            .active(|style| encode(style, &self.active));
        if let Some(focus) = &self.focus {
            element = element.focus(|style| encode(style, focus));
        }
        if let Some((group, paint)) = &self.group_hover {
            element = element.group_hover(group.clone(), |style| encode(style, paint));
        }
        element
    }
}

fn is_disabled(node: &UiNode) -> bool {
    node.attributes().get("disabled") == Some(&UiValue::Bool(true))
}

/// A primitive under a disabled ancestor receives `disabled: true` when its
/// descriptor declares a `disabled` prop (present after defaulting).
fn inherit_primitive_disabled(
    primitive: &crate::PrimitiveNode,
    inherited_disabled: bool,
) -> crate::PrimitiveNode {
    let mut primitive = primitive.clone();
    if inherited_disabled && primitive.props.get("disabled").is_some() {
        primitive.props = primitive
            .props
            .with("disabled", crate::PrimitiveValue::Data(UiValue::Bool(true)));
    }
    primitive
}

// Keep the large Style temporaries out of render_internal's recursive stack
// frame, including in debug builds. Only styled native leaves allocate a copy;
// ordinary nodes and primitives without defaults retain the borrowed node.
#[inline(never)]
fn primitive_render_defaults(
    node: &UiNode,
    primitive: &crate::PrimitiveNode,
    registry: &PrimitiveRegistry,
    disabled: bool,
) -> Result<Option<Box<UiNode>>, crate::PrimitiveError> {
    // Normally borrow the existing props: cloning native data/documents/child
    // props on every lookup is unnecessary. Use the same inherited disabled
    // contract as the later native render.
    let effective = disabled.then(|| inherit_primitive_disabled(primitive, true));
    let defaults = registry.style_defaults(effective.as_ref().unwrap_or(primitive))?;
    Ok((defaults != Style::new())
        .then(|| Box::new(node.clone().with_render_style_defaults(defaults))))
}

// Large resolution temporaries expire before descending to children. Only
// final properties remain on each recursive frame, without a per-node heap
// allocation or a larger thread stack for ordinary composition.
#[inline(never)]
fn resolve_node_style<C: ColorResolver>(
    node: &UiNode,
    environment: &RenderEnvironment<'_, C>,
    interaction: &InteractionState,
    retained_id: Option<NodeId>,
    animation: &NodeMotionValues,
    signals: &NodeSignalValues,
) -> (StyleProperties, Option<HitTestBehavior>) {
    // All geometry layers precede stretch normalization.
    let mut style = node.style().resolve(interaction);
    let owns_visible_focus = environment.focus_indicators
        && retained_id.is_some_and(|id| environment.focus_path.first() == Some(&id));
    if owns_visible_focus
        && node
            .style()
            .focus
            .as_ref()
            .is_some_and(|focus| focus.focus_ring.is_some())
    {
        // Only the exterior decorator's field: ordinary native focus paint
        // and later signals retain their order, without focus-only layout.
        style.focus_ring = node
            .style()
            .resolve(&interaction.clone().with(PseudoState::Focused))
            .focus_ring;
    }
    // Hit testing follows the node's own style, before signals.
    let hit_test = style.hit_test;
    apply_motion_dimensions(&mut style, animation);
    if let Some(sample) = animation.glyph_sweep
        && let Some(phase) = style
            .glyph_sweep
            .as_mut()
            .and_then(crate::GlyphSweep::phase_mut)
    {
        *phase = if environment.motion_preference == crate::MotionPreference::Normal {
            sample.clamp(0., 1.)
        } else {
            0.
        };
    }
    apply_signal_style(&mut style, signals);
    apply_signal_state_style(&mut style, environment.signals, node);
    let mut style = definite_stretch(
        rtl_start_edge(
            style,
            environment.stretch_parent && environment.direction == TextDirection::RightToLeft,
        ),
        environment.stretch_parent,
    );
    mirror_self_alignment(
        &mut style,
        !environment.row_parent && environment.direction == TextDirection::RightToLeft,
    );
    normalize_aligned_content_layout(node, &mut style);
    // Cached view width is applied after normal motion/signal/stretch layers.
    if let Some((root, width)) = environment.island.root_width
        && retained_id == Some(root)
    {
        island_root_box(&mut style, width);
    }
    if environment.theme_text_pending
        && style.text_color.is_none()
        && style.inherit_text_color != Some(true)
    {
        style.text_color = Some(ColorValue::Token("text_primary".to_owned()));
    }
    (style, hit_test)
}

// Native Div builders are large values in the pre backend's debug build.
// Finish their temporary moves before recursive child construction as well.
#[inline(never)]
fn prepare_node_element<C: ColorResolver>(
    node: &UiNode,
    style: &StyleProperties,
    environment: &RenderEnvironment<'_, C>,
    retained_id: Option<NodeId>,
    animation: &NodeMotionValues,
    signals: &NodeSignalValues,
) -> (Div, Option<gpui::FocusHandle>) {
    let mut element = apply_style(div(), style, &environment.resolver(), environment.direction);
    if matches!(node.kind(), UiNodeKind::VirtualCollection { spec } if spec.height.is_none() && spec.max_height.is_none())
    {
        element = element.flex_1().min_h(px(0.0));
    }
    // The overlay element tracks its panel's handle itself.
    let focus = retained_id
        .filter(|_| !matches!(node.kind(), UiNodeKind::Overlay { .. }))
        .and_then(|id| environment.focus_handles.get(&id).cloned());
    element = apply_node_focus_tracking(element, node, focus.as_ref(), environment.primitives);
    if let Some(opacity) = signals.opacity.or(animation.opacity) {
        element = element.opacity(f64_to_f32(opacity.clamp(0.0, 1.0)));
    }
    #[cfg(not(feature = "vendor-gpui"))]
    if environment.motion_preference == crate::MotionPreference::Normal
        && matches!(node.kind(), UiNodeKind::Text { .. })
        && style
            .glyph_sweep
            .as_ref()
            .is_some_and(|sweep| sweep.paint_parameters().is_some())
        && let Some(phase) = animation.glyph_sweep.filter(|phase| phase.is_finite())
    {
        // Use the existing decorative track; no extra clock, key or layer.
        // The endpoints match, so an infinite sweep loops without a flash.
        let phase = std::f64::consts::TAU * phase.clamp(0.0, 1.0);
        let pulse = f64_to_f32(0.95 + 0.05 * phase.cos());
        let opacity = element.style().opacity.unwrap_or(1.0) * pulse;
        element = element.opacity(opacity);
    }
    #[cfg(feature = "vendor-gpui")]
    if let Some(sigma) = animation.foreground_blur {
        element.style().foreground_blur = Some(f64_to_f32(sigma.clamp(0., 64.)));
    }
    #[cfg(feature = "vendor-gpui")]
    if let Some(amount) = animation.foreground_grayscale {
        element.style().foreground_grayscale = Some(f64_to_f32(amount.clamp(0., 1.)));
    }
    if animation.clip_height.is_some() || style.clip == Some(true) {
        element = element.overflow_hidden();
    }
    (element, focus)
}

// Keep native builder temporaries outside recursive rendering. A hot node
// captures one immutable frame time, shared with its view's scalar sampler.
#[inline(never)]
#[cfg(feature = "vendor-gpui")]
fn bind_presented_paint<C: ColorResolver>(
    mut element: Div,
    node: &UiNode,
    path: &str,
    owner: Option<NodeId>,
    environment: &RenderEnvironment<'_, C>,
    animation: &NodeMotionValues,
) -> Div {
    let transition = owner.and_then(|owner| {
        let mut spec = crate::paint_motion::transition(node)?;
        // Explicit opacity/grayscale sources already have a MotionRuntime
        // owner. Only the ordinary color fields retarget in that case.
        if animation.opacity.is_some() || animation.foreground_grayscale.is_some() {
            spec.group_effects = false;
        }
        Some((
            spec,
            owner,
            crate::motion::retained_node_path(path, owner),
            environment
                .dispatcher
                .and_then(|dispatcher| dispatcher.paint_motion.clone())?,
        ))
    });
    let front_x = animation
        .background_position_x
        .filter(|sample| {
            sample.is_finite() && environment.motion_preference == crate::MotionPreference::Normal
        })
        .map(|sample| f64_to_f32(sample.clamp(-1024., 1024.)));
    let reveal = animation
        .paint_reveal_x
        .filter(|sample| {
            sample.is_finite() && environment.motion_preference == crate::MotionPreference::Normal
        })
        .map(|sample| f64_to_f32(sample.clamp(0., 1.)));
    if transition.is_none() && front_x.is_none() && reveal.is_none() {
        return element;
    }
    if transition
        .as_ref()
        .is_some_and(|(spec, ..)| spec.group_effects)
    {
        element = element.reserve_presented_compositing();
    }
    let now = environment.now;
    element.presented_paint(move |paint, window, _| {
        if let Some((transition, owner, path, driver)) = &transition {
            driver(path, *owner, paint, *transition, now, window);
        }
        // First resolve native pseudo states and any implicit color
        // transition. Then apply the committed position sample exactly once.
        // The implicit transition never treats the moving image as a new goal.
        if let Some(position) = front_x
            && let Some(fill) = &mut paint.background
        {
            move_front_background(fill, position);
        }
        if let Some(sample) = reveal
            && let crate::presentation_backend::PaintRevealX::FromLeft { progress, .. } =
                &mut paint.paint_reveal_x
        {
            *progress = sample;
        }
    })
}

#[cfg(not(feature = "vendor-gpui"))]
fn bind_presented_paint<C: ColorResolver>(
    element: Div,
    node: &UiNode,
    path: &str,
    owner: Option<NodeId>,
    environment: &RenderEnvironment<'_, C>,
    animation: &NodeMotionValues,
) -> Div {
    let _ = (node, path, owner, environment, animation);
    element
}

#[cfg(feature = "vendor-gpui")]
fn move_front_background(fill: &mut gpui::Fill, position: f32) {
    fn set<C>(layers: &mut [gpui::BackgroundLayer<C>], x: f32) -> bool {
        let Some(layer) = layers.first_mut() else {
            return false;
        };
        if layer.image_position[0].to_bits() == x.to_bits() {
            return false;
        }
        layer.image_position[0] = x;
        true
    }
    match fill {
        gpui::Fill::Layers(stack) => {
            let mut layers = stack.layers().to_vec();
            if set(&mut layers, position)
                && let Ok(next) = gpui::LayeredBackground::new(layers)
            {
                *stack = next;
            }
        }
        gpui::Fill::ContextualLayers(stack) => {
            let mut layers = Vec::from(stack.clone());
            if set(&mut layers, position)
                && let Ok(next) = gpui::ContextualBackground::try_from(layers)
            {
                *stack = next;
            }
        }
        _ => {}
    }
}

fn apply_style(
    element: Div,
    style: &StyleProperties,
    colors: &impl ColorResolver,
    direction: TextDirection,
) -> Div {
    let mut style = style.clone();
    resolve_typography_role(&mut style, colors);
    resolve_style_lengths(&mut style, colors);
    let element = apply_layout(element, &style, direction);
    let element = apply_spacing(element, &style, direction);
    apply_paint_and_text(element, &style, colors, direction)
}

fn resolve_typography_role(style: &mut StyleProperties, resolver: &impl ColorResolver) {
    let Some(role) = style.typography.as_deref() else {
        return;
    };
    let Some(typography) = resolver.resolve_typography(role) else {
        return;
    };
    if style.font_family.is_none() {
        style.font_family = typography.family;
    }
    if style.font_fallbacks.is_none() && !typography.fallbacks.is_empty() {
        style.font_fallbacks = Some(typography.fallbacks);
    }
    if style.font_size.is_none() {
        style.font_size = Some(typography.size);
    }
    if style.line_height.is_none() {
        style.line_height = Some(typography.line_height);
    }
    if style.font_weight.is_none() {
        style.font_weight = Some(typography.weight);
    }
}

fn resolve_style_lengths(style: &mut StyleProperties, resolver: &impl ColorResolver) {
    let resolve_definite = |value: &mut Option<Length>| {
        *value = (*value).and_then(|value| resolver.resolve_length(value));
    };
    if let Some(layout) = &mut style.layout_constraints {
        resolve_definite(&mut layout.gap_x);
        resolve_definite(&mut layout.gap_y);
    }
    let resolve_layout = |value: &mut Option<LayoutLength>| {
        *value = (*value).and_then(|value| match value {
            LayoutLength::Definite(value) => {
                resolver.resolve_length(value).map(LayoutLength::Definite)
            }
            LayoutLength::Signed(_) | LayoutLength::Auto => Some(value),
        });
    };
    for value in [
        &mut style.width,
        &mut style.height,
        &mut style.min_width,
        &mut style.max_width,
        &mut style.min_height,
        &mut style.max_height,
        &mut style.flex_basis,
    ] {
        resolve_layout(value);
    }
    for value in [
        &mut style.margin.top,
        &mut style.margin.right,
        &mut style.margin.bottom,
        &mut style.margin.left,
        &mut style.margin.start,
        &mut style.margin.end,
        &mut style.top,
        &mut style.right,
        &mut style.bottom,
        &mut style.left,
        &mut style.inset_start,
        &mut style.inset_end,
    ] {
        resolve_layout(value);
    }
    for value in [
        &mut style.gap,
        &mut style.padding.top,
        &mut style.padding.right,
        &mut style.padding.bottom,
        &mut style.padding.left,
        &mut style.padding.start,
        &mut style.padding.end,
        &mut style.border_widths.top,
        &mut style.border_widths.right,
        &mut style.border_widths.bottom,
        &mut style.border_widths.left,
        &mut style.border_widths.start,
        &mut style.border_widths.end,
        &mut style.radii.top_left,
        &mut style.radii.top_right,
        &mut style.radii.bottom_right,
        &mut style.radii.bottom_left,
        &mut style.radii.start,
        &mut style.radii.end,
        &mut style.font_size,
        &mut style.line_height,
    ] {
        resolve_definite(value);
    }
}

pub(crate) fn apply_style_override(
    element: Div,
    style: &Style,
    colors: &impl ColorResolver,
    direction: TextDirection,
) -> Div {
    apply_style_override_in(
        element,
        style,
        &InteractionState::default(),
        colors,
        direction,
    )
}

/// Apply a primitive part style resolved for an explicit interaction state,
/// such as a focused slider thumb.
pub(crate) fn apply_style_override_in(
    element: Div,
    style: &Style,
    state: &InteractionState,
    colors: &impl ColorResolver,
    direction: TextDirection,
) -> Div {
    let mut style = style.resolve(state);
    // A part does not know its parent's axis; its self alignment mirrors in RTL.
    mirror_self_alignment(&mut style, direction == TextDirection::RightToLeft);
    apply_style(element, &style, colors, direction)
}

/// Native handlers keep their own focus handles and input behavior; the
/// decoration uses the same public Style contract as ordinary `UiNode`s. Call
/// after attaching interactivity so wrapping never owns or replaces focus.
pub(crate) fn decorate_part_focus(
    element: impl IntoElement,
    style: &Style,
    state: &InteractionState,
    colors: &impl ColorResolver,
    direction: TextDirection,
) -> AnyElement {
    let element = element.into_any_element();
    if state.contains(PseudoState::Disabled)
        || !focus_ring_visible(style, state, state.contains(PseudoState::Focused))
    {
        return element;
    }
    let resolved = style.resolve(state);
    let Some(ring) = &resolved.focus_ring else {
        return element;
    };
    crate::focus_ring::FocusRingElement::wrap(
        element,
        ring,
        &resolved.radii,
        colors,
        direction,
        f64_to_f32(resolved.opacity.unwrap_or(1.0).clamp(0.0, 1.0)),
    )
}

/// Center a part on an anchor point: a zero-size flex box whose overflowing
/// child stays centered, so the part may have any size.
pub(crate) fn centered_on_anchor(anchor: Div, child: impl IntoElement) -> Div {
    anchor
        .w(px(0.0))
        .h(px(0.0))
        .flex()
        .items_center()
        .justify_center()
        .child(child)
}

/// The interaction state of a focusable primitive part.
pub(crate) fn part_interaction(focused: bool, disabled: bool) -> InteractionState {
    let mut state = InteractionState::default();
    if focused {
        state = state
            .with(PseudoState::Focused)
            .with(PseudoState::GroupFocused);
    }
    if disabled {
        state = state.with(PseudoState::Disabled);
    }
    state
}

fn apply_layout(element: Div, style: &StyleProperties, text_direction: TextDirection) -> Div {
    let element = apply_display_and_position(element, style, text_direction);
    let element = apply_flex_alignment(element, style, text_direction);
    apply_layout_dimensions(element, style)
}

fn apply_display_and_position(
    mut element: Div,
    style: &StyleProperties,
    direction: TextDirection,
) -> Div {
    if let Some(display) = style.display {
        element = match display {
            DisplayMode::Block => element.block(),
            DisplayMode::Flex => element.flex(),
            DisplayMode::Grid => element.grid(),
            DisplayMode::None => element.hidden(),
        };
    }
    if let Some(position) = style.position {
        element = match position {
            PositionMode::Relative => element.relative(),
            PositionMode::Absolute => element.absolute(),
        };
    }
    if let Some(value) = style.top {
        element = inset_top(element, value);
    }
    let (left, right) = logical_horizontal_edges(
        style.left,
        style.right,
        style.inset_start,
        style.inset_end,
        direction,
    );
    if let Some(value) = right {
        element = inset_right(element, value);
    }
    if let Some(value) = style.bottom {
        element = inset_bottom(element, value);
    }
    if let Some(value) = left {
        element = inset_left(element, value);
    }
    if matches!(style.overflow_x, Some(OverflowMode::Hidden))
        || matches!(style.overflow_y, Some(OverflowMode::Hidden))
    {
        element = element.overflow_hidden();
    }
    element
}

fn apply_flex_alignment(
    mut element: Div,
    style: &StyleProperties,
    text_direction: TextDirection,
) -> Div {
    if let Some(direction) = style.direction {
        // `row` and `column` carry a direction; `hidden()` still takes them out of layout.
        if style.display != Some(DisplayMode::None) {
            element = element.flex();
        }
        element = match (direction, text_direction) {
            (FlexDirection::Row, TextDirection::LeftToRight) => element.flex_row(),
            (FlexDirection::Row, TextDirection::RightToLeft) => element.flex_row_reverse(),
            (FlexDirection::Column, _) => element.flex_col(),
        };
    }
    if let Some(wrap) = style.flex_wrap {
        element = match wrap {
            FlexWrapMode::NoWrap => element.flex_nowrap(),
            FlexWrapMode::Wrap => element.flex_wrap(),
            FlexWrapMode::WrapReverse => element.flex_wrap_reverse(),
        };
    }
    if let Some(align) = style.align_self {
        element.style().align_self = Some(match align {
            // No style method sets a baseline self-alignment; a deserialized one starts.
            Align::Start | Align::Baseline => GpuiAlignSelf::Start,
            Align::Center => GpuiAlignSelf::Center,
            Align::End => GpuiAlignSelf::End,
            Align::Stretch => GpuiAlignSelf::Stretch,
        });
    }
    if let Some(align) = style.align {
        let align = if style.direction == Some(FlexDirection::Column)
            && text_direction == TextDirection::RightToLeft
        {
            match align {
                Align::Start => Align::End,
                Align::End => Align::Start,
                other => other,
            }
        } else {
            align
        };
        element = match align {
            // Baseline children start; each text child then shifts itself onto the
            // row's baseline (`BaselineText`).
            Align::Start | Align::Baseline => element.items_start(),
            Align::Center => element.items_center(),
            Align::End => element.items_end(),
            Align::Stretch => element,
        };
    }
    if let Some(justify) = style.justify {
        element = match justify {
            // Start and end follow the flex direction, which RTL rows reverse.
            // GPUI's `justify_start`/`justify_end` are the writing-mode `start`
            // and `end`, which stay physical left/right under `row-reverse`.
            Justify::Start => {
                element.style().justify_content = Some(gpui::AlignContent::FlexStart);
                element
            }
            Justify::Center => element.justify_center(),
            Justify::End => {
                element.style().justify_content = Some(gpui::AlignContent::FlexEnd);
                element
            }
            Justify::Between => element.justify_between(),
            Justify::Around => element.justify_around(),
        };
    }
    element
}

fn apply_layout_dimensions(mut element: Div, style: &StyleProperties) -> Div {
    if let Some(ratio) = style.aspect_ratio() {
        element.style().aspect_ratio = Some(to_f32(ratio));
    }
    if let Some(value) = style.width {
        element = width(element, value);
    }
    if let Some(value) = style.height {
        element = height(element, value);
    }
    if let Some(value) = style.min_width {
        element = min_width(element, value);
    }
    if let Some(value) = style.max_width {
        element = max_width(element, value);
    }
    if let Some(value) = style.min_height {
        element = min_height(element, value);
    }
    if let Some(value) = style.max_height {
        element = max_height(element, value);
    }
    if let Some(value) = style.gap_x() {
        element = gap_x(element, value);
    }
    if let Some(value) = style.gap_y() {
        element = gap_y(element, value);
    }
    if let Some(weight) = style.flex_grow_weight {
        element.style().flex_grow = Some(to_f32(weight));
    } else if style.flex_grow == Some(true) {
        element = element.flex_grow_1();
    }
    if let Some(shrink) = style.effective_flex_shrink() {
        element.style().flex_shrink = Some(to_f32(shrink));
    }
    if let Some(value) = style.flex_basis {
        element = flex_basis(element, value);
    }
    if let Some(columns) = style.grid_columns {
        element = if style.grid_columns_max_content() {
            element.grid_cols_max_content(columns)
        } else {
            element.grid_cols(columns)
        };
    }
    if let Some(rows) = style.grid_rows {
        if style.grid_rows_are_intrinsic() {
            element.style().grid_rows = Some(gpui::GridTemplate {
                repeat: rows,
                min_size: crate::presentation_backend::INTRINSIC_ROWS,
            });
        } else {
            element = element.grid_rows(rows);
        }
    }
    if let Some(span) = style.column_span {
        element = element.col_span(span);
    }
    if let Some(span) = style.row_span {
        element = element.row_span(span);
    }
    if let Some((column, row)) = style.grid_cell()
        && let (Ok(column), Ok(row)) = (i16::try_from(column), i16::try_from(row))
    {
        element = element.col_start(column).row_start(row);
    }
    element
}

fn apply_spacing(mut element: Div, style: &StyleProperties, direction: TextDirection) -> Div {
    if let Some(value) = style.padding.top {
        element = padding_top(element, value);
    }
    let (padding_left_value, padding_right_value) = logical_horizontal_edges(
        style.padding.left,
        style.padding.right,
        style.padding.start,
        style.padding.end,
        direction,
    );
    if let Some(value) = padding_right_value {
        element = padding_right(element, value);
    }
    if let Some(value) = style.padding.bottom {
        element = padding_bottom(element, value);
    }
    if let Some(value) = padding_left_value {
        element = padding_left(element, value);
    }
    if let Some(value) = style.margin.top {
        element = margin_top(element, value);
    }
    let (margin_left_value, margin_right_value) = logical_horizontal_edges(
        style.margin.left,
        style.margin.right,
        style.margin.start,
        style.margin.end,
        direction,
    );
    if let Some(value) = margin_right_value {
        element = margin_right(element, value);
    }
    if let Some(value) = style.margin.bottom {
        element = margin_bottom(element, value);
    }
    if let Some(value) = margin_left_value {
        element = margin_left(element, value);
    }
    element
}

fn logical_horizontal_edges<T: Copy>(
    mut left: Option<T>,
    mut right: Option<T>,
    start: Option<T>,
    end: Option<T>,
    direction: TextDirection,
) -> (Option<T>, Option<T>) {
    match direction {
        TextDirection::LeftToRight => {
            if start.is_some() {
                left = start;
            }
            if end.is_some() {
                right = end;
            }
        }
        TextDirection::RightToLeft => {
            if start.is_some() {
                right = start;
            }
            if end.is_some() {
                left = end;
            }
        }
    }
    (left, right)
}

fn logical_keyboard_key(key: &str, direction: TextDirection) -> &str {
    match (key, direction) {
        ("left", TextDirection::RightToLeft) => "right",
        ("right", TextDirection::RightToLeft) => "left",
        _ => key,
    }
}

fn apply_paint_and_text(
    element: Div,
    style: &StyleProperties,
    colors: &impl ColorResolver,
    direction: TextDirection,
) -> Div {
    let element = apply_paint(element, style, colors, direction);
    let element = apply_typography(element, style, direction);
    let element = apply_shadows(element, style, colors);
    #[cfg(feature = "vendor-gpui")]
    let mut element = element;
    #[cfg(feature = "vendor-gpui")]
    {
        element.style().isolated_opacity = style.isolated_opacity;
    }
    #[cfg(feature = "vendor-gpui")]
    {
        element.style().bottom_fade = style.bottom_fade.map(crate::BottomFade::into_native);
    }
    #[cfg(feature = "vendor-gpui")]
    {
        element.style().paint_reveal_x = style.paint_reveal_x.map(crate::PaintRevealX::into_native);
    }
    #[cfg(feature = "vendor-gpui")]
    {
        element.style().foreground_blur = style.foreground_blur.map(f64_to_f32);
    }
    #[cfg(feature = "vendor-gpui")]
    {
        element.style().foreground_grayscale = style.foreground_grayscale.map(f64_to_f32);
    }
    #[cfg(feature = "vendor-gpui")]
    {
        element.style().backdrop_blur = style.backdrop_blur.map(f64_to_f32);
    }
    element
}

/// Physical corner radii, with the logical start and end corners mirrored in RTL.
fn apply_corner_radii(
    mut element: Div,
    radii: &crate::CornerLengths,
    direction: TextDirection,
) -> Div {
    let (top_left, top_right) = logical_horizontal_edges(
        radii.top_left,
        radii.top_right,
        radii.start,
        radii.end,
        direction,
    );
    let (bottom_left, bottom_right) = logical_horizontal_edges(
        radii.bottom_left,
        radii.bottom_right,
        radii.start,
        radii.end,
        direction,
    );
    if let Some(value) = top_left {
        element = radius_top_left(element, value);
    }
    if let Some(value) = top_right {
        element = radius_top_right(element, value);
    }
    if let Some(value) = bottom_right {
        element = radius_bottom_right(element, value);
    }
    if let Some(value) = bottom_left {
        element = radius_bottom_left(element, value);
    }
    element
}

fn apply_paint(
    mut element: Div,
    style: &StyleProperties,
    colors: &impl ColorResolver,
    direction: TextDirection,
) -> Div {
    if let Some(fill) = style
        .background
        .as_deref()
        .and_then(|fill| resolve_background(fill, colors))
    {
        element.style().background = Some(fill);
    }
    if let Some(color) = style
        .text_color
        .as_ref()
        .and_then(|color| colors.resolve(color))
    {
        element = element.text_color(rgba(color.as_rgba_hex()));
    }
    if let Some(color) = style
        .border_color
        .as_ref()
        .and_then(|color| color.native_ink(&mut |value| colors.resolve(value)))
    {
        #[cfg(feature = "vendor-gpui")]
        {
            element.style().border_color = Some(color);
        }
        #[cfg(not(feature = "vendor-gpui"))]
        {
            element.style().border_color = Some(color.resolve_hsla(
                rgba(semantic_color(colors, "text_primary", 0x0017_1717).as_rgba_hex()).into(),
            ));
        }
    }
    if let Some(border_style) = style.border_style {
        match border_style {
            crate::BorderLineStyle::Solid => {
                element.style().border_style = Some(gpui::BorderStyle::Solid);
            }
            crate::BorderLineStyle::Dashed => {
                element = element.border_dashed();
            }
        }
    }
    if let Some(value) = style.border_widths.top {
        element = border_top(element, value);
    }
    let (border_left_value, border_right_value) = logical_horizontal_edges(
        style.border_widths.left,
        style.border_widths.right,
        style.border_widths.start,
        style.border_widths.end,
        direction,
    );
    if let Some(value) = border_right_value {
        element = border_right(element, value);
    }
    if let Some(value) = style.border_widths.bottom {
        element = border_bottom(element, value);
    }
    if let Some(value) = border_left_value {
        element = border_left(element, value);
    }
    element = apply_corner_radii(element, &style.radii, direction);
    if let Some(value) = style.font_size {
        element = font_size(element, value);
    }
    if let Some(opacity) = style.opacity {
        element = element.opacity(f64_to_f32(opacity));
    }
    if let Some(visible) = style.visible {
        element = if visible {
            element.visible()
        } else {
            element.invisible()
        };
    }
    if let Some(cursor) = style.cursor {
        element = element.cursor(gpui_cursor(cursor));
    }
    element
}

fn apply_typography(mut element: Div, style: &StyleProperties, direction: TextDirection) -> Div {
    #[cfg(feature = "vendor-gpui")]
    if let Some(spacing) = style.letter_spacing {
        element.text_style().letter_spacing = Some(match spacing {
            crate::LetterSpacing::Pixels(value) => {
                gpui::LetterSpacing::Pixels(px(f64_to_f32(value)))
            }
            crate::LetterSpacing::Em(value) => gpui::LetterSpacing::Em(f64_to_f32(value)),
        });
    }
    if let Some(family) = &style.font_family {
        element = element.font_family(family.clone());
    }
    if let Some(fallbacks) = &style.font_fallbacks {
        element.text_style().font_fallbacks = Some(FontFallbacks::from_fonts(fallbacks.clone()));
    }
    if let Some(features) = &style.font_features {
        element.text_style().font_features = Some(FontFeatures(Arc::new(
            features
                .iter()
                .map(|(tag, value)| (tag.clone(), *value))
                .collect(),
        )));
    }
    if let Some(weight) = style.font_weight {
        element = element.font_weight(FontWeight(f32::from(weight)));
    }
    if let Some(slant) = style.font_slant {
        element = match slant {
            FontSlant::Normal => element.not_italic(),
            FontSlant::Italic => element.italic(),
        };
    }
    if let Some(value) = style.line_height {
        element = line_height(element, value);
    }
    if let Some(align) = style.text_align {
        let align = match (align, direction) {
            (TextAlignMode::Start, TextDirection::LeftToRight)
            | (TextAlignMode::End, TextDirection::RightToLeft) => TextAlign::Left,
            (TextAlignMode::Start, TextDirection::RightToLeft)
            | (TextAlignMode::End, TextDirection::LeftToRight) => TextAlign::Right,
            (TextAlignMode::Center, _) => TextAlign::Center,
        };
        element = element.text_align(align);
    }
    if let Some(white_space) = style.white_space {
        element = match white_space {
            WhiteSpaceMode::Normal => element.whitespace_normal(),
            WhiteSpaceMode::NoWrap => element.whitespace_nowrap(),
        };
    }
    if style.text_ellipsis == Some(true) {
        element = element.text_ellipsis();
    }
    if let Some(lines) = style.line_clamp {
        element = element.line_clamp(lines);
    }
    element
}

fn apply_shadows(mut element: Div, style: &StyleProperties, colors: &impl ColorResolver) -> Div {
    if let Some(shadows) = &style.shadows {
        element = native_shadows(element, resolve_shadows(shadows, colors));
    }
    element
}

// Both ordinary and pseudo-state SDK shadow stacks describe an outer shape,
// not shadow color underneath a translucent fill. Keep this at the shared
// bridge; do not compensate separately in Button/Input/overlay painters.
#[cfg(feature = "vendor-gpui")]
fn native_shadows<S: Styled>(
    mut element: S,
    shadows: crate::presentation_backend::ShadowStack,
) -> S {
    element.style().box_shadow = Some(shadows);
    element.outer_shadow_clip(gpui::OuterShadowClip::BorderBox)
}

#[cfg(not(feature = "vendor-gpui"))]
fn native_shadows<S: Styled>(mut element: S, shadows: Vec<gpui::BoxShadow>) -> S {
    element.style().box_shadow = Some(shadows);
    element
}

fn resolve_gradient(
    gradient: &crate::LinearGradientSpec,
    colors: &impl ColorResolver,
) -> Option<Background> {
    let from = colors.resolve(&gradient.from)?;
    let to = colors.resolve(&gradient.to)?;
    Some(linear_gradient(
        f64_to_f32(gradient.angle_degrees),
        linear_color_stop(rgba(from.as_rgba_hex()), 0.0),
        linear_color_stop(rgba(to.as_rgba_hex()), 1.0),
    ))
}

#[cfg(feature = "vendor-gpui")]
fn resolve_background(
    fill: &crate::BackgroundFill,
    colors: &impl ColorResolver,
) -> Option<gpui::Fill> {
    use crate::BackgroundFill;
    match fill {
        BackgroundFill::Solid(ink) => {
            Some(match ink.native_ink(&mut |color| colors.resolve(color))? {
                crate::presentation_backend::PaintInk::Literal(color) => color.into(),
                ink => gpui::Fill::Contextual(ink),
            })
        }
        BackgroundFill::LegacyLinear(gradient) => {
            resolve_gradient(gradient, colors).map(Into::into)
        }
        BackgroundFill::Layers(layers) => layers.native(|color| colors.resolve(color)),
    }
}

#[cfg(not(feature = "vendor-gpui"))]
fn resolve_background(
    fill: &crate::BackgroundFill,
    colors: &impl ColorResolver,
) -> Option<gpui::Fill> {
    use crate::BackgroundFill;
    match fill {
        BackgroundFill::Solid(ink) => {
            let fg = semantic_color(colors, "text_primary", 0x0017_1717);
            Some(
                ink.native_ink(&mut |color| colors.resolve(color))?
                    .resolve_hsla(rgba(fg.as_rgba_hex()).into())
                    .into(),
            )
        }
        BackgroundFill::LegacyLinear(gradient) => {
            resolve_gradient(gradient, colors).map(Into::into)
        }
        BackgroundFill::Layers(layers) => layers.native(|color| colors.resolve(color)),
    }
}

#[cfg(feature = "vendor-gpui")]
pub(crate) fn resolve_shadows(
    shadows: &[crate::ShadowSpec],
    colors: &impl ColorResolver,
) -> crate::presentation_backend::ShadowStack {
    let mut contextual = false;
    let stack: Vec<_> = shadows
        .iter()
        // GPUI paints in iteration order. CSS lists the topmost layer
        // first, so reverse once at the public style boundary.
        .rev()
        .filter_map(|shadow| {
            let color = shadow
                .color
                .native_ink(&mut |value| colors.resolve(value))?;
            contextual |= matches!(
                color,
                crate::presentation_backend::PaintInk::CurrentText { .. }
            );
            Some(BoxShadow {
                color,
                offset: point(px(f64_to_f32(shadow.x)), px(f64_to_f32(shadow.y))),
                blur_radius: px(f64_to_f32(shadow.blur)),
                spread_radius: px(f64_to_f32(shadow.spread)),
                inset: shadow.inset,
            })
        })
        .collect();
    if contextual {
        crate::presentation_backend::ShadowStack::Contextual(stack.into())
    } else {
        crate::presentation_backend::ShadowStack::Literal(
            stack
                .into_iter()
                .map(|shadow| BoxShadow {
                    color: shadow.color.resolve_hsla(gpui::Hsla::default()),
                    offset: shadow.offset,
                    blur_radius: shadow.blur_radius,
                    spread_radius: shadow.spread_radius,
                    inset: shadow.inset,
                })
                .collect(),
        )
    }
}

#[cfg(not(feature = "vendor-gpui"))]
pub(crate) fn resolve_shadows(
    shadows: &[crate::ShadowSpec],
    colors: &impl ColorResolver,
) -> Vec<gpui::BoxShadow> {
    let fg = semantic_color(colors, "text_primary", 0x0017_1717);
    shadows
        .iter()
        .rev()
        .filter_map(|shadow| {
            let color = shadow
                .color
                .native_ink(&mut |value| colors.resolve(value))?
                .resolve_hsla(rgba(fg.as_rgba_hex()).into());
            Some(BoxShadow {
                color,
                offset: point(px(f64_to_f32(shadow.x)), px(f64_to_f32(shadow.y))),
                blur_radius: px(f64_to_f32(shadow.blur)),
                spread_radius: px(f64_to_f32(shadow.spread)),
                inset: shadow.inset,
            })
        })
        .collect()
}

macro_rules! definite_length_fn {
    ($name:ident, $method:ident) => {
        fn $name(element: Div, value: Length) -> Div {
            match value {
                Length::Pixels(value) => element.$method(px(to_f32(value))),
                Length::Rems(value) => element.$method(rems(to_f32(value))),
                Length::Relative(value) => element.$method(relative(to_f32(value))),
                Length::Token(_) => element,
            }
        }
    };
}

definite_length_fn!(gap_x, gap_x);
definite_length_fn!(gap_y, gap_y);
definite_length_fn!(padding_top, pt);
definite_length_fn!(padding_right, pr);
definite_length_fn!(padding_bottom, pb);
definite_length_fn!(padding_left, pl);

macro_rules! layout_length_fn {
    ($name:ident, $method:ident) => {
        fn $name(element: Div, value: LayoutLength) -> Div {
            match value {
                LayoutLength::Definite(Length::Pixels(value)) => element.$method(px(to_f32(value))),
                LayoutLength::Signed(SignedLength::Pixels(value)) => {
                    element.$method(px(f64_to_f32(value)))
                }
                LayoutLength::Definite(Length::Rems(value)) => element.$method(rems(to_f32(value))),
                LayoutLength::Signed(SignedLength::Rems(value)) => {
                    element.$method(rems(f64_to_f32(value)))
                }
                LayoutLength::Definite(Length::Relative(value)) => {
                    element.$method(relative(to_f32(value)))
                }
                LayoutLength::Signed(SignedLength::Relative(value)) => {
                    element.$method(relative(f64_to_f32(value)))
                }
                LayoutLength::Auto => element.$method(auto()),
                LayoutLength::Definite(Length::Token(_)) => element,
            }
        }
    };
}

layout_length_fn!(width, w);
layout_length_fn!(height, h);
layout_length_fn!(min_width, min_w);
layout_length_fn!(max_width, max_w);
layout_length_fn!(min_height, min_h);
layout_length_fn!(max_height, max_h);
layout_length_fn!(margin_top, mt);
layout_length_fn!(margin_right, mr);
layout_length_fn!(margin_bottom, mb);
layout_length_fn!(margin_left, ml);
layout_length_fn!(inset_top, top);
layout_length_fn!(inset_right, right);
layout_length_fn!(inset_bottom, bottom);
layout_length_fn!(inset_left, left);
layout_length_fn!(flex_basis, flex_basis);

macro_rules! absolute_length_fn {
    ($name:ident, $method:ident) => {
        fn $name(element: Div, value: Length) -> Div {
            match value {
                Length::Pixels(value) => element.$method(px(to_f32(value))),
                Length::Rems(value) => element.$method(rems(to_f32(value))),
                Length::Relative(_) | Length::Token(_) => element,
            }
        }
    };
}

absolute_length_fn!(border_top, border_t);
absolute_length_fn!(border_right, border_r);
absolute_length_fn!(border_bottom, border_b);
absolute_length_fn!(border_left, border_l);
absolute_length_fn!(radius_top_left, rounded_tl);
absolute_length_fn!(radius_top_right, rounded_tr);
absolute_length_fn!(radius_bottom_right, rounded_br);
absolute_length_fn!(radius_bottom_left, rounded_bl);

fn font_size(element: Div, value: Length) -> Div {
    match value {
        Length::Pixels(value) => element.text_size(px(to_f32(value))),
        Length::Rems(value) => element.text_size(rems(to_f32(value))),
        Length::Relative(_) | Length::Token(_) => element,
    }
}

fn line_height(element: Div, value: Length) -> Div {
    match value {
        Length::Pixels(value) => element.line_height(px(to_f32(value))),
        Length::Rems(value) => element.line_height(rems(to_f32(value))),
        Length::Relative(_) | Length::Token(_) => element,
    }
}

const fn gpui_cursor(cursor: CursorKind) -> CursorStyle {
    match cursor {
        CursorKind::Default => CursorStyle::Arrow,
        CursorKind::Pointer => CursorStyle::PointingHand,
        CursorKind::Text => CursorStyle::IBeam,
        CursorKind::Move => CursorStyle::OpenHand,
        CursorKind::Crosshair => CursorStyle::Crosshair,
        CursorKind::NotAllowed => CursorStyle::OperationNotAllowed,
        CursorKind::ResizeHorizontal => CursorStyle::ResizeLeftRight,
        CursorKind::ResizeVertical => CursorStyle::ResizeUpDown,
    }
}

#[allow(clippy::cast_possible_truncation)]
fn to_f32(value: f64) -> f32 {
    debug_assert!(value.is_finite() && value >= 0.0 && value <= f64::from(f32::MAX));
    value as f32
}

/// Minimal GPUI view for a previously evaluated Rhai tree or a Host-built tree.
pub struct StaticUiView {
    tree: crate::RetainedUiTree,
    semantics: crate::CommittedSemanticFrame,
    primitives: PrimitiveRegistry,
    theme: Option<Box<crate::ThemeVariant>>,
}

#[derive(Debug, thiserror::Error)]
pub enum StaticUiViewError {
    #[error(transparent)]
    Reconcile(#[from] crate::ReconcileError),
    #[error(transparent)]
    Accessibility(#[from] crate::AccessibilityError),
    #[error(transparent)]
    Theme(#[from] crate::ThemeError),
}

impl StaticUiView {
    /// Create a retained view from one accepted root snapshot.
    ///
    /// # Errors
    ///
    /// Returns structural reconciliation errors such as duplicate sibling keys.
    pub fn new(root: UiNode) -> Result<Self, StaticUiViewError> {
        Self::with_primitives(root, PrimitiveRegistry::new())
    }

    /// Create a retained view with a custom primitive registry.
    ///
    /// # Errors
    ///
    /// Returns structural reconciliation errors such as duplicate sibling keys.
    pub fn with_primitives(
        root: UiNode,
        primitives: PrimitiveRegistry,
    ) -> Result<Self, StaticUiViewError> {
        let mut tree = crate::RetainedUiTree::new();
        tree.reconcile(root)?;
        let semantics = crate::CommittedSemanticFrame::from_retained(&tree)?;
        Ok(Self {
            tree,
            semantics,
            primitives,
            theme: None,
        })
    }

    /// Resolve symbolic colors, lengths and typography against a Host-owned
    /// theme snapshot. This does not create a script engine or theme manager.
    ///
    /// # Errors
    ///
    /// Returns an invalid-theme error without accepting the snapshot.
    pub fn with_theme(mut self, theme: crate::ThemeVariant) -> Result<Self, StaticUiViewError> {
        theme.validate()?;
        self.theme = Some(Box::new(theme));
        Ok(self)
    }

    /// Replace only the theme; keyed nodes, primitive entities and callbacks
    /// stay owned by the accepted tree. `None` restores literal-only rendering.
    /// The Host owns selection, system appearance and scheduling.
    ///
    /// # Errors
    ///
    /// Returns an invalid-theme error without changing the current snapshot.
    pub fn set_theme(
        &mut self,
        theme: Option<crate::ThemeVariant>,
        cx: &mut Context<Self>,
    ) -> Result<bool, StaticUiViewError> {
        if let Some(theme) = &theme {
            theme.validate()?;
        }
        if self.theme.as_deref() == theme.as_ref() {
            return Ok(false);
        }
        self.theme = theme.map(Box::new);
        cx.notify();
        Ok(true)
    }

    /// Reconcile and atomically accept a new Host-owned snapshot.
    ///
    /// # Errors
    ///
    /// Returns structural reconciliation errors without changing the live root.
    pub fn set_root(
        &mut self,
        root: UiNode,
        cx: &mut Context<Self>,
    ) -> Result<crate::ReconcileReport, StaticUiViewError> {
        let mut tree = self.tree.clone();
        let report = tree.reconcile(root)?;
        let semantics = crate::CommittedSemanticFrame::from_retained(&tree)?;
        self.tree = tree;
        self.semantics = semantics;
        cx.notify();
        Ok(report)
    }

    #[must_use]
    pub fn root(&self) -> Option<&UiNode> {
        self.tree.root()
    }

    #[must_use]
    pub const fn retained(&self) -> &crate::RetainedUiTree {
        &self.tree
    }

    fn render_with_colors(&self, a11y_active: bool, colors: &impl ColorResolver) -> AnyElement {
        GpuiNodeRenderer::render_retained_with_committed_semantics(
            &self.tree,
            &self.semantics,
            a11y_active,
            colors,
            &InteractionState::default(),
            &self.primitives,
        )
    }
}

impl Render for StaticUiView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::app::read_host_frame_epoch(cx);
        if let Err(error) = self.primitives.retain_tree(&self.tree) {
            return div()
                .child(format!("Custom primitive lifecycle error: {error}"))
                .into_any_element();
        }
        self.root().map_or_else(
            || {
                div()
                    .child("Static UI view has no accepted root")
                    .into_any_element()
            },
            |_| match self.theme.as_deref() {
                Some(theme) => self.render_with_colors(window.is_a11y_active(), theme),
                None => self.render_with_colors(window.is_a11y_active(), &LiteralColorResolver),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn focus_rings_borrow_only_explicit_focus_scopes() {
        let ring = Style::new()
            .focus_ring(
                Length::Pixels(2.0),
                Length::Pixels(2.0),
                ColorValue::Literal(Rgba8::from_rgb_hex(0x0000_55ff)),
            )
            .unwrap();
        let group = InteractionState::default().with(PseudoState::GroupFocused);
        let within = InteractionState::default().with(PseudoState::FocusWithin);
        assert!(focus_ring_visible(
            &ring,
            &InteractionState::default(),
            true
        ));
        assert!(!focus_ring_visible(&ring, &group, false));
        assert!(!focus_ring_visible(&ring, &within, false));
        assert!(focus_ring_visible(
            &Style::new().group_focus(&ring),
            &group,
            false
        ));
        assert!(!focus_ring_visible(
            &Style::new().group_focus(&ring),
            &within,
            false
        ));
        assert!(focus_ring_visible(
            &Style::new().focus_within(&ring),
            &within,
            false
        ));
        assert!(!focus_ring_visible(
            &Style::new().focus_within(&ring),
            &group,
            false
        ));
    }
    use super::*;
    use crate::{ColorValue, Length, Rgba8, Style};

    struct TypographyResolver;

    impl ColorResolver for TypographyResolver {
        fn resolve_token(&self, _token: &str) -> Option<Rgba8> {
            None
        }

        fn resolve_typography_in(
            &self,
            role: &str,
            _environment: &crate::Environment,
        ) -> Option<crate::ResolvedTypography> {
            (role == "body").then(|| crate::ResolvedTypography {
                family: Some("JetBrains Mono".to_owned()),
                fallbacks: vec!["PingFang SC".to_owned()],
                size: Length::Pixels(12.0),
                line_height: Length::Pixels(16.0),
                weight: 400,
            })
        }
    }

    #[test]
    fn owned_color_snapshot_matches_the_native_primitive_theme_surface() {
        let engine = crate::RuntimeEngine::new();
        let mut theme = crate::load_theme_with_layers(
            engine.engine(),
            Some(
                &crate::load_token_base(
                    engine.engine(),
                    "tokens.rhai",
                    include_str!("../../../registry/tokens.rhai"),
                )
                .unwrap(),
            ),
            "default_light.rhai",
            include_str!("../../../registry/themes/default_light.rhai"),
            &crate::ThemeTokenOverrides::default(),
        )
        .unwrap();
        let custom = Rgba8::from_rgba_hex(0x55aa_ccff);
        std::sync::Arc::make_mut(&mut theme.tokens)
            .namespaces
            .insert(
                "brand".to_owned(),
                BTreeMap::from([("tint".to_owned(), crate::ThemeTokenValue::Color(custom))]),
            );
        let snapshot = OwnedColorResolver::capture(&theme);
        assert_eq!(
            snapshot.resolve(&ColorValue::Token("selection".to_owned())),
            theme.tokens.color("selection")
        );
        assert_eq!(
            snapshot.resolve(&ColorValue::Token("table.selection".to_owned())),
            theme.tokens.color("table.selection")
        );
        assert_eq!(
            snapshot.resolve_length(Length::theme_spacing("xxs").unwrap()),
            Some(Length::Pixels(2.0))
        );
        assert_eq!(
            snapshot.resolve(&ColorValue::Token("brand.tint".to_owned())),
            Some(custom)
        );
    }

    #[test]
    fn declarative_nodes_and_typed_styles_convert_without_a_gpui_context() {
        let root = UiNode::column(vec![
            UiNode::text("one"),
            UiNode::text("two"),
            UiNode::svg("<svg viewBox='0 0 1 1'><path fill='currentColor' d='M0 0L1 1'/></svg>")
                .unwrap()
                .with_style(
                    &Style::new().text_color(ColorValue::Literal(Rgba8::from_rgb_hex(0x00ff_ffff))),
                ),
        ])
        .with_style(
            &Style::new()
                .gap(Length::pixels(8.0).unwrap())
                .background(ColorValue::Literal(Rgba8::from_rgb_hex(0x0022_2222))),
        );
        let _element = GpuiNodeRenderer::render(&root);
    }

    #[test]
    fn styled_inline_svg_fills_its_node_box_without_losing_intrinsic_default() {
        let bytes = b"<svg width='24' height='24' viewBox='0 0 24 24'></svg>".to_vec();
        let image = crate::asset::svg_image(&bytes, None).unwrap();
        let mut sized = crate::image_element::sized_image(Arc::clone(&image), true);
        assert_eq!(sized.style().size.width, Some(relative(1.0).into()));
        assert_eq!(sized.style().size.height, Some(relative(1.0).into()));

        let mut intrinsic = crate::image_element::sized_image(image, false);
        assert_eq!(intrinsic.style().size.width, None);
        assert_eq!(intrinsic.style().size.height, None);
    }

    #[test]
    fn ambient_text_color_inherits_and_a_local_value_wins() {
        let inherited = Rgba8::from_rgb_hex(0x0012_34ab);
        assert_eq!(
            resolve_ambient_text_color(&Style::new().base, &LiteralColorResolver, Some(inherited)),
            Some(inherited)
        );

        let local = Rgba8::from_rgb_hex(0x00ab_cd12);
        assert_eq!(
            resolve_ambient_text_color(
                &Style::new().text_color(ColorValue::Literal(local)).base,
                &LiteralColorResolver,
                Some(inherited)
            ),
            Some(local)
        );
        let reset = Style::new()
            .text_color(ColorValue::Literal(local))
            .merged(&Style::new().inherit_text_color());
        assert_eq!(
            resolve_ambient_text_color(&reset.base, &LiteralColorResolver, Some(inherited)),
            Some(inherited)
        );
    }

    #[test]
    fn asset_svg_uses_an_ancestor_text_color() {
        let assets = AssetRegistry::new();
        assets
            .register(
                "app",
                crate::InMemoryAssetProvider::new(BTreeMap::from([(
                    "icon".to_owned(),
                    crate::AssetData {
                        mime_type: "image/svg+xml".to_owned(),
                        bytes: br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><rect width="1" height="1" fill="currentColor"/></svg>"#.to_vec(),
                    },
                )])),
            )
            .unwrap();
        let handle = assets
            .load_image(&crate::AssetId::parse("app/icon").unwrap())
            .unwrap();
        let color = Rgba8::from_rgb_hex(0x0012_34ab);
        let root = UiNode::row(vec![UiNode::image(handle.opaque().clone())])
            .with_style(&Style::new().text_color(ColorValue::Literal(color)));
        let dispatcher = NodeEventDispatcher::new(|_, _, _, _, _| EventPropagation::Handled);

        let _element = GpuiNodeRenderer::render_with_runtime(
            &root,
            &LiteralColorResolver,
            &InteractionState::default(),
            &PrimitiveRegistry::new(),
            &assets,
            &dispatcher,
        );

        assert!(matches!(
            assets
                .image_source_tinted(handle.opaque(), Some(color))
                .unwrap(),
            gpui::ImageSource::Custom(_)
        ));
    }

    #[test]
    fn symbolic_typography_resolves_and_explicit_fields_win() {
        let mut style = Style::new()
            .typography("body")
            .unwrap()
            .font_weight(650)
            .unwrap()
            .base
            .clone();
        resolve_typography_role(&mut style, &TypographyResolver);
        assert_eq!(style.font_family.as_deref(), Some("JetBrains Mono"));
        assert_eq!(
            style.font_fallbacks.as_deref(),
            Some(["PingFang SC".to_owned()].as_slice())
        );
        assert_eq!(style.font_size, Some(Length::Pixels(12.0)));
        assert_eq!(style.line_height, Some(Length::Pixels(16.0)));
        assert_eq!(style.font_weight, Some(650));
    }

    #[test]
    fn pseudo_paint_preserves_native_border_text_and_opacity_states() {
        let hover = Style::new()
            .background(ColorValue::Literal(Rgba8::from_rgb_hex(0x0011_2233)))
            .border_color(ColorValue::Literal(Rgba8::from_rgb_hex(0x0044_5566)))
            .text_color(ColorValue::Literal(Rgba8::from_rgb_hex(0x0077_8899)))
            .opacity(0.625)
            .unwrap();
        let paint = pseudo_paint(Some(&hover.base), &LiteralColorResolver);
        assert_eq!(paint.background, Some(rgba(0x1122_33ff).into()));
        assert_eq!(
            paint.border,
            Some(crate::presentation_backend::PaintInk::Literal(rgba(
                0x4455_66ff
            )))
        );
        assert_eq!(paint.text, Some(Rgba8::from_rgb_hex(0x0077_8899)));
        assert_eq!(paint.opacity, Some(0.625));
    }

    #[test]
    fn cursor_move_shows_the_open_hand() {
        assert_eq!(gpui_cursor(CursorKind::Move), CursorStyle::OpenHand);
    }

    #[test]
    fn focus_paint_covers_hover_paint_only_where_it_sets_a_field() {
        let hover = PseudoPaint {
            background: Some(rgba(0x0000_ffff).into()),
            border: Some(crate::presentation_backend::PaintInk::Literal(rgba(
                0x00ff_00ff,
            ))),
            text: None,
            opacity: Some(0.5),
            ..PseudoPaint::default()
        };
        let focus = PseudoPaint {
            background: Some(rgba(0xff00_00ff).into()),
            border: None,
            text: Some(Rgba8::from_rgb_hex(0x00ff_ffff)),
            opacity: None,
            ..PseudoPaint::default()
        };
        let painted = hover.under(&focus);
        assert_eq!(painted.background, focus.background);
        assert_eq!(painted.border, hover.border);
        assert_eq!(painted.text, focus.text);
        assert_eq!(painted.opacity, Some(0.5));
    }

    #[test]
    fn aligned_text_nodes_become_flex_content_boxes() {
        let node = UiNode::text("Centered").with_style(
            &Style::new()
                .items_center()
                .justify_center()
                .height(Length::pixels(32.0).unwrap()),
        );
        let mut resolved = node.style().resolve(&InteractionState::default());

        normalize_aligned_content_layout(&node, &mut resolved);

        assert_eq!(resolved.display, Some(DisplayMode::Flex));
        assert_eq!(resolved.align, Some(Align::Center));
        assert_eq!(resolved.justify, Some(Justify::Center));
    }

    #[test]
    fn aligned_primitive_nodes_become_flex_content_boxes() {
        // A field: a native editor centered in a box that only sets a minimum height.
        let field = UiNode::custom(crate::PrimitiveNode {
            primitive: crate::PrimitiveId::parse("test.editor").unwrap(),
            key: None,
            props: crate::PrimitiveProps::new(),
        })
        .with_style(
            &Style::new()
                .items_center()
                .min_height(Length::pixels(32.0).unwrap()),
        );
        let mut resolved = field.style().resolve(&InteractionState::default());
        normalize_aligned_content_layout(&field, &mut resolved);
        assert_eq!(resolved.display, Some(DisplayMode::Flex));

        // Without alignment the native element keeps the block a box is by default.
        let plain = UiNode::custom(crate::PrimitiveNode {
            primitive: crate::PrimitiveId::parse("test.editor").unwrap(),
            key: None,
            props: crate::PrimitiveProps::new(),
        });
        let mut resolved = plain.style().resolve(&InteractionState::default());
        normalize_aligned_content_layout(&plain, &mut resolved);
        assert_eq!(resolved.display, None);
    }

    #[test]
    fn sampled_motion_values_override_dimensions_and_transform_without_rhai() {
        let values = BTreeMap::from([
            (
                MotionKey::for_node("root/card", MotionProperty::Width),
                180.0,
            ),
            (
                MotionKey::for_node("root/card", MotionProperty::ClipHeight),
                64.0,
            ),
            (
                MotionKey::for_node("root/card", MotionProperty::TranslateX),
                12.0,
            ),
        ]);
        let sampled = node_motion(&values, "root/card");
        let mut style = StyleProperties::default();
        apply_motion_dimensions(&mut style, &sampled);
        assert_eq!(style.width, Some(Length::Pixels(180.0).into()));
        assert_eq!(style.height, Some(Length::Pixels(64.0).into()));
        assert_eq!(sampled.translate_x, Some(12.0));
    }

    #[test]
    fn sampled_fractional_width_wins_regardless_of_sample_order() {
        let pixels = (MotionProperty::Width, 180.0);
        let fraction = (MotionProperty::WidthFraction, 0.5);
        for order in [[pixels, fraction], [fraction, pixels]] {
            let mut sampled = NodeMotionValues::default();
            for (property, value) in order {
                sampled.set(property, value);
            }
            let mut style = StyleProperties::default();
            apply_motion_dimensions(&mut style, &sampled);
            assert_eq!(style.width, Some(Length::Relative(0.5).into()));
        }
    }

    #[test]
    fn a_node_samples_only_its_own_motion_values() {
        let key = MotionKey::for_node;
        let values = BTreeMap::from([
            (key("root/car", MotionProperty::PathProgress), 1.0),
            (key("root/card", MotionProperty::Opacity), 0.5),
            (key("root/card", MotionProperty::PathProgress), 0.25),
            (key("root/card/x", MotionProperty::Opacity), 2.0),
            (key("root/cardx", MotionProperty::Width), 3.0),
        ]);
        let card = node_motion(&values, "root/card");
        assert_eq!(card.opacity, Some(0.5));
        assert_eq!(card.path_progress, Some(0.25));
        assert_eq!(card.width, None);
        assert!(node_motion(&values, "root/ca").opacity.is_none());
        assert_eq!(
            node_motion(&values, "root/cardx").width,
            Some(SampledWidth::Pixels(3.0))
        );
    }

    #[test]
    fn native_signal_values_override_approved_properties_without_rhai() {
        let component = crate::ComponentInstancePath::root("Meter", "primary");
        let id =
            crate::SignalId::new(component.clone(), "width", crate::SignalKind::Float).unwrap();
        let signal = crate::NativeSignal::new(id.clone());
        let node = UiNode::text("meter")
            .with_signal_binding(crate::SignalProperty::Width, signal.clone())
            .unwrap();
        let mut registry = crate::SignalRegistry::new();
        registry.reconcile(
            &component,
            BTreeMap::from([(
                id,
                crate::signal::SignalDescriptor::new(crate::SignalValue::Float(80.0)),
            )]),
        );
        registry
            .write(&signal, crate::SignalValue::Float(144.0))
            .unwrap();
        let values = node_signals(&registry, &node);
        let mut style = StyleProperties::default();
        apply_signal_style(&mut style, &values);
        assert_eq!(style.width, Some(Length::Pixels(144.0).into()));
    }

    #[test]
    fn canvas_signal_transform_is_shared_by_paint_and_hit_testing() {
        let component = crate::ComponentInstancePath::root("PanZoom", "viewport");
        let scale_ids = (
            crate::SignalId::new(component.clone(), "scale-x", crate::SignalKind::Float).unwrap(),
            crate::SignalId::new(component.clone(), "scale-y", crate::SignalKind::Float).unwrap(),
        );
        let rotate_id =
            crate::SignalId::new(component.clone(), "rotate", crate::SignalKind::Float).unwrap();
        let scale_x = crate::NativeSignal::new(scale_ids.0.clone());
        let scale_y = crate::NativeSignal::new(scale_ids.1.clone());
        let rotate = crate::NativeSignal::new(rotate_id.clone());
        let scene = crate::CanvasScene::new(vec![crate::CanvasCommand::Rect {
            key: "target".to_owned(),
            x: 20.0,
            y: 25.0,
            width: 20.0,
            height: 20.0,
            fill: ColorValue::Token("accent".to_owned()).into(),
        }])
        .unwrap();
        let node = UiNode::canvas(scene.clone())
            .with_signal_binding(crate::SignalProperty::ScaleX, scale_x)
            .unwrap()
            .with_signal_binding(crate::SignalProperty::ScaleY, scale_y)
            .unwrap()
            .with_signal_binding(crate::SignalProperty::Rotate, rotate)
            .unwrap();
        let mut registry = crate::SignalRegistry::new();
        registry.reconcile(
            &component,
            BTreeMap::from([
                (
                    scale_ids.0,
                    crate::signal::SignalDescriptor::new(crate::SignalValue::Float(1.6)),
                ),
                (
                    scale_ids.1,
                    crate::signal::SignalDescriptor::new(crate::SignalValue::Float(0.8)),
                ),
                (
                    rotate_id,
                    crate::signal::SignalDescriptor::new(crate::SignalValue::Float(19.0)),
                ),
            ]),
        );
        let mut motion = NodeMotionValues::default();
        apply_canvas_signal_transform(&mut motion, &node_signals(&registry, &node));
        let mut tree = RetainedUiTree::new();
        tree.reconcile(node).unwrap();
        let retained = tree.root_id().unwrap();
        let geometry = crate::GeometryRegistry::new();
        let bounds = crate::GeometryBounds::new(100.0, 50.0, 120.0, 90.0).unwrap();
        geometry.update(
            retained,
            crate::ElementGeometry {
                layout: bounds,
                visual: bounds,
                clip: None,
            },
        );
        geometry.update_canvas_transform(retained, motion.canvas_transform());
        let paint_bounds = Bounds::new(point(px(100.0), px(50.0)), gpui::size(px(120.0), px(90.0)));
        let painted = node_canvas_point(paint_bounds, 30.0, 35.0, motion.canvas_transform());
        let context = PointerPayloadContext::retained(retained, geometry, Some(scene), Vec::new());
        let payload = context.enrich(pointer_payload(
            painted,
            Some(MouseButton::Left),
            vec![MouseButton::Left],
            Modifiers::default(),
            1,
            false,
        ));
        let UiValue::Map(payload) = payload else {
            unreachable!()
        };
        assert_eq!(payload["canvas_key"], UiValue::String("target".to_owned()));
    }

    #[test]
    fn optional_width_override_activates_fixed_layout_only_when_present() {
        let mut base = Style::new().flex_shrink_weight(4.0).unwrap().base.clone();
        base.flex_basis = Some(Length::Relative(0.0).into());
        base.flex_grow_weight = Some(2.0);
        apply_signal_style(&mut base, &NodeSignalValues::default());
        assert_eq!(base.flex_grow_weight, Some(2.0));
        assert_eq!(base.effective_flex_shrink(), Some(4.0));
        let mut overridden = base;
        apply_signal_style(
            &mut overridden,
            &NodeSignalValues {
                width_override: Some(180.0),
                ..NodeSignalValues::default()
            },
        );
        assert_eq!(overridden.width, Some(Length::Pixels(180.0).into()));
        assert_eq!(overridden.flex_basis, None);
        assert_eq!(overridden.flex_grow, Some(false));
        assert_eq!(overridden.flex_grow_weight, None);
        assert_eq!(overridden.flex_shrink, Some(false));
        assert_eq!(overridden.effective_flex_shrink(), Some(0.0));
        assert!(overridden.flex_shrink_weight().is_none());
    }

    #[test]
    fn property_specific_layout_values_reach_gpui_without_loss() {
        let mut automatic = width(div(), LayoutLength::Auto);
        assert_eq!(automatic.style().size.width, Some(auto()));

        let mut signed = margin_left(div(), LayoutLength::Signed(SignedLength::Pixels(-12.0)));
        assert_eq!(
            signed.style().margin.left,
            Some(gpui::Length::from(px(-12.0)))
        );

        let mut weighted = apply_layout_dimensions(
            div(),
            &StyleProperties {
                flex_grow_weight: Some(2.5),
                flex_basis: Some(Length::Relative(0.0).into()),
                ..StyleProperties::default()
            },
        );
        assert_eq!(weighted.style().flex_grow, Some(2.5));
        assert_eq!(weighted.style().flex_basis, Some(relative(0.0).into()));
    }

    #[test]
    fn committed_semantics_write_native_role_label_state_and_range() {
        let source = UiNode::text("ignored")
            .with_attribute("role", UiValue::String("slider".to_owned()))
            .with_attribute("label", UiValue::String("Volume".to_owned()))
            .with_attribute("value", UiValue::Float(25.0))
            .with_attribute("value_min", UiValue::Float(0.0))
            .with_attribute("value_max", UiValue::Float(100.0))
            .with_attribute("orientation", UiValue::String("horizontal".to_owned()));
        let mut retained = RetainedUiTree::new();
        retained.reconcile(source).unwrap();
        let frame = crate::CommittedSemanticFrame::from_retained(&retained).unwrap();
        let semantic = frame.node(retained.root_id().unwrap()).unwrap();
        let element = apply_native_semantics(div().id("volume"), Some(semantic));
        assert_eq!(element.a11y_role(), Some(gpui::Role::Slider));
        let mut node = gpui::accesskit::Node::new(gpui::Role::Slider);
        element.write_a11y_info(&mut node);
        assert_eq!(node.label(), Some("Volume"));
        assert_eq!(node.value(), Some("25"));
        assert_eq!(node.numeric_value(), Some(25.0));
        assert_eq!(node.min_numeric_value(), Some(0.0));
        assert_eq!(node.max_numeric_value(), Some(100.0));
        assert_eq!(node.orientation(), Some(gpui::Orientation::Horizontal));
    }

    #[test]
    fn plain_text_semantics_use_a_valued_native_label() {
        let mut retained = RetainedUiTree::new();
        retained.reconcile(UiNode::text("Ready")).unwrap();
        let frame = crate::CommittedSemanticFrame::from_retained(&retained).unwrap();
        let semantic = frame.node(retained.root_id().unwrap()).unwrap();
        let element = apply_native_semantics(div().id("status-text"), Some(semantic));

        assert_eq!(semantic.role, "text");
        assert_eq!(element.a11y_role(), Some(gpui::Role::Label));
        let mut node = gpui::accesskit::Node::new(gpui::Role::Label);
        element.write_a11y_info(&mut node);
        assert_eq!(node.label(), None);
        assert_eq!(node.value(), Some("Ready"));
        assert_eq!(node.character_lengths(), [] as [u8; 0]);
    }

    #[test]
    fn logical_spacing_resolves_to_physical_edges_in_both_directions() {
        let start = Length::Pixels(12.0);
        let end = Length::Pixels(4.0);
        assert_eq!(
            logical_horizontal_edges(
                None,
                None,
                Some(start),
                Some(end),
                TextDirection::LeftToRight,
            ),
            (Some(start), Some(end))
        );
        assert_eq!(
            logical_horizontal_edges(
                None,
                None,
                Some(start),
                Some(end),
                TextDirection::RightToLeft,
            ),
            (Some(end), Some(start))
        );
    }

    #[test]
    fn logical_corners_round_the_inline_start_and_mirror_in_rtl() {
        let style = Style::new()
            .radius(Length::Pixels(0.0))
            .radius_start(Length::Pixels(6.0));
        let corners = |direction| {
            let mut element = apply_paint(div(), &style.base, &TypographyResolver, direction);
            let radii = element.style().corner_radii.clone();
            [
                radii.top_left,
                radii.top_right,
                radii.bottom_right,
                radii.bottom_left,
            ]
            .map(|corner| corner.map(|value| format!("{value:?}")))
        };
        let six = Some(format!("{:?}", gpui::AbsoluteLength::Pixels(px(6.0))));
        let zero = Some(format!("{:?}", gpui::AbsoluteLength::Pixels(px(0.0))));
        assert_eq!(
            corners(TextDirection::LeftToRight),
            [six.clone(), zero.clone(), zero.clone(), six.clone()]
        );
        assert_eq!(
            corners(TextDirection::RightToLeft),
            [zero.clone(), six.clone(), six, zero]
        );
    }

    #[test]
    fn rtl_keyboard_navigation_maps_physical_arrows_to_logical_handlers() {
        assert_eq!(
            logical_keyboard_key("left", TextDirection::RightToLeft),
            "right"
        );
        assert_eq!(
            logical_keyboard_key("right", TextDirection::RightToLeft),
            "left"
        );
        assert_eq!(
            logical_keyboard_key("left", TextDirection::LeftToRight),
            "left"
        );
        assert_eq!(
            logical_keyboard_key("down", TextDirection::RightToLeft),
            "down"
        );
    }

    #[test]
    fn logical_overlay_edges_resolve_against_text_direction() {
        let spec = |placement| crate::OverlayNodeSpec {
            id: crate::OverlayId::new("logical-sheet"),
            owner: None,
            parent: None,
            kind: crate::OverlayKind::Sheet,
            placement,
            align: crate::OverlayAlign::Center,
            anchor: None,
            open: true,
            gap: 0.0,
            modal: true,
            dismiss: crate::OverlayDismissPolicy {
                escape: true,
                outside: true,
            },
            tooltip_delays: None,
            initial_focus: crate::OverlayInitialFocus::Panel,
            activate_on_trigger: false,
            width_policy: crate::OverlayWidthPolicy::Content,
        };
        assert_eq!(
            scoped_overlay_spec(
                &spec(crate::OverlayPlacement::Start),
                "view",
                TextDirection::RightToLeft,
                None,
            )
            .placement,
            crate::OverlayPlacement::Right
        );
        assert_eq!(
            scoped_overlay_spec(
                &spec(crate::OverlayPlacement::End),
                "view",
                TextDirection::RightToLeft,
                None,
            )
            .placement,
            crate::OverlayPlacement::Left
        );
    }

    #[test]
    fn retained_tab_order_reads_explicit_group_indices() {
        let node = UiNode::text("tab")
            .with_attribute("tab_index", UiValue::Integer(7))
            .with_attribute("tab_stop", UiValue::Bool(false))
            .with_attribute("tab_group", UiValue::Bool(true));
        assert_eq!(node_tab_index(&node), 7);
        assert!(!node_tab_stop(&node));
        assert!(node_has_focus_declaration(&node));
        let _element = GpuiNodeRenderer::render(&node);
    }

    #[test]
    fn pointer_payload_uses_committed_local_geometry_and_canvas_hit_key() {
        let scene = crate::CanvasScene::new(vec![crate::CanvasCommand::Rect {
            key: "clip".to_owned(),
            x: 0.0,
            y: 0.0,
            width: 40.0,
            height: 30.0,
            fill: ColorValue::Token("accent".to_owned()).into(),
        }])
        .unwrap();
        let mut tree = crate::RetainedUiTree::new();
        tree.reconcile(UiNode::canvas(scene.clone()).with_key("canvas"))
            .unwrap();
        let node = tree.root_id().unwrap();
        let geometry = crate::GeometryRegistry::new();
        geometry.update(
            node,
            crate::ElementGeometry {
                layout: crate::GeometryBounds::new(100.0, 50.0, 200.0, 120.0).unwrap(),
                visual: crate::GeometryBounds::new(105.0, 54.0, 200.0, 120.0).unwrap(),
                clip: None,
            },
        );
        let outer_scroll = ScrollHandle::new();
        outer_scroll.set_offset(point(px(-10.0), px(-20.0)));
        let inner_scroll = ScrollHandle::new();
        inner_scroll.set_offset(point(px(-3.0), px(-4.0)));
        let context = PointerPayloadContext::retained(
            node,
            geometry,
            Some(scene),
            vec![outer_scroll, inner_scroll],
        );
        let payload = context.enrich(pointer_payload(
            point(px(112.0), px(68.0)),
            Some(MouseButton::Left),
            vec![MouseButton::Left],
            Modifiers::default(),
            1,
            false,
        ));
        let UiValue::Map(payload) = payload else {
            unreachable!()
        };
        assert_eq!(payload["canvas_key"], UiValue::String("clip".to_owned()));
        assert_eq!(
            payload["target"],
            crate::GeometryBounds::new(105.0, 54.0, 200.0, 120.0)
                .unwrap()
                .into_value()
        );
        assert!(value_point(&payload["local"]).is_some_and(|(x, y)| {
            (x - 7.0).abs() < f64::EPSILON && (y - 14.0).abs() < f64::EPSILON
        }));
        assert!(value_point(&payload["content"]).is_some_and(|(x, y)| {
            (x - 20.0).abs() < f64::EPSILON && (y - 38.0).abs() < f64::EPSILON
        }));

        let scroll_style = Style::new().overflow_scroll();
        let nested_root = UiNode::box_node(vec![
            UiNode::box_node(vec![UiNode::text("target").with_key("target")])
                .with_key("inner")
                .with_style(&scroll_style),
        ])
        .with_key("outer")
        .with_style(&scroll_style);
        let mut nested = RetainedUiTree::new();
        nested.reconcile(nested_root).unwrap();
        let ids = nested
            .nodes()
            .filter_map(|node| node.key().map(|key| (key.to_owned(), node.id())))
            .collect::<BTreeMap<_, _>>();
        let handles = BTreeMap::from([
            (ids["outer"], ScrollHandle::new()),
            (ids["inner"], ScrollHandle::new()),
        ]);
        assert_eq!(
            scroll_handles_for_node(Some(&nested), Some(ids["target"]), &handles).len(),
            2
        );
    }

    #[test]
    fn canvas_motion_uses_one_affine_transform_for_paint_and_hit_testing() {
        let scene = crate::CanvasScene::new(vec![crate::CanvasCommand::Rect {
            key: "target".to_owned(),
            x: 20.0,
            y: 25.0,
            width: 20.0,
            height: 20.0,
            fill: ColorValue::Token("accent".to_owned()).into(),
        }])
        .unwrap();
        let mut tree = crate::RetainedUiTree::new();
        tree.reconcile(UiNode::canvas(scene.clone()).with_key("canvas"))
            .unwrap();
        let node = tree.root_id().unwrap();
        let geometry = crate::GeometryRegistry::new();
        let bounds = crate::GeometryBounds::new(100.0, 50.0, 120.0, 90.0).unwrap();
        geometry.update(
            node,
            crate::ElementGeometry {
                layout: bounds,
                visual: bounds,
                clip: None,
            },
        );
        let transform = crate::geometry::CanvasMotionTransform {
            rotate: 31.0,
            scale_x: 1.4,
            scale_y: 0.7,
            skew_x: 12.0,
            skew_y: -8.0,
            path_progress: None,
        };
        geometry.update_canvas_transform(node, transform);
        let motion = NodeMotionValues {
            rotate: Some(transform.rotate),
            scale_x: Some(transform.scale_x),
            scale_y: Some(transform.scale_y),
            skew_x: Some(transform.skew_x),
            skew_y: Some(transform.skew_y),
            ..NodeMotionValues::default()
        };
        let paint_bounds = Bounds::new(point(px(100.0), px(50.0)), gpui::size(px(120.0), px(90.0)));
        let painted = node_canvas_point(paint_bounds, 30.0, 35.0, motion.canvas_transform());
        let context = PointerPayloadContext::retained(node, geometry, Some(scene), Vec::new());
        let payload = context.enrich(pointer_payload(
            painted,
            Some(MouseButton::Left),
            vec![MouseButton::Left],
            Modifiers::default(),
            1,
            false,
        ));
        let UiValue::Map(payload) = payload else {
            unreachable!()
        };
        assert_eq!(payload["canvas_key"], UiValue::String("target".to_owned()));
    }
}
